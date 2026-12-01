use std::env;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::task::JoinHandle;
use url::Url;

use crate::crypto::{fingerprint, random_b64url};
use crate::discovery::RouteDiscovery;
use crate::files::ConnectFiles;
use crate::host::Host;
use crate::manifest::DEFAULT_RELAY;
use crate::models::{
    ConnectError, LinkAttempt, LinkAttemptState, LinkRecord, MachineInfo, ReportedEndpoint,
    StartLinkReq, StartLinkRes, StatusRes,
};
use crate::relay::{RelayClient, validate_relay_url};
use crate::settings;
use crate::store;
use crate::tunnel::{TunnelSupervisor, filter_relay_routes};

const DEFAULT_POLL_INTERVAL_MS: u64 = 3_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollOutcome {
    Pending,
    Linked,
    Stopped,
}

pub struct LinkOperations {
    files: Arc<ConnectFiles>,
    app_port: u16,
    poll_interval_ms: u64,
    tunnel: Arc<TunnelSupervisor>,
    routes: Arc<Mutex<Vec<ReportedEndpoint>>>,
    discovery: Option<Arc<RouteDiscovery>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl LinkOperations {
    pub fn new(
        files: Arc<ConnectFiles>,
        app_port: u16,
        poll_interval_ms: Option<u64>,
        tunnel: Arc<TunnelSupervisor>,
        routes: Arc<Mutex<Vec<ReportedEndpoint>>>,
    ) -> Self {
        Self {
            files,
            app_port,
            poll_interval_ms: poll_interval_ms.unwrap_or(DEFAULT_POLL_INTERVAL_MS).max(10),
            tunnel,
            routes,
            discovery: None,
            worker: Mutex::new(None),
        }
    }

    pub fn with_discovery(mut self, discovery: Arc<RouteDiscovery>) -> Self {
        self.discovery = Some(discovery);
        self
    }

    pub fn stop(&self) {
        if let Some(handle) = self
            .worker
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
        {
            handle.abort();
        }
    }

    pub async fn resume(&self, host: Arc<dyn Host>) -> Result<(), ConnectError> {
        let attempt = store::get_attempt(host.as_ref()).await?;
        let linked = store::get_link(host.as_ref())
            .await?
            .is_some_and(|l| l.linked);
        if attempt.state == LinkAttemptState::Unlinking {
            self.spawn_unlink_resume(host);
            return Ok(());
        }
        if attempt.state == LinkAttemptState::Starting {
            let _ = self.files.clear_all();
            store::put_attempt(
                host.as_ref(),
                &LinkAttempt {
                    state: LinkAttemptState::Failed,
                    ..LinkAttempt::default()
                },
            )
            .await?;
            return Ok(());
        }
        if linked {
            self.tunnel.wake();
            return Ok(());
        }
        if attempt.state == LinkAttemptState::Pending {
            self.spawn_poll_loop(host, self.app_port);
        }
        Ok(())
    }

    pub async fn start_link(
        &self,
        host: Arc<dyn Host>,
        req: StartLinkReq,
    ) -> Result<StartLinkRes, ConnectError> {
        let relay_raw = req.relay.as_deref().unwrap_or(DEFAULT_RELAY);
        let relay_base =
            validate_relay_url(relay_raw).map_err(|err| ConnectError::Relay(err.to_string()))?;
        let app_port = req.app_port.unwrap_or(self.app_port);
        if app_port == 0 {
            return Err(ConnectError::http(
                400,
                "connect_port_unset",
                "connect_port must be configured before linking",
            ));
        }
        let name = resolve_machine_name(req.name);
        self.ensure_startable(host.as_ref()).await?;
        let res = self
            .begin_link_attempt(host.as_ref(), &relay_base, &name, app_port)
            .await?;
        self.spawn_poll_loop(host, app_port);
        Ok(res)
    }

    async fn begin_link_attempt(
        &self,
        host: &dyn Host,
        relay_base: &str,
        name: &str,
        app_port: u16,
    ) -> Result<StartLinkRes, ConnectError> {
        let _guard = self.files.lock()?;
        store::put_attempt(
            host,
            &LinkAttempt {
                state: LinkAttemptState::Starting,
                ..LinkAttempt::default()
            },
        )
        .await?;
        let key = self.files.replace_key()?;
        let poll_secret = random_b64url(40)?;
        let client = RelayClient::new(relay_base, key.clone())
            .map_err(|e| ConnectError::Relay(e.to_string()))?;
        let started = match client
            .start_link(name, &poll_secret, app_port, host.now_secs())
            .await
        {
            Ok(res) => res,
            Err(err) => {
                let _ = self.files.clear_all();
                let _ = mark_attempt_failed(host).await;
                return Err(ConnectError::Relay(err.to_string()));
            }
        };
        let attempt = LinkAttempt {
            state: LinkAttemptState::Pending,
            id: Some(started.id),
            user_code: Some(started.user_code.clone()),
            url: Some(started.url.clone()),
            expires: Some(started.expires),
            poll_secret: Some(poll_secret),
            relay: Some(relay_base.to_owned()),
            name: Some(name.to_owned()),
        };
        store::put_attempt(host, &attempt).await?;
        Ok(StartLinkRes {
            url: started.url,
            user_code: started.user_code,
            fingerprint: fingerprint(&key.verifying_key()),
            expires: started.expires,
        })
    }

    pub async fn cancel_link(&self, host: &dyn Host) -> Result<(), ConnectError> {
        let attempt = store::get_attempt(host).await?;
        if attempt.state == LinkAttemptState::Unlinking {
            return Err(ConnectError::InvalidState(
                "unlink is in progress".to_owned(),
            ));
        }
        if store::get_link(host).await?.is_some_and(|l| l.linked) {
            return Err(ConnectError::InvalidState(
                "link is already active".to_owned(),
            ));
        }
        self.stop();
        let _guard = self.files.lock()?;
        self.files.clear_all()?;
        store::put_attempt(
            host,
            &LinkAttempt {
                state: LinkAttemptState::Canceled,
                ..LinkAttempt::default()
            },
        )
        .await
    }

    pub async fn unlink(&self, host: &dyn Host) -> Result<(), ConnectError> {
        self.stop();
        store::put_attempt(
            host,
            &LinkAttempt {
                state: LinkAttemptState::Unlinking,
                ..LinkAttempt::default()
            },
        )
        .await?;
        self.tunnel.wake();
        if let Some(link) = store::get_link(host).await?
            && link.linked
            && let Ok(key) = self.files.load_existing_key()
        {
            let client = RelayClient::new(&link.relay, key)
                .map_err(|err| ConnectError::Relay(err.to_string()))?;
            if let Err(err) = client.unlink(&link.machine, host.now_secs()).await
                && !err.is_gone()
            {
                return Err(ConnectError::Relay(err.to_string()));
            }
        }
        let _guard = self.files.lock()?;
        store::clear_link_data(host).await?;
        self.files.clear_all()?;
        store::put_attempt(
            host,
            &LinkAttempt {
                state: LinkAttemptState::Canceled,
                ..LinkAttempt::default()
            },
        )
        .await?;
        self.tunnel.wake();
        Ok(())
    }

    pub async fn status(&self, host: &dyn Host) -> Result<StatusRes, ConnectError> {
        let attempt = store::get_attempt(host).await?;
        let link = store::get_link(host).await?;
        let settings = store::get_settings(host).await?;
        let linked = link.as_ref().is_some_and(|l| l.linked);
        let fp = self
            .files
            .load_existing_key()
            .ok()
            .map(|k| fingerprint(&k.verifying_key()));
        let pending = attempt.state == LinkAttemptState::Pending && !linked;
        Ok(StatusRes {
            linked,
            connector_missing: self.tunnel.connector_missing(),
            attempt_state: attempt.state,
            relay: link
                .as_ref()
                .map(|l| l.relay.clone())
                .or_else(|| pending.then(|| attempt.relay.clone()).flatten()),
            machine: link.as_ref().map(|l| l.machine.clone()),
            name: link.as_ref().map(|l| l.name.clone()),
            app: link.as_ref().map(|l| l.app.clone()),
            fingerprint: fp,
            url: pending.then_some(attempt.url).flatten(),
            user_code: pending.then_some(attempt.user_code).flatten(),
            expires: pending.then_some(attempt.expires).flatten(),
            settings,
        })
    }

    async fn ensure_startable(&self, host: &dyn Host) -> Result<(), ConnectError> {
        if store::get_link(host).await?.is_some_and(|l| l.linked) {
            return Err(ConnectError::InvalidState("link already active".to_owned()));
        }
        let attempt = store::get_attempt(host).await?;
        if matches!(
            attempt.state,
            LinkAttemptState::Starting | LinkAttemptState::Pending | LinkAttemptState::Unlinking
        ) {
            return Err(ConnectError::InvalidState(
                "link operation already in progress".to_owned(),
            ));
        }
        Ok(())
    }

    fn spawn_poll_loop(&self, host: Arc<dyn Host>, app_port: u16) {
        self.stop();
        let files = Arc::clone(&self.files);
        let tunnel = Arc::clone(&self.tunnel);
        let routes = Arc::clone(&self.routes);
        let discovery = self.discovery.clone();
        let interval_ms = self.poll_interval_ms;
        let handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(interval_ms)).await;
                let snapshot = routes.lock().unwrap_or_else(|err| err.into_inner()).clone();
                match poll_once(host.as_ref(), &files, &snapshot, app_port).await {
                    Ok(PollOutcome::Pending) => {}
                    Ok(PollOutcome::Linked) => {
                        if let Some(ref disc) = discovery {
                            let _ = disc.refresh(host.as_ref()).await;
                        }
                        tunnel.wake();
                        settings::notify(host.as_ref()).await;
                        break;
                    }
                    Ok(PollOutcome::Stopped) => {
                        settings::notify(host.as_ref()).await;
                        break;
                    }
                    Err(_) => {}
                }
            }
        });
        *self.worker.lock().unwrap_or_else(|err| err.into_inner()) = Some(handle);
    }

    fn spawn_unlink_resume(&self, host: Arc<dyn Host>) {
        self.stop();
        let files = Arc::clone(&self.files);
        let tunnel = Arc::clone(&self.tunnel);
        let interval_ms = self.poll_interval_ms;
        let handle = tokio::spawn(async move {
            loop {
                if complete_unlink_step(host.as_ref(), &files, &tunnel)
                    .await
                    .is_ok()
                {
                    settings::notify(host.as_ref()).await;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(interval_ms)).await;
            }
        });
        *self.worker.lock().unwrap_or_else(|err| err.into_inner()) = Some(handle);
    }
}

impl Drop for LinkOperations {
    fn drop(&mut self) {
        self.stop();
    }
}

pub async fn poll_once(
    host: &dyn Host,
    files: &ConnectFiles,
    routes: &[ReportedEndpoint],
    app_port: u16,
) -> Result<PollOutcome, ConnectError> {
    let attempt = store::get_attempt(host).await?;
    if attempt.state != LinkAttemptState::Pending {
        return Ok(PollOutcome::Stopped);
    }
    let (Some(id), Some(secret), Some(relay_base), Some(expires)) = (
        attempt.id.as_deref(),
        attempt.poll_secret.as_deref(),
        attempt.relay.as_deref(),
        attempt.expires,
    ) else {
        return Ok(PollOutcome::Stopped);
    };
    let now = host.now_secs();
    if now > expires / 1000 + 60 {
        mark_attempt_failed(host).await?;
        return Ok(PollOutcome::Stopped);
    }
    let key = files.load_existing_key()?;
    let client =
        RelayClient::new(relay_base, key).map_err(|err| ConnectError::Relay(err.to_string()))?;
    let polled = client
        .poll_link(id, secret, now)
        .await
        .map_err(|err| ConnectError::Relay(err.to_string()))?;
    match polled.status.as_str() {
        "denied" | "expired" => {
            mark_attempt_failed(host).await?;
            Ok(PollOutcome::Stopped)
        }
        "linked" => {
            let machine = polled
                .machine
                .ok_or_else(|| ConnectError::Relay("missing linked machine".to_owned()))?;
            let finalize_ctx = FinalizeCtx {
                files,
                client: &client,
                routes,
                app_port,
            };
            finalize_link(host, &finalize_ctx, machine).await?;
            Ok(PollOutcome::Linked)
        }
        _ => Ok(PollOutcome::Pending),
    }
}

struct FinalizeCtx<'a> {
    files: &'a ConnectFiles,
    client: &'a RelayClient,
    routes: &'a [ReportedEndpoint],
    app_port: u16,
}

async fn finalize_link(
    host: &dyn Host,
    ctx: &FinalizeCtx<'_>,
    machine: MachineInfo,
) -> Result<(), ConnectError> {
    if machine.id.is_empty()
        || machine.owner.id.is_empty()
        || machine.epoch < 1
        || !is_valid_app_origin(&machine.app)
    {
        return Err(ConnectError::Relay("invalid linked machine".to_owned()));
    }
    let _guard = ctx.files.lock()?;
    let prev_gen = store::get_link(host)
        .await?
        .map_or(0, |existing| existing.generation);
    let record = LinkRecord {
        relay: ctx.client.base().to_owned(),
        machine: machine.id.clone(),
        name: machine.name,
        owner: machine.owner,
        app: machine.app,
        cards: machine.cards,
        epoch: machine.epoch,
        generation: prev_gen.saturating_add(1),
        linked: true,
    };
    store::put_link(host, &record).await?;
    sync_linked_relay_state(ctx, &record, host.now_secs()).await?;
    store::put_attempt(
        host,
        &LinkAttempt {
            state: LinkAttemptState::Linked,
            ..LinkAttempt::default()
        },
    )
    .await
}

async fn sync_linked_relay_state(
    ctx: &FinalizeCtx<'_>,
    record: &LinkRecord,
    now: i64,
) -> Result<(), ConnectError> {
    let token = ctx
        .client
        .tunnel_token(&record.machine, now)
        .await
        .map_err(|err| ConnectError::Relay(err.to_string()))?;
    ctx.files.save_tunnel_token(&token)?;
    let keys = ctx
        .client
        .fetch_jwks()
        .await
        .map_err(|err| ConnectError::Relay(err.to_string()))?;
    ctx.files.save_jwks(&keys)?;
    if ctx.app_port > 0 {
        let _ = ctx
            .client
            .report_origin(&record.machine, ctx.app_port, now)
            .await;
    }
    let relay_routes = filter_relay_routes(ctx.routes);
    if !relay_routes.is_empty() {
        let _ = ctx
            .client
            .report_routes(&record.machine, &relay_routes, now)
            .await;
    }
    Ok(())
}

async fn complete_unlink_step(
    host: &dyn Host,
    files: &ConnectFiles,
    tunnel: &TunnelSupervisor,
) -> Result<(), ConnectError> {
    if let Some(link) = store::get_link(host).await?
        && link.linked
        && let Ok(key) = files.load_existing_key()
    {
        let client = RelayClient::new(&link.relay, key)
            .map_err(|err| ConnectError::Relay(err.to_string()))?;
        if let Err(err) = client.unlink(&link.machine, host.now_secs()).await
            && !err.is_gone()
        {
            return Err(ConnectError::Relay(err.to_string()));
        }
    }
    let _guard = files.lock()?;
    store::clear_link_data(host).await?;
    files.clear_all()?;
    store::put_attempt(
        host,
        &LinkAttempt {
            state: LinkAttemptState::Canceled,
            ..LinkAttempt::default()
        },
    )
    .await?;
    tunnel.wake();
    Ok(())
}

async fn mark_attempt_failed(host: &dyn Host) -> Result<(), ConnectError> {
    store::put_attempt(
        host,
        &LinkAttempt {
            state: LinkAttemptState::Failed,
            ..LinkAttempt::default()
        },
    )
    .await
}

fn resolve_machine_name(requested: Option<String>) -> String {
    requested
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env::var("HOSTNAME").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "dynacho".to_owned())
}

fn is_valid_app_origin(origin: &str) -> bool {
    let Ok(parsed) = Url::parse(origin) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let loopback = host == "127.0.0.1" || host == "localhost" || host == "[::1]";
    let scheme_ok = parsed.scheme() == "https" || (parsed.scheme() == "http" && loopback);
    scheme_ok
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && (parsed.path().is_empty() || parsed.path() == "/")
        && parsed.query().is_none()
        && parsed.fragment().is_none()
}
