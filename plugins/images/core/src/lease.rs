use crate::types::{
    BuildLease, DEFAULT_BUILD_TIMEOUT_MS, EnsureState, HostBuildRecord, LEASE_GRACE_SECS,
    MAX_LEASE_TTL_SECS,
};

pub fn lease_ttl_secs(timeout_ms: Option<u64>) -> u64 {
    let timeout_secs = timeout_ms.unwrap_or(DEFAULT_BUILD_TIMEOUT_MS).div_ceil(1_000);
    timeout_secs
        .saturating_add(LEASE_GRACE_SECS)
        .min(MAX_LEASE_TTL_SECS)
}

pub fn is_lease_active(lease: &BuildLease, now_secs: u64) -> bool {
    lease.expires_at_secs > now_secs
}

pub fn can_acquire_lease(existing: Option<&BuildLease>, now_secs: u64) -> bool {
    existing.is_none_or(|lease| !is_lease_active(lease, now_secs))
}

pub fn compute_ensure_state(
    wanted_tag: &str,
    record: Option<&HostBuildRecord>,
    lease: Option<&BuildLease>,
    now_secs: u64,
) -> (EnsureState, Option<String>) {
    if let Some(rec) = record
        && rec.tag == wanted_tag
        && rec.last_error.is_none()
    {
        return (EnsureState::Ready, None);
    }
    if let Some(active) = lease
        && is_lease_active(active, now_secs)
        && active.tag == wanted_tag
    {
        return (EnsureState::Building, None);
    }
    if let Some(rec) = record
        && rec.tag == wanted_tag
        && rec.last_error.is_some()
    {
        return (EnsureState::Failed, rec.last_error.clone());
    }
    (EnsureState::Missing, None)
}
