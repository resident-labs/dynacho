pub mod continuing;
mod handoff;
pub mod rank;
mod recheck;
mod start;
pub mod status;

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dyna_accounts_contracts::{
    AccountState, AcquireAccountRes, BalanceState, QuotaReading, QuotaWindow, RoutingAccountView,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::store::{AccountRecord, AccountStore, StoreError, StoredLimit};
use rank::{
    AccountRank, QuotaHealth, RoutingPolicy, canonical_model_key, compare_ranks, compute_rank,
    quota_window_applies, reading_is_current, reading_is_fresh,
};

pub const LONG_WINDOW_SECONDS: i64 = 86_400;
pub const LONG_FLOOR_PERCENT: f64 = 3.0;
pub const LONG_RESERVE_PERCENT: f64 = 10.0;
pub const RESERVE_HORIZON_SECS: i64 = 24 * 3600;
pub const SESSION_CEILING_PERCENT: f64 = 90.0;
pub const PACE_MINIMUM_SECS: i64 = 30 * 60;
pub const REFRESH_INTERVAL_SECS: i64 = 10 * 60;
pub const MAX_READING_AGE_SECS: i64 = 6 * 3600;
pub const REFUSAL_WINDOW_SECS: i64 = 0;
pub const DEFAULT_REFUSAL_TTL_SECS: i64 = 10 * 60;

#[derive(Debug, Clone)]
pub struct RouteRequest {
    pub provider_id: String,
    pub model: String,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionReason {
    SoftPin,
    DurableAffinity,
    Preferred,
    SoonestReset,
}

#[derive(Debug, Clone)]
pub struct RouteSelection {
    pub account: AccountRecord,
    pub reason: SelectionReason,
}

#[derive(Debug, Clone)]
pub(crate) struct SwitchEffect {
    pub session_id: String,
    pub provider_id: String,
    pub from_account_id: String,
    pub loop_turn_id: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recheck {
    NotDeferred,
    Deferred(i64),
}

#[derive(Debug, Clone)]
pub(crate) struct AcquireDecision {
    pub res: AcquireAccountRes,
    pub recheck: Recheck,
    pub effect: Option<SwitchEffect>,
}

impl AcquireDecision {
    pub(crate) fn new(res: AcquireAccountRes) -> Self {
        Self {
            res,
            recheck: Recheck::NotDeferred,
            effect: None,
        }
    }

    pub(crate) fn recheck(mut self, recheck: Recheck) -> Self {
        self.recheck = recheck;
        self
    }

    pub(crate) fn switch(
        mut self,
        session_id: &str,
        provider_id: &str,
        loop_turn_id: Option<u64>,
    ) -> Self {
        let from_account_id = match &self.res {
            AcquireAccountRes::Switch { from_account_id } => from_account_id.clone(),
            _ => return self,
        };
        self.effect = Some(SwitchEffect {
            session_id: session_id.to_owned(),
            provider_id: provider_id.to_owned(),
            from_account_id,
            loop_turn_id,
        });
        self
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum QuotaError {
    #[error("no eligible accounts for provider '{0}'")]
    NoAccounts(String),

    #[error("all eligible accounts are cooling down")]
    Cooldown { retry_after: Duration },

    #[error("all eligible accounts have exhausted quota")]
    AllSpent { retry_after: Option<Duration> },

    #[error("store error: {0}")]
    Store(#[from] StoreError),

    #[error("quota router lock poisoned")]
    LockPoisoned,
}

#[derive(Default)]
pub(crate) struct QuotaState {
    pub(crate) readings: HashMap<String, QuotaReading>,
    pub(crate) cooldowns: HashMap<(String, Option<String>), i64>,
    pub(crate) soft_pins: HashMap<(String, String), String>,
}

pub struct QuotaRouter {
    pub(crate) store: Arc<AccountStore>,
    pub(crate) state: RwLock<QuotaState>,
}

impl QuotaRouter {
    pub fn new(store: Arc<AccountStore>) -> Self {
        Self {
            store,
            state: RwLock::new(QuotaState::default()),
        }
    }

    pub fn publish_reading(
        &self,
        account_id: &str,
        reading: QuotaReading,
    ) -> Result<bool, QuotaError> {
        if self.store.get_account(account_id)?.is_none() {
            return Ok(false);
        }
        let mut state = self.state.write().map_err(|_| QuotaError::LockPoisoned)?;
        if let Some(current) = state.readings.get(account_id)
            && current.observed_at > reading.observed_at
        {
            return Ok(false);
        }
        state.readings.insert(account_id.to_owned(), reading);
        Ok(true)
    }

    pub fn get_reading(
        &self,
        account_id: &str,
        now_secs: i64,
    ) -> Result<Option<QuotaReading>, QuotaError> {
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        Ok(state
            .readings
            .get(account_id)
            .filter(|reading| reading_is_current(reading, now_secs))
            .cloned())
    }

    pub async fn record_refusal(
        &self,
        account_id: &str,
        model: Option<&str>,
        reset_at: Option<i64>,
        now_secs: i64,
    ) -> Result<(), QuotaError> {
        let until = reset_at.unwrap_or_else(|| now_secs.saturating_add(DEFAULT_REFUSAL_TTL_SECS));
        let scope = model.filter(|m| !m.is_empty()).map(str::to_owned);
        self.store
            .set_limit(
                account_id,
                StoredLimit {
                    until,
                    model: scope.clone(),
                    observed_at: now_secs,
                },
            )
            .await?;
        let reading = self.build_refusal_reading(account_id, scope, until, now_secs)?;
        self.publish_reading(account_id, reading).map(|_| ())
    }

    fn build_refusal_reading(
        &self,
        account_id: &str,
        scope: Option<String>,
        until: i64,
        now_secs: i64,
    ) -> Result<QuotaReading, QuotaError> {
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        let stored = state.readings.get(account_id);
        let current = stored.filter(|r| reading_is_fresh(r, now_secs));
        let mut windows = current.map(|r| r.windows.clone()).unwrap_or_default();
        windows.retain(|w| {
            w.window_secs != REFUSAL_WINDOW_SECS || (scope.is_some() && w.model != scope)
        });
        let balance = stored.map_or(BalanceState::Subscription, |r| r.balance);
        windows.push(QuotaWindow {
            model: scope,
            window_secs: REFUSAL_WINDOW_SECS,
            used_percent: 100.0,
            reset_at: Some(until),
        });
        Ok(QuotaReading {
            observed_at: now_secs,
            windows,
            balance,
        })
    }

    pub async fn clear_limit(&self, account_id: &str) -> Result<(), QuotaError> {
        self.store.clear_limit(account_id).await?;
        self.clear_runtime_limits(account_id)
    }

    pub async fn resume_quarantined(
        &self,
        account_id: &str,
        now_secs: i64,
    ) -> Result<AccountRecord, QuotaError> {
        self.store.require_quarantined(account_id)?;
        self.clear_limit(account_id).await?;
        self.store
            .resume_quarantined(account_id, now_secs)
            .await
            .map_err(QuotaError::Store)
    }

    fn clear_runtime_limits(&self, account_id: &str) -> Result<(), QuotaError> {
        let mut state = self.state.write().map_err(|_| QuotaError::LockPoisoned)?;
        if let Some(reading) = state.readings.get_mut(account_id) {
            reading
                .windows
                .retain(|w| w.window_secs != REFUSAL_WINDOW_SECS);
        }
        state.cooldowns.retain(|(id, _), _| id != account_id);
        Ok(())
    }

    pub fn record_cooldown(
        &self,
        account_id: &str,
        model: Option<&str>,
        duration: Duration,
        now_ms: i64,
    ) -> Result<(), QuotaError> {
        let until_ms = now_ms.saturating_add(duration_to_i64_ms(duration));
        let key = (
            account_id.to_owned(),
            model.filter(|m| !m.is_empty()).map(canonical_model_key),
        );
        let mut state = self.state.write().map_err(|_| QuotaError::LockPoisoned)?;
        match state.cooldowns.get(&key) {
            Some(existing) if *existing >= until_ms => {}
            _ => {
                state.cooldowns.insert(key, until_ms);
            }
        }
        Ok(())
    }

    pub fn evict_account(&self, account_id: &str) -> Result<(), QuotaError> {
        let mut state = self.state.write().map_err(|_| QuotaError::LockPoisoned)?;
        state.readings.remove(account_id);
        state.cooldowns.retain(|(id, _), _| id != account_id);
        state.soft_pins.retain(|_, pinned| pinned != account_id);
        Ok(())
    }

    pub fn set_soft_pin(
        &self,
        session_id: impl Into<String>,
        provider_id: impl Into<String>,
        account_id: impl Into<String>,
    ) -> Result<(), QuotaError> {
        let mut state = self.state.write().map_err(|_| QuotaError::LockPoisoned)?;
        state
            .soft_pins
            .insert((session_id.into(), provider_id.into()), account_id.into());
        Ok(())
    }

    pub fn clear_soft_pin(&self, session_id: &str, provider_id: &str) -> Result<(), QuotaError> {
        let mut state = self.state.write().map_err(|_| QuotaError::LockPoisoned)?;
        state
            .soft_pins
            .remove(&(session_id.to_owned(), provider_id.to_owned()));
        Ok(())
    }

    pub fn clear_session_soft_pins(&self, session_id: &str) -> Result<(), QuotaError> {
        let mut state = self.state.write().map_err(|_| QuotaError::LockPoisoned)?;
        state.soft_pins.retain(|(sid, _), _| sid != session_id);
        Ok(())
    }

    pub fn get_soft_pin(
        &self,
        session_id: &str,
        provider_id: &str,
    ) -> Result<Option<String>, QuotaError> {
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        Ok(state
            .soft_pins
            .get(&(session_id.to_owned(), provider_id.to_owned()))
            .cloned())
    }

    pub fn select_account_ms(
        &self,
        req: &RouteRequest,
        tried: &HashSet<String>,
        now_ms: i64,
    ) -> Result<RouteSelection, QuotaError> {
        let now_secs = now_ms / 1000;
        let accounts = self.store.list_accounts(Some(&req.provider_id))?;
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        let policy = if tried.is_empty() {
            RoutingPolicy::gates()
        } else {
            RoutingPolicy::failover()
        };
        let input = FilterInput { req, tried, now_ms };
        let candidates = self.filter_candidates(&accounts, &state, &input)?;
        let ranked = rank_candidates(&candidates, &state, &req.model, now_secs, policy);
        if let Some(sel) = self.pick_pinned_or_preferred(req, &state, &ranked)? {
            return Ok(sel);
        }
        ranked
            .into_iter()
            .next()
            .map(|(account, _)| RouteSelection {
                account,
                reason: SelectionReason::SoonestReset,
            })
            .ok_or_else(|| QuotaError::NoAccounts(req.provider_id.clone()))
    }

    pub fn routing_snapshot(
        &self,
        provider_id: &str,
        model: &str,
        now_secs: i64,
    ) -> Result<Vec<RoutingAccountView>, QuotaError> {
        let now_ms = now_secs.saturating_mul(1000);
        let accounts = self.store.list_accounts(Some(provider_id))?;
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        let mut views = Vec::with_capacity(accounts.len());
        let mut eligible = Vec::new();
        for acc in accounts {
            if let Some(blocked) = blocked_snapshot_view(&self.store, &acc, &state, model, now_ms) {
                views.push(blocked);
            } else {
                eligible.push(acc);
            }
        }
        let ranked = rank_candidates(&eligible, &state, model, now_secs, RoutingPolicy::gates());
        append_ranked_views(&mut views, ranked);
        sort_snapshot_views(&mut views);
        Ok(views)
    }

    fn pick_pinned_or_preferred(
        &self,
        req: &RouteRequest,
        state: &QuotaState,
        ranked: &[(AccountRecord, AccountRank)],
    ) -> Result<Option<RouteSelection>, QuotaError> {
        if let Some(session_id) = req.session_id.as_deref() {
            if let Some(pin_id) = state
                .soft_pins
                .get(&(session_id.to_owned(), req.provider_id.clone()))
                && let Some((acc, _)) = ranked
                    .iter()
                    .find(|(a, r)| a.id == *pin_id && r.health == QuotaHealth::Clear)
            {
                return Ok(Some(RouteSelection {
                    account: acc.clone(),
                    reason: SelectionReason::SoftPin,
                }));
            }
            if let Some(aff_id) = self
                .store
                .get_session_affinity(session_id, &req.provider_id)?
                && let Some((acc, _)) = ranked
                    .iter()
                    .find(|(a, r)| a.id == aff_id && r.health != QuotaHealth::Spent)
            {
                return Ok(Some(RouteSelection {
                    account: acc.clone(),
                    reason: SelectionReason::DurableAffinity,
                }));
            }
        }
        if let Some(pref_id) = self.store.get_preference(&req.provider_id)?
            && let Some((acc, _)) = ranked
                .iter()
                .find(|(a, r)| a.id == pref_id && r.health == QuotaHealth::Clear)
        {
            return Ok(Some(RouteSelection {
                account: acc.clone(),
                reason: SelectionReason::Preferred,
            }));
        }
        Ok(None)
    }
}

fn append_ranked_views(
    views: &mut Vec<RoutingAccountView>,
    ranked: Vec<(AccountRecord, AccountRank)>,
) {
    let mut next_rank = 1_usize;
    for (acc, rank) in ranked {
        if rank.health == QuotaHealth::Spent {
            views.push(RoutingAccountView {
                account_id: acc.id,
                state: "spent".to_owned(),
                rank: None,
                deadline: rank.recovers_at,
                reason: Some("quota_spent".to_owned()),
            });
            continue;
        }
        views.push(RoutingAccountView {
            account_id: acc.id,
            state: "eligible".to_owned(),
            rank: Some(next_rank),
            deadline: rank.deadline,
            reason: None,
        });
        next_rank += 1;
    }
}

fn sort_snapshot_views(views: &mut [RoutingAccountView]) {
    views.sort_by(|a, b| match (a.rank, b.rank) {
        (Some(ra), Some(rb)) => ra.cmp(&rb),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.account_id.cmp(&b.account_id),
    });
}

fn blocked_snapshot_view(
    store: &AccountStore,
    acc: &AccountRecord,
    state: &QuotaState,
    model: &str,
    now_ms: i64,
) -> Option<RoutingAccountView> {
    if acc.state != AccountState::Active {
        return Some(RoutingAccountView {
            account_id: acc.id.clone(),
            state: state_str(acc.state).to_owned(),
            rank: None,
            deadline: None,
            reason: acc.reason.clone(),
        });
    }
    if active_cooldown_remaining_ms(state, &acc.id, model, now_ms).is_some() {
        return Some(RoutingAccountView {
            account_id: acc.id.clone(),
            state: "cooldown".to_owned(),
            rank: None,
            deadline: None,
            reason: None,
        });
    }
    let now_secs = now_ms / 1000;
    if let Some(until) = active_persisted_limit(store, &acc.id, model, now_secs) {
        return Some(RoutingAccountView {
            account_id: acc.id.clone(),
            state: "spent".to_owned(),
            rank: None,
            deadline: Some(until),
            reason: Some("quota_spent".to_owned()),
        });
    }
    None
}

fn state_str(state: AccountState) -> &'static str {
    match state {
        AccountState::Active => "active",
        AccountState::Staged => "staged",
        AccountState::Quarantined => "quarantined",
        AccountState::SignInExpired => "sign_in_expired",
    }
}

struct FilterInput<'a> {
    req: &'a RouteRequest,
    tried: &'a HashSet<String>,
    now_ms: i64,
}

impl QuotaRouter {
    fn filter_candidates(
        &self,
        accounts: &[AccountRecord],
        state: &QuotaState,
        input: &FilterInput<'_>,
    ) -> Result<Vec<AccountRecord>, QuotaError> {
        let now_secs = input.now_ms / 1000;
        let mut eligible = Vec::new();
        let mut min_cooldown_ms: Option<i64> = None;
        let mut min_spent_recovery: Option<i64> = None;
        let mut had_spent = false;
        for acc in accounts {
            if acc.state != AccountState::Active || input.tried.contains(&acc.id) {
                continue;
            }
            if let Some(rem) =
                active_cooldown_remaining_ms(state, &acc.id, &input.req.model, input.now_ms)
            {
                min_cooldown_ms = Some(min_cooldown_ms.map_or(rem, |m| m.min(rem)));
                continue;
            }
            if let Some(recovery) =
                freshly_spent(&self.store, state, acc, &input.req.model, now_secs)
            {
                had_spent = true;
                if let Some(rec) = recovery {
                    min_spent_recovery = Some(min_spent_recovery.map_or(rec, |m| m.min(rec)));
                }
                continue;
            }
            eligible.push(acc.clone());
        }
        if !eligible.is_empty() {
            return Ok(eligible);
        }
        empty_candidates_error(
            &input.req.provider_id,
            min_cooldown_ms,
            had_spent,
            min_spent_recovery,
            now_secs,
        )
    }
}

fn empty_candidates_error(
    provider_id: &str,
    min_cooldown_ms: Option<i64>,
    had_spent: bool,
    min_spent_recovery: Option<i64>,
    now_secs: i64,
) -> Result<Vec<AccountRecord>, QuotaError> {
    if let Some(rem_ms) = min_cooldown_ms {
        let ms = u64::try_from(rem_ms.max(1)).unwrap_or(1);
        return Err(QuotaError::Cooldown {
            retry_after: Duration::from_millis(ms),
        });
    }
    if had_spent {
        let retry_after = min_spent_recovery.and_then(|rec| {
            u64::try_from(rec.saturating_sub(now_secs))
                .ok()
                .filter(|&s| s > 0)
                .map(Duration::from_secs)
        });
        return Err(QuotaError::AllSpent { retry_after });
    }
    Err(QuotaError::NoAccounts(provider_id.to_owned()))
}

fn rank_candidates(
    candidates: &[AccountRecord],
    state: &QuotaState,
    model: &str,
    now_secs: i64,
    policy: RoutingPolicy,
) -> Vec<(AccountRecord, AccountRank)> {
    let mut ranked: Vec<(AccountRecord, AccountRank)> = candidates
        .iter()
        .map(|acc| {
            let reading = state.readings.get(&acc.id);
            let rank = compute_rank(reading, model, now_secs, policy);
            (acc.clone(), rank)
        })
        .collect();
    ranked.sort_by(|(a, ra), (b, rb)| compare_ranks(ra, rb, &a.id, &b.id));
    ranked
}

pub(crate) fn persisted_limit_until(
    store: &AccountStore,
    account_id: &str,
    model: &str,
    now_secs: i64,
) -> Result<Option<i64>, StoreError> {
    let Some(limit) = store.get_limit(account_id)? else {
        return Ok(None);
    };
    if limit.until <= now_secs {
        return Ok(None);
    }
    if let Some(scope) = limit.model.as_deref() {
        let canonical_scope = canonical_model_key(scope);
        if !canonical_scope.is_empty() && !canonical_model_key(model).contains(&canonical_scope) {
            return Ok(None);
        }
    }
    Ok(Some(limit.until))
}

pub(crate) fn active_persisted_limit(
    store: &AccountStore,
    account_id: &str,
    model: &str,
    now_secs: i64,
) -> Option<i64> {
    persisted_limit_until(store, account_id, model, now_secs)
        .ok()
        .flatten()
}

pub(crate) fn account_pauses_session(account: &AccountRecord, provider_id: &str) -> bool {
    account.provider_id == provider_id
        && matches!(
            account.state,
            AccountState::Quarantined | AccountState::SignInExpired
        )
}

pub(crate) fn freshly_spent(
    store: &AccountStore,
    state: &QuotaState,
    acc: &AccountRecord,
    model: &str,
    now_secs: i64,
) -> Option<Option<i64>> {
    if let Some(until) = active_persisted_limit(store, &acc.id, model, now_secs) {
        return Some(Some(until));
    }
    let reading = state.readings.get(&acc.id)?;
    if !reading_is_fresh(reading, now_secs) {
        return None;
    }
    let mut spent = reading.balance == BalanceState::Empty;
    let mut undated = spent;
    let mut recovers: Option<i64> = None;
    for window in &reading.windows {
        if window.used_percent < 100.0 || !quota_window_applies(window, model) {
            continue;
        }
        if window.reset_at.is_some_and(|reset_at| reset_at <= now_secs) {
            continue;
        }
        spent = true;
        match window.reset_at {
            None => undated = true,
            Some(reset_at) => {
                recovers = Some(recovers.map_or(reset_at, |r| r.max(reset_at)));
            }
        }
    }
    spent.then_some(if undated { None } else { recovers })
}

pub(crate) fn active_cooldown_remaining_ms(
    state: &QuotaState,
    account_id: &str,
    model: &str,
    now_ms: i64,
) -> Option<i64> {
    let global = state
        .cooldowns
        .get(&(account_id.to_owned(), None))
        .map(|until_ms| until_ms.saturating_sub(now_ms))
        .filter(|&rem| rem > 0);
    let scoped = if model.is_empty() {
        None
    } else {
        state
            .cooldowns
            .get(&(account_id.to_owned(), Some(canonical_model_key(model))))
            .map(|until_ms| until_ms.saturating_sub(now_ms))
            .filter(|&rem| rem > 0)
    };
    match (global, scoped) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

fn duration_to_i64_ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub fn now_unix_secs() -> i64 {
    now_unix_ms() / 1000
}
