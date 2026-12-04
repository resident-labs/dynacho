mod auth;
mod manage;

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
    APPROVAL_CODE_TTL_SECS, ApprovalPendingRes, AuthOutcome, ConnectError, ConnectSession,
    ConnectSettings, ExchangeOutcome, ExchangeReq, ExchangeRes, GRANT_CACHE_SECS,
    HANDOFF_CODE_TTL_SECS, HandoffReq, HandoffRes, HelloRes, LinkRecord, MINT_CODE_TTL_SECS,
    MintRes, NONCE_PROOF_TTL_SECS, PendingApproval, ReportedEndpoint, RevokeRes,
    SESSION_ABSOLUTE_SECS, TrustedDevice,
};
use crate::rate::RateLimiter;
use crate::relay::{GrantRes, RelayClient};
use crate::store;

pub use auth::cookie_name_for_origin;
pub(crate) use auth::is_session_valid;
use auth::{Admission, admit};

#[derive(Debug, Clone)]
pub(super) struct MintCode {
    pub(super) raw_code: String,
    pub(super) jkt: String,
    pub(super) origin: String,
    pub(super) relay_device: String,
    pub(super) user: String,
    pub(super) epoch: i64,
    pub(super) generation: i64,
    pub(super) expires_at: i64,
}

#[derive(Debug, Clone)]
pub(super) struct HandoffCode {
    pub(super) source_id: String,
    pub(super) jkt: String,
    pub(super) trusted_jkt: Option<String>,
    pub(super) target: String,
    pub(super) expires_at: i64,
}

#[derive(Debug, Clone)]
pub(super) struct GrantCacheEntry {
    pub(super) grant: GrantRes,
    pub(super) checked_at: i64,
    pub(super) generation: i64,
}

#[derive(Default)]
pub(super) struct SessionRuntime {
    pub(super) codes: HashMap<String, MintCode>,
    pub(super) handoffs: HashMap<String, HandoffCode>,
    pub(super) grants: HashMap<String, GrantCacheEntry>,
    pub(super) rates: RateLimiter,
    pub(super) keys_tried_at: Option<i64>,
}

pub struct SessionManager {
    pub(super) files: Arc<ConnectFiles>,
    pub(super) static_token: Option<String>,
    pub(super) routes: Arc<Mutex<Vec<ReportedEndpoint>>>,
    pub(super) runtime: Mutex<SessionRuntime>,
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
        let claims = self
            .verify_and_consume_relay(host, &link, "mint", jws_body)
            .await?;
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
        if let Some(handoff) = req.handoff.as_deref().filter(|s| !s.is_empty()) {
            let issued = self
                .exchange_handoff(host, origin, handoff, &req.proof)
                .await?;
            return Ok(ExchangeOutcome::Issued(issued));
        }
        let code = req
            .code
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ConnectError::http(400, "bad_request", "missing code"))?;
        self.exchange_code(host, origin, code, &req).await
    }

    pub async fn handoff(
        &self,
        host: &dyn Host,
        origin: &str,
        session: &ConnectSession,
        req: HandoffReq,
    ) -> Result<HandoffRes, ConnectError> {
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
        self.issue_handoff(host, origin, session, req.target).await
    }

    pub async fn issue_handoff(
        &self,
        host: &dyn Host,
        origin: &str,
        session: &ConnectSession,
        target: String,
    ) -> Result<HandoffRes, ConnectError> {
        let now = host.now_secs();
        let link = require_link(host).await?;
        if target == origin || !self.is_allowed_origin(&link, &target) {
            return Err(ConnectError::http(400, "invalid_target", "invalid target"));
        }
        self.check_rate(&format!("handoff:{}", session.id), 10, now)?;
        let source = load_handoff_source(host, &session.id).await?;
        let code = random_b64url(32)?;
        let mut rt = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        rt.handoffs.retain(|_, h| now < h.expires_at);
        rt.handoffs.insert(
            sha256_b64url(code.as_bytes()),
            HandoffCode {
                source_id: source.id,
                jkt: source.jkt,
                trusted_jkt: source.trusted_jkt,
                target,
                expires_at: now.saturating_add(HANDOFF_CODE_TTL_SECS),
            },
        );
        Ok(HandoffRes { code })
    }

    pub async fn logout(&self, host: &dyn Host, session_id: &str) -> Result<(), ConnectError> {
        store::revoke_session(host, session_id).await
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
        req: &ExchangeReq,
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
                &req.proof,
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
        let device_label = normalize_device_label(req.device_label.as_deref());
        self.take_mint_code(&hash);
        store::delete_pending_approval(host, &entry.jkt).await?;
        self.record_trusted_device(host, &entry.jkt, &device_label, now)
            .await?;
        let issued = self
            .create_new_session(
                host,
                NewSessionCtx {
                    origin,
                    entry: &entry,
                    settings: &settings,
                    device_label: &device_label,
                },
            )
            .await?;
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
        if verified.jkt == entry.jkt {
            return Err(ConnectError::http(403, "invalid_proof", "same device key"));
        }
        let mut next = load_handoff_source(host, &entry.source_id).await?;
        let token = random_b64url(32)?;
        let id = format!("cs_{}", random_b64url(24)?);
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
        ctx: NewSessionCtx<'_>,
    ) -> Result<ExchangeRes, ConnectError> {
        let now = host.now_secs();
        let token = random_b64url(32)?;
        let id = format!("cs_{}", random_b64url(24)?);
        let end = now.saturating_add(SESSION_ABSOLUTE_SECS);
        let access_secs = i64::try_from(ctx.settings.access_secs).unwrap_or(900);
        let access_until = now.saturating_add(access_secs).min(end);
        let session = ConnectSession {
            id,
            device: ctx.device_label.to_owned(),
            relay_device: ctx.entry.relay_device.clone(),
            origin: ctx.origin.to_owned(),
            jkt: ctx.entry.jkt.clone(),
            trusted_jkt: Some(ctx.entry.jkt.clone()),
            user: ctx.entry.user.clone(),
            epoch: ctx.entry.epoch,
            generation: ctx.entry.generation,
            token_hash: sha256_b64url(token.as_bytes()),
            prev_token_hash: None,
            prev_valid_until: None,
            created: now,
            grant_checked_at: now,
            access_until,
            end,
        };
        store::put_session(host, &session).await?;
        Ok(build_exchange_res(ctx.origin, &session, token, now))
    }

    async fn record_trusted_device(
        &self,
        host: &dyn Host,
        jkt: &str,
        label: &str,
        now: i64,
    ) -> Result<(), ConnectError> {
        let existing = store::get_device(host, jkt).await?;
        let device = match existing {
            Some(mut dev) => {
                dev.last_seen = now;
                if dev.label.trim().is_empty() {
                    dev.label = label.to_owned();
                }
                dev
            }
            None => TrustedDevice {
                jkt: jkt.to_owned(),
                verification_code: device_verification_code(jkt),
                label: label.to_owned(),
                trusted_at: now,
                last_seen: now,
            },
        };
        store::put_device(host, &device).await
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

    pub(super) async fn verify_proof_and_nonce(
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

    pub(super) fn is_allowed_origin(&self, link: &LinkRecord, origin: &str) -> bool {
        if link.app == origin {
            return true;
        }
        self.routes
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .any(|e| e.http_base_url.trim_end_matches('/') == origin)
    }

    pub(super) fn check_rate(&self, key: &str, limit: u32, now_secs: i64) -> Result<(), ConnectError> {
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

    pub(super) fn cached_grant(
        &self,
        relay_device: &str,
        generation: i64,
        now: i64,
    ) -> Option<GrantRes> {
        let rt = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        let entry = rt.grants.get(relay_device)?;
        if entry.generation == generation && now.saturating_sub(entry.checked_at) <= GRANT_CACHE_SECS
        {
            Some(entry.grant.clone())
        } else {
            None
        }
    }

    pub(super) fn cache_grant(
        &self,
        relay_device: &str,
        generation: i64,
        grant: GrantRes,
        now: i64,
    ) {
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

struct NewSessionCtx<'a> {
    origin: &'a str,
    entry: &'a MintCode,
    settings: &'a ConnectSettings,
    device_label: &'a str,
}

fn normalize_device_label(label: Option<&str>) -> String {
    label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| "Browser".to_owned(), ToOwned::to_owned)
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

async fn load_handoff_source(host: &dyn Host, id: &str) -> Result<ConnectSession, ConnectError> {
    let invalid = || ConnectError::http(403, "invalid_handoff", "invalid handoff");
    let session = store::get_session(host, id).await?.ok_or_else(invalid)?;
    let AuthOutcome::Session(source) =
        admit(host, session, host.now_secs(), Admission::Access).await?
    else {
        return Err(invalid());
    };
    let Some(trusted_jkt) = source.trusted_jkt.as_deref() else {
        return Err(ConnectError::http(
            403,
            "sign_in_again",
            "This sign-in cannot move to another address. Open /connect and sign in again on this device, then retry.",
        ));
    };
    if store::get_device(host, trusted_jkt).await?.is_none() {
        return Err(invalid());
    }
    Ok(*source)
}

async fn require_link(host: &dyn Host) -> Result<LinkRecord, ConnectError> {
    match store::get_link(host).await? {
        Some(link) if link.linked => Ok(link),
        _ => Err(ConnectError::http(404, "not_linked", "not linked")),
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
