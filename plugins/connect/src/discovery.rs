use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use serde_json::json;

use crate::direct_endpoints::{
    CloudMetadataProbe, InterfaceProvider, SystemCloudMetadataProbe, SystemInterfaceProvider,
    discover_direct_endpoints,
};
use crate::files::ConnectFiles;
use crate::host::Host;
use crate::manifest::TOPIC_ROUTES_UPDATED;
use crate::models::{ConnectError, ConnectSettings, LinkRecord, ReportedEndpoint};
use crate::relay::RelayClient;
use crate::store;
use crate::tailscale::{
    HelloProber, MachineIdentity, SystemHelloProber, SystemTailscaleRunner, TailscaleRunner,
    disable_tailscale_serve, discover_tailscale_endpoints, ensure_tailscale_serve,
};
use crate::tunnel::{TunnelSupervisor, filter_relay_routes};

#[derive(Clone)]
pub struct DiscoveryDeps {
    pub interfaces: Arc<dyn InterfaceProvider>,
    pub cloud_probe: Arc<dyn CloudMetadataProbe>,
    pub tailscale: Arc<dyn TailscaleRunner>,
    pub prober: Arc<dyn HelloProber>,
}

impl Default for DiscoveryDeps {
    fn default() -> Self {
        Self {
            interfaces: Arc::new(SystemInterfaceProvider),
            cloud_probe: Arc::new(SystemCloudMetadataProbe::default()),
            tailscale: Arc::new(SystemTailscaleRunner),
            prober: Arc::new(SystemHelloProber),
        }
    }
}

pub struct RouteDiscoveryConfig {
    pub files: Arc<ConnectFiles>,
    pub configured_routes: Vec<ReportedEndpoint>,
    pub bind_host: Option<String>,
    pub app_port: u16,
    pub deps: DiscoveryDeps,
    pub routes: Arc<Mutex<Vec<ReportedEndpoint>>>,
    pub tunnel: Arc<TunnelSupervisor>,
}

pub struct RouteDiscovery {
    files: Arc<ConnectFiles>,
    configured_routes: Vec<ReportedEndpoint>,
    bind_host: Option<String>,
    app_port: u16,
    deps: DiscoveryDeps,
    routes: Arc<Mutex<Vec<ReportedEndpoint>>>,
    tunnel: Arc<TunnelSupervisor>,
}

impl RouteDiscovery {
    pub fn new(cfg: RouteDiscoveryConfig) -> Self {
        Self {
            files: cfg.files,
            configured_routes: cfg.configured_routes,
            bind_host: cfg.bind_host,
            app_port: cfg.app_port,
            deps: cfg.deps,
            routes: cfg.routes,
            tunnel: cfg.tunnel,
        }
    }

    pub async fn refresh(&self, host: &dyn Host) -> Result<Vec<ReportedEndpoint>, ConnectError> {
        let link = store::get_link(host).await?;
        let settings = store::get_settings(host).await?;
        let linked = link.as_ref().is_some_and(|l| l.linked);
        if !linked && !settings.tailscale_serve_enabled {
            let next = dedup_routes(self.configured_routes.clone());
            return self.publish_if_changed(host, next, None).await;
        }
        if settings.tailscale_serve_enabled && self.app_port > 0 {
            let _ = ensure_tailscale_serve(
                self.deps.tailscale.as_ref(),
                self.deps.prober.as_ref(),
                self.app_port,
                settings.tailscale_serve_port,
            )
            .await;
        }
        let mut combined = discover_direct_endpoints(
            self.bind_host.as_deref(),
            self.app_port,
            self.deps.interfaces.as_ref(),
            self.deps.cloud_probe.as_ref(),
        )
        .await;
        if let Some(ref rec) = link
            && rec.linked
            && let Ok(key) = self.files.load_existing_key()
        {
            let vk = key.verifying_key();
            let ts_routes = discover_tailscale_endpoints(
                self.deps.tailscale.as_ref(),
                self.deps.prober.as_ref(),
                self.app_port,
                MachineIdentity {
                    id: &rec.machine,
                    key: &vk,
                },
            )
            .await;
            combined.extend(ts_routes);
        }
        combined.extend(self.configured_routes.clone());
        let next = dedup_routes(combined);
        self.publish_if_changed(host, next, link.filter(|l| l.linked))
            .await
    }

    pub async fn handle_settings_change(
        &self,
        host: &dyn Host,
        prev: &ConnectSettings,
        next: &ConnectSettings,
    ) -> Result<(), ConnectError> {
        if prev.tailscale_serve_enabled && !next.tailscale_serve_enabled {
            let _ =
                disable_tailscale_serve(self.deps.tailscale.as_ref(), prev.tailscale_serve_port)
                    .await;
        }
        if prev.tailscale_serve_enabled != next.tailscale_serve_enabled
            || prev.tailscale_serve_port != next.tailscale_serve_port
        {
            let _ = self.refresh(host).await?;
        }
        Ok(())
    }

    async fn publish_if_changed(
        &self,
        host: &dyn Host,
        next: Vec<ReportedEndpoint>,
        linked: Option<LinkRecord>,
    ) -> Result<Vec<ReportedEndpoint>, ConnectError> {
        let changed = {
            let mut guard = self.routes.lock().unwrap_or_else(|err| err.into_inner());
            if *guard == next {
                false
            } else {
                *guard = next.clone();
                true
            }
        };
        if changed {
            let _ = host
                .emit(TOPIC_ROUTES_UPDATED, json!({ "routes": &next }))
                .await;
            if let Some(rec) = linked {
                self.report_routes_to_relay(&rec, &next, host.now_secs())
                    .await;
                self.tunnel.wake();
            }
        }
        Ok(next)
    }

    async fn report_routes_to_relay(
        &self,
        link: &LinkRecord,
        endpoints: &[ReportedEndpoint],
        now: i64,
    ) {
        let Ok(key) = self.files.load_existing_key() else {
            return;
        };
        let Ok(client) = RelayClient::new(&link.relay, key) else {
            return;
        };
        let relay_routes = filter_relay_routes(endpoints);
        let _ = client
            .report_routes(&link.machine, &relay_routes, now)
            .await;
    }
}

fn dedup_routes(routes: Vec<ReportedEndpoint>) -> Vec<ReportedEndpoint> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for ep in routes {
        let key = ep.http_base_url.trim_end_matches('/').to_owned();
        if !key.is_empty() && seen.insert(key) {
            out.push(ep);
        }
    }
    out
}
