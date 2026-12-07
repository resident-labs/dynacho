use std::collections::HashSet;
use std::time::Duration;

use dyna_accounts_contracts::{AccountState, BalanceState};

use super::rank::{
    QuotaHealth, RoutingPolicy, compute_rank, quota_window_applies, reading_is_fresh,
};
use super::{
    QuotaError, QuotaRouter, QuotaState, Recheck, active_cooldown_remaining_ms,
    persisted_limit_until,
};
use crate::store::{AccountRecord, AccountStore, StoreError};

pub(crate) enum PoolEvidence {
    Undated,
    At(i64),
    None,
}

struct PoolBlock {
    deadline_ms: Option<i64>,
    undated: bool,
}

pub(crate) fn recheck_from(evidence: PoolEvidence) -> Recheck {
    match evidence {
        PoolEvidence::At(retry_at_ms) => Recheck::Deferred(retry_at_ms),
        PoolEvidence::Undated | PoolEvidence::None => Recheck::NotDeferred,
    }
}

pub(crate) fn account_recheck(
    router: &QuotaRouter,
    provider_id: &str,
    model: &str,
    account_id: &str,
    now_ms: i64,
) -> Recheck {
    match account_evidence(router, provider_id, model, account_id, now_ms) {
        Ok(Some(deadline)) => Recheck::Deferred(deadline),
        Ok(None) | Err(_) => Recheck::NotDeferred,
    }
}

pub(crate) fn account_evidence(
    router: &QuotaRouter,
    provider_id: &str,
    model: &str,
    account_id: &str,
    now_ms: i64,
) -> Result<Option<i64>, QuotaError> {
    let Some(account) = router.store.get_account(account_id)? else {
        return Ok(None);
    };
    if account.provider_id != provider_id || account.state != AccountState::Active {
        return Ok(None);
    }
    let state = router.state.read().map_err(|_| QuotaError::LockPoisoned)?;
    Ok(usable_deadline_ms(
        &router.store,
        &state,
        &account,
        model,
        now_ms,
    )?)
}

fn usable_deadline_ms(
    store: &AccountStore,
    state: &QuotaState,
    account: &AccountRecord,
    model: &str,
    now_ms: i64,
) -> Result<Option<i64>, StoreError> {
    let block = pool_block(store, state, account, model, now_ms)?;
    if block.undated {
        return Ok(None);
    }
    let ranked = rank_recovery_ms(state, account, model, now_ms);
    Ok(match (block.deadline_ms, ranked) {
        (Some(blocked), Some(ranked)) => Some(blocked.max(ranked)),
        (blocked, ranked) => blocked.or(ranked),
    })
}

pub(crate) fn pool_evidence(
    router: &QuotaRouter,
    provider_id: &str,
    model: &str,
    tried: &HashSet<String>,
    now_ms: i64,
) -> Result<PoolEvidence, QuotaError> {
    let accounts = router.store.list_accounts(Some(provider_id))?;
    let state = router.state.read().map_err(|_| QuotaError::LockPoisoned)?;
    let mut earliest: Option<i64> = None;
    for account in &accounts {
        if account.state != AccountState::Active || tried.contains(&account.id) {
            continue;
        }
        let block = pool_block(&router.store, &state, account, model, now_ms)?;
        if block.undated {
            return Ok(PoolEvidence::Undated);
        }
        let Some(deadline) = block.deadline_ms else {
            return Ok(PoolEvidence::None);
        };
        let deadline = match rank_recovery_ms(&state, account, model, now_ms) {
            Some(ranked) => deadline.max(ranked),
            None => deadline,
        };
        earliest = Some(earliest.map_or(deadline, |held| held.min(deadline)));
    }
    Ok(match earliest {
        Some(deadline) => PoolEvidence::At(deadline),
        None => PoolEvidence::None,
    })
}

pub(crate) fn alternative_deadline(
    router: &QuotaRouter,
    provider_id: &str,
    model: &str,
    owner_id: &str,
    now_ms: i64,
) -> Result<Option<i64>, QuotaError> {
    let accounts = router.store.list_accounts(Some(provider_id))?;
    let state = router.state.read().map_err(|_| QuotaError::LockPoisoned)?;
    let mut earliest: Option<i64> = None;
    for account in &accounts {
        if account.id == owner_id || account.state != AccountState::Active {
            continue;
        }
        if let Some(deadline) = usable_deadline_ms(&router.store, &state, account, model, now_ms)? {
            earliest = Some(earliest.map_or(deadline, |held| held.min(deadline)));
        }
    }
    Ok(earliest)
}

fn rank_recovery_ms(
    state: &QuotaState,
    account: &AccountRecord,
    model: &str,
    now_ms: i64,
) -> Option<i64> {
    let rank = compute_rank(
        state.readings.get(&account.id),
        model,
        now_ms / 1000,
        RoutingPolicy::failover(),
    );
    if rank.health == QuotaHealth::Spent {
        rank.recovers_at.map(|reset| reset.saturating_mul(1000))
    } else {
        None
    }
}

fn pool_block(
    store: &AccountStore,
    state: &QuotaState,
    account: &AccountRecord,
    model: &str,
    now_ms: i64,
) -> Result<PoolBlock, StoreError> {
    let now_secs = now_ms / 1000;
    let mut deadline_ms = active_cooldown_remaining_ms(state, &account.id, model, now_ms)
        .map(|remaining| now_ms.saturating_add(remaining));
    if let Some(until) = persisted_limit_until(store, &account.id, model, now_secs)? {
        let ms = until.saturating_mul(1000);
        deadline_ms = Some(deadline_ms.unwrap_or(0).max(ms));
    }
    let mut undated = false;
    if let Some(reading) = state
        .readings
        .get(&account.id)
        .filter(|reading| reading_is_fresh(reading, now_secs))
    {
        undated = reading.balance == BalanceState::Empty;
        for window in &reading.windows {
            if window.used_percent < 100.0 || !quota_window_applies(window, model) {
                continue;
            }
            match window.reset_at {
                Some(reset_at) if reset_at <= now_secs => {}
                Some(reset_at) => {
                    let ms = reset_at.saturating_mul(1000);
                    deadline_ms = Some(deadline_ms.unwrap_or(0).max(ms));
                }
                None => undated = true,
            }
        }
    }
    Ok(PoolBlock {
        deadline_ms,
        undated,
    })
}

pub(crate) fn duration_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}
