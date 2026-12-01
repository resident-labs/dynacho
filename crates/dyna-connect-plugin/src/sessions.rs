use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::crypto::{
    DpopExpect, RelayClaims, RelayVerifyExpect, VerifiedProof, device_verification_code,
    hello_message, is_valid_jkt, is_valid_nonce, mint_message, public_key_b64url, random_b64url,
    sha256_b64url, sign_ed25519_b64url, verify_dpop_proof, verify_relay_jws,
};
use crate::files::ConnectFiles;
use crate::host::Host;
use crate::models::{
    APPROVAL_CODE_TTL_SECS, ApprovalPendingRes, ApproveDeviceReq, AuthCredentials, AuthOutcome,
    ConnectError, ConnectSession, ConnectSettings, ExchangeOutcome, ExchangeReq, ExchangeRes,
    GRANT_CACHE_SECS, HANDOFF_CODE_TTL_SECS, HandoffReq, HandoffRes, HelloRes, LinkRecord,
    ListDevicesRes, ListSessionsRes, MINT_CODE_TTL_SECS, MintRes, NONCE_PROOF_TTL_SECS,
    PendingApproval, RenewRes, ReportedEndpoint, RevokeDeviceReq, RevokeRes, RoutesRes,
    SESSION_ABSOLUTE_SECS, SessionSummary, SetSettingsReq, TOKEN_OVERLAP_SECS, TrustedDevice,
};
use crate::rate::RateLimiter;
use crate::relay::{GrantRes, RelayClient};
use crate::store;

#[derive(Debug, Clone)]
struct MintCode {
    raw_code: String,
    jkt: String,
    origin: String,
    relay_device: String,
    user: String,
    epoch: i64,
    generation: i64,
    expires_at: i64,
}

#[derive(Debug, Clone)]
struct HandoffCode {
    session: ConnectSession,
    target: String,
    expires_at: i64,
}

#[derive(Debug, Clone)]
struct GrantCacheEntry {
    grant: GrantRes,
    checked_at: i64,
    generation: i64,
}

#[derive(Default)]
struct SessionRuntime {
    codes: HashMap<String, MintCode>,
    handoffs: HashMap<String, HandoffCode>,
    grants: HashMap<String, GrantCacheEntry>,
    rates: RateLimiter,
    keys_tried_at: Option<i64>,
}

pub struct SessionManager {
    files: Arc<ConnectFiles>,
    static_token: Option<String>,
    routes: Arc<Mutex<Vec<ReportedEndpoint>>>,
    runtime: Mutex<SessionRuntime>,
}

impl SessionManager {
    pub fn new(
        files: Arc<ConnectFiles>,
        static_token: Option<String>,
        routes: Arc<Mutex<Vec<ReportedEndpoint>>>,
    ) -> Self {
        Self {
            files,
            static_token,
            routes,
            runtime: Mutex::new(SessionRuntime::default()),
        }
    }

    pub async fn hello(
        &self,
        host: &dyn Host,
        origin: &str,
        nonce: &str,
    ) -> Result<HelloRes, ConnectError> {
        let link = require_link(host).await?;
        if !is_valid_nonce(nonce) {
            return Err(ConnectError::http(400, "bad_nonce", "bad nonce"));
        }
        self.check_rate("hello", 120, host.now_secs())?;
        let key = self.files.load_existing_key()?;
        let msg = hello_message(&link.machine, origin, nonce);
        let sig = sign_ed25519_b64url(&key, msg.as_bytes());
        Ok(HelloRes {
            machine: link.machine,
            origin: origin.to_owned(),
            nonce: nonce.to_owned(),
            sig,
            relay: link.relay,
            key: public_key_b64url(&key),
        })
    }

    pub async fn mint(
        &self,
        host: &dyn Host,
        request_origin: &str,
        jws_body: &str,
    ) -> Result<MintRes, ConnectError> {
        let link = require_link(host).await?;
        if link.app != request_origin {
            return Err(ConnectError::http(404, "not_found", "not found"));
        }
        self.check_rate("mint", 30, host.now_secs())?;
        let claims = self.verify_and_consume_relay(host, &link, "mint", jws_body).await?;
        if claims.sub != link.owner.id
            || !is_valid_jkt(&claims.jkt)
            || !claims.dev.starts_with("dev_")
            || !self.is_allowed_origin(&link, &claims.origin)
        {
            return Err(ConnectError::http(403, "invalid_mint", "invalid mint"));
        }
        let code = self.issue_mint_code(host, &link, &claims).await?;
        let key = self.files.load_existing_key()?;
        let msg = mint_message(&claims.nonce, &code);
        let sig = sign_ed25519_b64url(&key, msg.as_bytes());
        Ok(MintRes { code, sig })
    }

    pub async fn revoke(&self, host: &dyn Host, jws_body: &str) -> Result<RevokeRes, ConnectError> {
        let link = require_link(host)
            .await
            .map_err(|_| ConnectError::http(403, "invalid_relay", "invalid relay request"))?;
        let claims = self
            .verify_and_consume_relay(host, &link, "revoke", jws_body)
            .await?;
        self.purge_runtime_for_device(&claims.dev);
        if !claims.dev.is_empty() {
            store::revoke_sessions_for_relay_device(host, &claims.dev).await?;
        }
        Ok(RevokeRes { ok: true })
    }

    pub async fn exchange(
        &self,
        host: &dyn Host,
        origin: &str,
        req: ExchangeReq,
    ) -> Result<ExchangeOutcome, ConnectError> {
        self.check_rate("session", 20, host.now_secs())?;
        if let Some(handoff) = req.handoff.filter(|s| !s.is_empty()) {
            let issued = self.exchange_handoff(host, origin, &handoff, &req.proof).await?;
            return Ok(ExchangeOutcome::Issued(issued));
        }
        let code = req
            .code
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ConnectError::http(400, "bad_request", "missing code"))?;
        self.exchange_code(host, origin, &code, &req.proof).await
    }

    pub async fn renew(
        &self,
        host: &dyn Host,
        origin: &str,
        session: &ConnectSession,
        proof: &str,
    ) -> Result<RenewRes, ConnectError> {
        let now = host.now_secs();
        self.check_rate(&format!("renew:{}", session.id), 10, now)?;
        let htu = format!("{origin}/api/connect/renew");
        let verified = self
            .verify_proof_and_nonce(
                host,
                proof,
                DpopExpect {
                    htm: "POST",
                    htu: &htu,
                    access_token: None,
                },
            )
            .await?;
        if verified.jkt != session.jkt {
            return Err(ConnectError::http(403, "invalid_proof", "proof key mismatch"));
        }
        if now >= session.end {
            return Err(ConnectError::http(401, "connect-ended", "session ended"));
        }
        let settings = store::get_settings(host).await?;
        let grace = self
            .check_grant_for_renew(host, session, &settings, now)
            .await?;
        let rotate = RotateInput {
            origin,
            session,
            settings: &settings,
            grace,
        };
        self.rotate_session(host, rotate).await
    }

    pub async fn authenticate(
        &self,
        host: &dyn Host,
        creds: AuthCredentials,
    ) -> Result<AuthOutcome, ConnectError> {
        if creds.tailscale_funnel {
            return Ok(AuthOutcome::Forbidden(
                "tailscale funnel requests are rejected".to_owned(),
            ));
        }
        if let Some(auth) = creds.authorization.as_deref() {
            if let Some(token) = auth.strip_prefix("DPoP ") {
                return self.authenticate_dpop(host, &creds, token.trim()).await;
            }
            if let Some(token) = auth.strip_prefix("Bearer ")
                && self.static_token.as_deref() == Some(token.trim())
            {
                return Ok(AuthOutcome::StaticToken);
            }
        }
        if let Some(cookie) = creds.cookie.as_deref().filter(|c| !c.is_empty()) {
            return self.authenticate_cookie(host, &creds.origin, cookie).await;
        }
        Ok(AuthOutcome::Unauthorized)
    }

    pub async fn handoff(
        &self,
        host: &dyn Host,
        origin: &str,
        session: &ConnectSession,
        req: HandoffReq,
    ) -> Result<HandoffRes, ConnectError> {
        let now = host.now_secs();
        let link = require_link(host).await?;
        if req.target == origin || !self.is_allowed_origin(&link, &req.target) {
            return Err(ConnectError::http(400, "invalid_target", "invalid target"));
        }
        self.check_rate(&format!("handoff:{}", session.id), 10, now)?;
        let htu = format!("{origin}/api/connect/handoff");
        let verified = self
            .verify_proof_and_nonce(
                host,
                &req.proof,
                DpopExpect {
                    htm: "POST",
                    htu: &htu,
                    access_token: None,
                },
            )
            .await?;
        if verified.jkt != session.jkt {
            return Err(ConnectError::http(403, "invalid_proof", "proof key mismatch"));
        }
        let code = random_b64url(32)?;
        let mut rt = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        rt.handoffs.retain(|_, h| now < h.expires_at);
        rt.handoffs.insert(
            sha256_b64url(code.as_bytes()),
            HandoffCode {
                session: session.clone(),
                target: req.target,
                expires_at: now.saturating_add(HANDOFF_CODE_TTL_SECS),
            },
        );
        Ok(HandoffRes { code })
    }

    pub async fn logout(&self, host: &dyn Host, session_id: &str) -> Result<(), ConnectError> {
        store::delete_session(host, session_id).await
    }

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
        store::delete_device(host, &req.jkt).await?;
        store::revoke_sessions_for_jkt(host, &req.jkt).await?;
        let mut rt = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        rt.codes.retain(|_, code| code.jkt != req.jkt);
        rt.handoffs.retain(|_, h| h.session.jkt != req.jkt);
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
        let sessions = store::list_sessions(host)
            .await?
            .iter()
            .filter(|s| s.end > now)
            .map(SessionSummary::from)
            .collect();
        Ok(ListSessionsRes { sessions })
    }

    pub async fn revoke_session(
        &self,
        host: &dyn Host,
        session_id: &str,
    ) -> Result<(), ConnectError> {
        store::delete_session(host, session_id).await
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

    async fn issue_mint_code(
        &self,
        host: &dyn Host,
        link: &LinkRecord,
        claims: &RelayClaims,
    ) -> Result<String, ConnectError> {
        let now = host.now_secs();
        let settings = store::get_settings(host).await?;
        let needs_approval = settings.require_device_approval
            && store::get_device(host, &claims.jkt).await?.is_none();
        let ttl = if needs_approval {
            APPROVAL_CODE_TTL_SECS
        } else {
            MINT_CODE_TTL_SECS
        };
        let expires_at = now.saturating_add(ttl);
        let opts = MintCodeOpts {
            now,
            expires_at,
            reuse_existing: needs_approval,
        };
        let code = self.upsert_mint_code(link, claims, opts)?;
        if needs_approval {
            let approval = PendingApproval {
                jkt: claims.jkt.clone(),
                verification_code: device_verification_code(&claims.jkt),
                code_hash: sha256_b64url(code.as_bytes()),
                origin: claims.origin.clone(),
                relay_device: claims.dev.clone(),
                user: claims.sub.clone(),
                epoch: claims.epoch,
                generation: link.generation,
                expires_at,
            };
            store::put_pending_approval(host, &approval).await?;
        }
        Ok(code)
    }

    fn upsert_mint_code(
        &self,
        link: &LinkRecord,
        claims: &RelayClaims,
        opts: MintCodeOpts,
    ) -> Result<String, ConnectError> {
        let mut rt = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        rt.codes.retain(|_, v| opts.now < v.expires_at);
        if opts.reuse_existing
            && let Some(existing) = rt.codes.values_mut().find(|v| {
                v.jkt == claims.jkt && v.origin == claims.origin && opts.now < v.expires_at
            })
        {
            existing.expires_at = opts.expires_at;
            existing.epoch = claims.epoch;
            return Ok(existing.raw_code.clone());
        }
        let raw_code = random_b64url(32)?;
        let hash = sha256_b64url(raw_code.as_bytes());
        rt.codes.insert(
            hash,
            MintCode {
                raw_code: raw_code.clone(),
                jkt: claims.jkt.clone(),
                origin: claims.origin.clone(),
                relay_device: claims.dev.clone(),
                user: claims.sub.clone(),
                epoch: claims.epoch,
                generation: link.generation,
                expires_at: opts.expires_at,
            },
        );
        Ok(raw_code)
    }

    async fn exchange_code(
        &self,
        host: &dyn Host,
        origin: &str,
        code: &str,
        proof: &str,
    ) -> Result<ExchangeOutcome, ConnectError> {
        let now = host.now_secs();
        let hash = sha256_b64url(code.as_bytes());
        let entry = self.peek_mint_code(&hash, now)?;
        if entry.origin != origin {
            return Err(ConnectError::http(403, "invalid_code", "invalid code"));
        }
        let htu = format!("{origin}/api/connect/session");
        let verified = self
            .verify_proof_and_nonce(
                host,
                proof,
                DpopExpect {
                    htm: "POST",
                    htu: &htu,
                    access_token: None,
                },
            )
            .await?;
        if verified.jkt != entry.jkt {
            return Err(ConnectError::http(403, "invalid_proof", "proof key mismatch"));
        }
        let settings = store::get_settings(host).await?;
        if settings.require_device_approval && store::get_device(host, &entry.jkt).await?.is_none()
        {
            let pending = record_pending_approval(host, &entry, hash).await?;
            return Ok(ExchangeOutcome::ApprovalPending(pending));
        }
        self.take_mint_code(&hash);
        store::delete_pending_approval(host, &entry.jkt).await?;
        self.record_trusted_device(host, &entry.jkt, now).await?;
        let issued = self.create_new_session(host, origin, &entry, &settings).await?;
        Ok(ExchangeOutcome::Issued(issued))
    }

    async fn exchange_handoff(
        &self,
        host: &dyn Host,
        origin: &str,
        handoff: &str,
        proof: &str,
    ) -> Result<ExchangeRes, ConnectError> {
        let now = host.now_secs();
        let link = require_link(host).await?;
        let hash = sha256_b64url(handoff.as_bytes());
        let entry = self
            .runtime
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .handoffs
            .remove(&hash)
            .ok_or_else(|| ConnectError::http(403, "invalid_handoff", "invalid handoff"))?;
        if now >= entry.expires_at
            || entry.target != origin
            || !self.is_allowed_origin(&link, origin)
        {
            return Err(ConnectError::http(403, "invalid_handoff", "invalid handoff"));
        }
        let htu = format!("{origin}/api/connect/session");
        let verified = self
            .verify_proof_and_nonce(
                host,
                proof,
                DpopExpect {
                    htm: "POST",
                    htu: &htu,
                    access_token: None,
                },
            )
            .await?;
        if verified.jkt == entry.session.jkt {
            return Err(ConnectError::http(403, "invalid_proof", "same device key"));
        }
        let token = random_b64url(32)?;
        let id = format!("cs_{}", random_b64url(24)?);
        let mut next = entry.session;
        next.id = id;
        next.origin = origin.to_owned();
        next.jkt = verified.jkt;
        next.token_hash = sha256_b64url(token.as_bytes());
        next.prev_token_hash = None;
        next.prev_valid_until = None;
        store::put_session(host, &next).await?;
        Ok(build_exchange_res(origin, &next, token, now))
    }

    async fn create_new_session(
        &self,
        host: &dyn Host,
        origin: &str,
        entry: &MintCode,
        settings: &ConnectSettings,
    ) -> Result<ExchangeRes, ConnectError> {
        let now = host.now_secs();
        let token = random_b64url(32)?;
        let id = format!("cs_{}", random_b64url(24)?);
        let device = format!("cd_{}", random_b64url(24)?);
        let end = now.saturating_add(SESSION_ABSOLUTE_SECS);
        let access_secs = i64::try_from(settings.access_secs).unwrap_or(900);
        let access_until = now.saturating_add(access_secs).min(end);
        let session = ConnectSession {
            id,
            device,
            relay_device: entry.relay_device.clone(),
            origin: origin.to_owned(),
            jkt: entry.jkt.clone(),
            user: entry.user.clone(),
            epoch: entry.epoch,
            generation: entry.generation,
            token_hash: sha256_b64url(token.as_bytes()),
            prev_token_hash: None,
            prev_valid_until: None,
            created: now,
            grant_checked_at: now,
            access_until,
            end,
        };
        store::put_session(host, &session).await?;
        Ok(build_exchange_res(origin, &session, token, now))
    }

    async fn record_trusted_device(
        &self,
        host: &dyn Host,
        jkt: &str,
        now: i64,
    ) -> Result<(), ConnectError> {
        let existing = store::get_device(host, jkt).await?;
        let device = match existing {
            Some(mut dev) => {
                dev.last_seen = now;
                dev
            }
            None => TrustedDevice {
                jkt: jkt.to_owned(),
                verification_code: device_verification_code(jkt),
                label: String::new(),
                trusted_at: now,
                last_seen: now,
            },
        };
        store::put_device(host, &device).await
    }

    async fn check_grant_for_renew(
        &self,
        host: &dyn Host,
        session: &ConnectSession,
        settings: &ConnectSettings,
        now: i64,
    ) -> Result<bool, ConnectError> {
        let Some(link) = store::get_link(host).await? else {
            return Err(ConnectError::http(401, "connect-ended", "session ended"));
        };
        if !link.linked || link.generation != session.generation || session.epoch < link.epoch {
            return Err(ConnectError::http(401, "connect-ended", "session ended"));
        }
        if let Some(cached) = self.cached_grant(&session.relay_device, session.generation, now) {
            return evaluate_grant(host, session, &cached).await.map(|()| false);
        }
        let key = self.files.load_existing_key()?;
        let client = RelayClient::new(&link.relay, key)
            .map_err(|err| ConnectError::Relay(err.to_string()))?;
        match client
            .check_grant(&link.machine, &session.user, &session.relay_device, now)
            .await
        {
            Ok(grant) => {
                if grant.epoch > session.epoch {
                    let _ = store::advance_epoch(host, grant.epoch, session.generation).await;
                }
                self.cache_grant(&session.relay_device, session.generation, grant.clone(), now);
                evaluate_grant(host, session, &grant).await.map(|()| false)
            }
            Err(err) if err.is_auth_refusal() => {
                if err.is_gone() {
                    let _ = store::clear_link_data(host).await;
                } else {
                    let _ =
                        store::revoke_sessions_for_relay_device(host, &session.relay_device).await;
                }
                Err(ConnectError::http(401, "connect-ended", "session ended"))
            }
            Err(err) if err.is_transient_for_grace() => {
                let grace_secs = i64::try_from(settings.grace_secs).unwrap_or(900);
                if now.saturating_sub(session.grant_checked_at) <= grace_secs {
                    Ok(true)
                } else {
                    Err(ConnectError::http(
                        503,
                        "relay_unavailable",
                        "relay unavailable",
                    ))
                }
            }
            Err(_) => Err(ConnectError::http(
                503,
                "relay_unavailable",
                "relay unavailable",
            )),
        }
    }

    async fn rotate_session(
        &self,
        host: &dyn Host,
        input: RotateInput<'_>,
    ) -> Result<RenewRes, ConnectError> {
        let now = host.now_secs();
        let new_token = random_b64url(32)?;
        let access_secs = i64::try_from(input.settings.access_secs).unwrap_or(900);
        let access_until = now.saturating_add(access_secs).min(input.session.end);
        let mut updated = input.session.clone();
        updated.prev_token_hash = Some(input.session.token_hash.clone());
        updated.prev_valid_until = Some(now.saturating_add(TOKEN_OVERLAP_SECS));
        updated.token_hash = sha256_b64url(new_token.as_bytes());
        if !input.grace {
            updated.grant_checked_at = now;
        }
        updated.access_until = access_until;
        store::put_session(host, &updated).await?;
        Ok(RenewRes {
            access_token: new_token,
            expires: access_until,
            grant_end: updated.end,
            grace: input.grace,
            cookie_name: cookie_name_for_origin(input.origin).to_owned(),
            cookie_max_age: updated.end.saturating_sub(now).max(0),
        })
    }

    async fn authenticate_dpop(
        &self,
        host: &dyn Host,
        creds: &AuthCredentials,
        token: &str,
    ) -> Result<AuthOutcome, ConnectError> {
        let Some(proof) = creds.dpop.as_deref() else {
            return Ok(AuthOutcome::Unauthorized);
        };
        let Ok(verified) = self
            .verify_proof_and_nonce(
                host,
                proof,
                DpopExpect {
                    htm: &creds.method,
                    htu: &creds.url,
                    access_token: Some(token),
                },
            )
            .await
        else {
            return Ok(AuthOutcome::Unauthorized);
        };
        let now = host.now_secs();
        let hash = sha256_b64url(token.as_bytes());
        let Some(session) = store::find_session_by_token_hash(host, &hash, now).await? else {
            return Ok(AuthOutcome::Ended);
        };
        if session.jkt != verified.jkt {
            return Ok(AuthOutcome::Unauthorized);
        }
        check_session_validity(host, session, now).await
    }

    async fn authenticate_cookie(
        &self,
        host: &dyn Host,
        origin: &str,
        cookie: &str,
    ) -> Result<AuthOutcome, ConnectError> {
        let now = host.now_secs();
        let hash = sha256_b64url(cookie.as_bytes());
        let Some(session) = store::find_session_by_token_hash(host, &hash, now).await? else {
            return Ok(AuthOutcome::Ended);
        };
        if !origin.is_empty() && session.origin != origin {
            return Ok(AuthOutcome::Unauthorized);
        }
        check_session_validity(host, session, now).await
    }

    async fn verify_and_consume_relay(
        &self,
        host: &dyn Host,
        link: &LinkRecord,
        op: &str,
        jws_body: &str,
    ) -> Result<RelayClaims, ConnectError> {
        let now = host.now_secs();
        let expect = RelayVerifyExpect {
            op,
            relay: &link.relay,
            machine: &link.machine,
        };
        let claims = match self.files.load_jwks(now) {
            Ok(keys) => match verify_relay_jws(jws_body, expect, &keys, now) {
                Ok(c) => c,
                Err(_) => self.refetch_and_verify_relay(link, expect, jws_body, now).await?,
            },
            Err(_) => self.refetch_and_verify_relay(link, expect, jws_body, now).await?,
        };
        store::consume_nonce(
            host,
            &format!("relay:{}:{}", link.generation, claims.nonce),
            now,
            claims.exp.saturating_add(60),
        )
        .await?;
        if claims.epoch < link.epoch {
            return Err(ConnectError::http(403, "stale_epoch", "stale relay epoch"));
        }
        if claims.epoch > link.epoch {
            let _ = store::advance_epoch(host, claims.epoch, link.generation).await?;
        }
        Ok(claims)
    }

    async fn refetch_and_verify_relay(
        &self,
        link: &LinkRecord,
        expect: RelayVerifyExpect<'_>,
        jws_body: &str,
        now: i64,
    ) -> Result<RelayClaims, ConnectError> {
        let allowed = {
            let mut rt = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
            let can_try = rt
                .keys_tried_at
                .is_none_or(|last| now.saturating_sub(last) >= 60);
            if can_try {
                rt.keys_tried_at = Some(now);
            }
            can_try
        };
        if !allowed {
            return Err(ConnectError::http(
                403,
                "relay_keys_unavailable",
                "relay keys unavailable",
            ));
        }
        let key = self.files.load_existing_key()?;
        let client = RelayClient::new(&link.relay, key)
            .map_err(|err| ConnectError::Relay(err.to_string()))?;
        let keys = client
            .fetch_jwks()
            .await
            .map_err(|err| ConnectError::Relay(err.to_string()))?;
        self.files.save_jwks(&keys)?;
        verify_relay_jws(jws_body, expect, &keys, now)
    }

    async fn verify_proof_and_nonce(
        &self,
        host: &dyn Host,
        proof: &str,
        expect: DpopExpect<'_>,
    ) -> Result<VerifiedProof, ConnectError> {
        let now = host.now_secs();
        let verified = verify_dpop_proof(proof, expect, now)
            .map_err(|_| ConnectError::http(403, "invalid_proof", "invalid proof"))?;
        store::consume_nonce(
            host,
            &format!("proof:{}", verified.jti),
            now,
            now.saturating_add(NONCE_PROOF_TTL_SECS),
        )
        .await?;
        Ok(verified)
    }

    fn is_allowed_origin(&self, link: &LinkRecord, origin: &str) -> bool {
        if link.app == origin {
            return true;
        }
        self.routes
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .any(|e| e.http_base_url.trim_end_matches('/') == origin)
    }

    fn check_rate(&self, key: &str, limit: u32, now_secs: i64) -> Result<(), ConnectError> {
        let ok = self
            .runtime
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .rates
            .allow(key, limit, now_secs);
        if ok {
            Ok(())
        } else {
            Err(ConnectError::http(429, "rate_limited", "too many requests"))
        }
    }

    fn peek_mint_code(&self, hash: &str, now: i64) -> Result<MintCode, ConnectError> {
        let mut rt = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        rt.codes.retain(|_, v| now < v.expires_at);
        rt.codes
            .get(hash)
            .cloned()
            .ok_or_else(|| ConnectError::http(403, "invalid_code", "invalid code"))
    }

    fn take_mint_code(&self, hash: &str) {
        self.runtime
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .codes
            .remove(hash);
    }

    fn purge_runtime_for_device(&self, relay_device: &str) {
        let mut rt = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        if relay_device.is_empty() {
            rt.codes.clear();
            rt.grants.clear();
        } else {
            rt.codes.retain(|_, v| v.relay_device != relay_device);
            rt.grants.remove(relay_device);
        }
    }

    fn cached_grant(&self, relay_device: &str, generation: i64, now: i64) -> Option<GrantRes> {
        let rt = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        let entry = rt.grants.get(relay_device)?;
        if entry.generation == generation && now.saturating_sub(entry.checked_at) <= GRANT_CACHE_SECS
        {
            Some(entry.grant.clone())
        } else {
            None
        }
    }

    fn cache_grant(&self, relay_device: &str, generation: i64, grant: GrantRes, now: i64) {
        self.runtime
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .grants
            .insert(
                relay_device.to_owned(),
                GrantCacheEntry {
                    grant,
                    checked_at: now,
                    generation,
                },
            );
    }
}

struct MintCodeOpts {
    now: i64,
    expires_at: i64,
    reuse_existing: bool,
}

struct RotateInput<'a> {
    origin: &'a str,
    session: &'a ConnectSession,
    settings: &'a ConnectSettings,
    grace: bool,
}

async fn record_pending_approval(
    host: &dyn Host,
    entry: &MintCode,
    code_hash: String,
) -> Result<ApprovalPendingRes, ConnectError> {
    let vcode = device_verification_code(&entry.jkt);
    let approval = PendingApproval {
        jkt: entry.jkt.clone(),
        verification_code: vcode.clone(),
        code_hash,
        origin: entry.origin.clone(),
        relay_device: entry.relay_device.clone(),
        user: entry.user.clone(),
        epoch: entry.epoch,
        generation: entry.generation,
        expires_at: entry.expires_at,
    };
    store::put_pending_approval(host, &approval).await?;
    Ok(ApprovalPendingRes {
        error: "approval_pending".to_owned(),
        verification_code: vcode,
    })
}

async fn require_link(host: &dyn Host) -> Result<LinkRecord, ConnectError> {
    match store::get_link(host).await? {
        Some(link) if link.linked => Ok(link),
        _ => Err(ConnectError::http(404, "not_linked", "not linked")),
    }
}

async fn evaluate_grant(
    host: &dyn Host,
    session: &ConnectSession,
    grant: &GrantRes,
) -> Result<(), ConnectError> {
    if !grant.active || session.epoch < grant.epoch {
        let _ = store::revoke_sessions_for_relay_device(host, &session.relay_device).await;
        return Err(ConnectError::http(401, "connect-ended", "session ended"));
    }
    Ok(())
}

async fn check_session_validity(
    host: &dyn Host,
    session: ConnectSession,
    now: i64,
) -> Result<AuthOutcome, ConnectError> {
    let Some(link) = store::get_link(host).await? else {
        return Ok(AuthOutcome::Ended);
    };
    if !link.linked || link.generation != session.generation || session.epoch < link.epoch {
        return Ok(AuthOutcome::Ended);
    }
    if now >= session.end {
        return Ok(AuthOutcome::Ended);
    }
    if now >= session.access_until {
        return Ok(AuthOutcome::Expired);
    }
    Ok(AuthOutcome::Session(Box::new(session)))
}

pub fn cookie_name_for_origin(origin: &str) -> &'static str {
    if origin.starts_with("https://") {
        "__Host-dyna_connect"
    } else {
        "dyna_connect"
    }
}

fn build_exchange_res(
    origin: &str,
    session: &ConnectSession,
    access_token: String,
    now: i64,
) -> ExchangeRes {
    ExchangeRes {
        session: session.id.clone(),
        access_token,
        token_type: "DPoP".to_owned(),
        expires: session.access_until,
        grant_end: session.end,
        cookie_name: cookie_name_for_origin(origin).to_owned(),
        cookie_max_age: session.end.saturating_sub(now).max(0),
    }
}
