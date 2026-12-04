use crate::crypto::{DpopExpect, constant_time_eq_str, random_b64url, sha256_b64url};
use crate::host::Host;
use crate::models::{
    AuthCredentials, AuthOutcome, ConnectError, ConnectSession, ConnectSettings, RenewRes,
    TOKEN_OVERLAP_SECS,
};
use crate::relay::{GrantRes, RelayClient};
use crate::store;

use super::SessionManager;

pub(super) enum Admission {
    Access,
    Renew,
}

struct RotateInput<'a> {
    origin: &'a str,
    session: &'a ConnectSession,
    settings: &'a ConnectSettings,
    grace: bool,
}

impl SessionManager {
    pub fn has_static_token(&self) -> bool {
        self.static_token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty())
    }

    pub async fn find_session_for_renew(
        &self,
        host: &dyn Host,
        creds: &AuthCredentials,
    ) -> Result<Option<ConnectSession>, ConnectError> {
        if creds.tailscale_funnel {
            return Err(ConnectError::http(
                403,
                "funnel_blocked",
                "tailscale funnel requests are rejected",
            ));
        }
        let dpop_token = creds
            .authorization
            .as_deref()
            .and_then(|auth| auth.strip_prefix("DPoP "))
            .map(str::trim)
            .filter(|t| !t.is_empty());
        let (token, require_origin) = match dpop_token {
            Some(tok) => (tok, false),
            None => match creds.cookie.as_deref().filter(|c| !c.is_empty()) {
                Some(tok) => (tok, true),
                None => return Ok(None),
            },
        };
        let now = host.now_secs();
        let hash = sha256_b64url(token.as_bytes());
        let Some(session) = store::find_session_by_token_hash(host, &hash, now).await? else {
            return Ok(None);
        };
        if require_origin && !creds.origin.is_empty() && session.origin != creds.origin {
            return Ok(None);
        }
        match admit(host, session, now, Admission::Renew).await? {
            AuthOutcome::Session(session) => Ok(Some(*session)),
            _ => Ok(None),
        }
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
                && self
                    .static_token
                    .as_deref()
                    .is_some_and(|expected| constant_time_eq_str(expected, token.trim()))
            {
                return Ok(AuthOutcome::StaticToken);
            }
        }
        if let Some(cookie) = creds.cookie.as_deref().filter(|c| !c.is_empty()) {
            return self.authenticate_cookie(host, &creds.origin, cookie).await;
        }
        Ok(AuthOutcome::Unauthorized)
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
        admit(host, session, now, Admission::Access).await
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
        admit(host, session, now, Admission::Access).await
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

pub(crate) async fn is_session_valid(host: &dyn Host, id: &str) -> bool {
    let Ok(Some(session)) = store::get_session(host, id).await else {
        return false;
    };
    matches!(
        admit(host, session, host.now_secs(), Admission::Access).await,
        Ok(AuthOutcome::Session(_))
    )
}

pub(super) async fn admit(
    host: &dyn Host,
    session: ConnectSession,
    now: i64,
    admission: Admission,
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
    let expired = matches!(admission, Admission::Access) && now >= session.access_until;
    if store::is_session_revoked(host, &session.id).await? {
        return Ok(AuthOutcome::Ended);
    }
    if expired {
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
