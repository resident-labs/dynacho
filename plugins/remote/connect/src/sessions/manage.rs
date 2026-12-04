use crate::crypto::{device_verification_code, is_valid_jkt};
use crate::host::Host;
use crate::models::{
    ApproveDeviceReq, AuthOutcome, ConnectError, ConnectSession, ConnectSettings, ListDevicesRes,
    ListSessionsRes, ReportedEndpoint, RevokeDeviceReq, RoutesRes, SessionSummary, SetSettingsReq,
    TrustedDevice, matches_device_jkt,
};
use crate::store;

use super::SessionManager;
use super::auth::{Admission, admit};

impl SessionManager {
    pub async fn approve_device(
        &self,
        host: &dyn Host,
        req: ApproveDeviceReq,
    ) -> Result<TrustedDevice, ConnectError> {
        if !is_valid_jkt(&req.jkt) {
            return Err(ConnectError::http(400, "bad_jkt", "invalid device key"));
        }
        let now = host.now_secs();
        let device = TrustedDevice {
            verification_code: device_verification_code(&req.jkt),
            label: req.label.unwrap_or_default(),
            trusted_at: now,
            last_seen: now,
            jkt: req.jkt.clone(),
        };
        store::put_device(host, &device).await?;
        store::delete_pending_approval(host, &req.jkt).await?;
        Ok(device)
    }

    pub async fn revoke_device(
        &self,
        host: &dyn Host,
        req: RevokeDeviceReq,
    ) -> Result<(), ConnectError> {
        store::revoke_sessions_for_jkt(host, &req.jkt).await?;
        store::delete_device(host, &req.jkt).await?;
        let mut rt = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        rt.codes.retain(|_, code| code.jkt != req.jkt);
        rt.handoffs
            .retain(|_, h| !matches_device_jkt(&req.jkt, &h.jkt, h.trusted_jkt.as_deref()));
        Ok(())
    }

    pub async fn deny_device(&self, host: &dyn Host, jkt: &str) -> Result<(), ConnectError> {
        store::delete_pending_approval(host, jkt).await?;
        let mut rt = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        rt.codes.retain(|_, code| code.jkt != jkt);
        Ok(())
    }

    pub async fn list_devices(&self, host: &dyn Host) -> Result<ListDevicesRes, ConnectError> {
        let now = host.now_secs();
        let trusted = store::list_devices(host).await?;
        let pending = store::list_pending_approvals(host, now).await?;
        Ok(ListDevicesRes { trusted, pending })
    }

    pub async fn list_sessions(&self, host: &dyn Host) -> Result<ListSessionsRes, ConnectError> {
        let now = host.now_secs();
        let mut sessions = Vec::new();
        for session in store::list_sessions(host).await? {
            if let AuthOutcome::Session(session) = admit(host, session, now, Admission::Renew).await? {
                sessions.push(SessionSummary::from(session.as_ref()));
            }
        }
        Ok(ListSessionsRes { sessions })
    }

    pub async fn revoke_session(
        &self,
        host: &dyn Host,
        session_id: &str,
    ) -> Result<(), ConnectError> {
        store::revoke_session(host, session_id).await
    }

    pub async fn set_settings(
        &self,
        host: &dyn Host,
        req: SetSettingsReq,
    ) -> Result<ConnectSettings, ConnectError> {
        let mut current = store::get_settings(host).await?;
        if let Some(val) = req.require_device_approval {
            current.require_device_approval = val;
        }
        if let Some(val) = req.tailscale_serve_enabled {
            current.tailscale_serve_enabled = val;
        }
        if let Some(val) = req.tailscale_serve_port {
            current.tailscale_serve_port = val;
        }
        if let Some(val) = req.grace_secs {
            current.grace_secs = val;
        }
        if let Some(val) = req.access_secs {
            current.access_secs = val;
        }
        store::put_settings(host, &current).await?;
        Ok(current)
    }

    pub async fn get_routes(
        &self,
        host: &dyn Host,
        origin: &str,
        session: Option<&ConnectSession>,
    ) -> Result<RoutesRes, ConnectError> {
        let link = store::get_link(host).await?;
        let mut list = self
            .routes
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        if let Some(ref rec) = link
            && rec.linked
            && !list
                .iter()
                .any(|e| e.http_base_url.trim_end_matches('/') == rec.app)
        {
            list.push(ReportedEndpoint {
                kind: "relay".to_owned(),
                http_base_url: rec.app.clone(),
                network: None,
            });
        }
        let expires = session.map(|s| s.access_until.min(s.end));
        Ok(RoutesRes {
            machine: link.filter(|l| l.linked).map(|l| l.machine),
            current: origin.to_owned(),
            routes: list,
            expires,
        })
    }

    pub async fn is_verified_origin(&self, host: &dyn Host, origin: &str) -> bool {
        let Ok(parsed) = url::Url::parse(origin) else {
            return false;
        };
        if parsed.origin().ascii_serialization() != origin {
            return false;
        }
        if parsed.scheme() == "http" && is_loopback_url_host(parsed.host_str()) {
            return true;
        }
        let Ok(routes) = self.get_routes(host, "", None).await else {
            return false;
        };
        routes
            .routes
            .iter()
            .any(|ep| ep.http_base_url.trim_end_matches('/') == origin)
    }
}

fn is_loopback_url_host(host: Option<&str>) -> bool {
    let Some(h) = host else {
        return false;
    };
    h == "localhost"
        || h.ends_with(".localhost")
        || h == "127.0.0.1"
        || h == "[::1]"
        || h == "::1"
}
