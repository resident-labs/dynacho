use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::store::{AccountRecord, AccountState, PoolStore, StoreError, Vendor};

pub const LONG_WINDOW_SECONDS: i64 = 86_400;
pub const LONG_FLOOR_PERCENT: f64 = 3.0;
pub const LONG_RESERVE_PERCENT: f64 = 10.0;
pub const RESERVE_HORIZON_SECS: i64 = 24 * 3600;
pub const SESSION_CEILING_PERCENT: f64 = 90.0;
pub const PACE_MINIMUM_SECS: i64 = 30 * 60;
pub const REFRESH_INTERVAL_SECS: i64 = 10 * 60;
pub const MAX_READING_AGE_SECS: i64 = 6 * 3600;
pub const MAX_ADMISSION_COOLDOWN: Duration = Duration::from_secs(60);
pub const REFUSAL_WINDOW_SECS: i64 = 0;
pub const MAX_ADMISSION_JITTER: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub model: Option<String>,
    pub window_secs: i64,
    pub used_percent: f64,
    pub reset_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BalanceState {
    Subscription,
    Prepaid,
    Empty,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaReading {
    pub observed_at: i64,
    pub windows: Vec<QuotaWindow>,
    pub balance: BalanceState,
}

impl QuotaReading {
    pub fn is_current(&self, now_secs: i64) -> bool {
        self.observed_at > 0
            && self.observed_at <= now_secs
            && now_secs.saturating_sub(self.observed_at) < MAX_READING_AGE_SECS
    }

    pub fn is_fresh(&self, now_secs: i64) -> bool {
        self.observed_at > 0
            && self.observed_at <= now_secs
            && now_secs.saturating_sub(self.observed_at) < REFRESH_INTERVAL_SECS
    }

    pub fn window_counts(&self, window: &QuotaWindow, now_secs: i64) -> bool {
        window.window_secs != REFUSAL_WINDOW_SECS || self.is_fresh(now_secs)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AdmissionConfig {
    pub max_cooldown: Duration,
    pub max_jitter: Duration,
}

impl Default for AdmissionConfig {
    fn default() -> Self {
        Self {
            max_cooldown: MAX_ADMISSION_COOLDOWN,
            max_jitter: MAX_ADMISSION_JITTER,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RoutingPolicy {
    pub floor: f64,
    pub reserve: f64,
    pub reserve_horizon_secs: i64,
    pub session_ceiling: f64,
    pub pace: bool,
}

impl RoutingPolicy {
    pub fn gates() -> Self {
        Self {
            floor: LONG_FLOOR_PERCENT,
            reserve: LONG_RESERVE_PERCENT,
            reserve_horizon_secs: RESERVE_HORIZON_SECS,
            session_ceiling: SESSION_CEILING_PERCENT,
            pace: true,
        }
    }

    pub fn failover() -> Self {
        Self {
            floor: 0.0,
            reserve: 0.0,
            reserve_horizon_secs: 0,
            session_ceiling: 0.0,
            pace: false,
        }
    }

    fn gates_long(&self, window: &QuotaWindow, left: f64, now_secs: i64) -> bool {
        if left <= self.floor {
            return true;
        }
        let outside_horizon = match window.reset_at {
            None => true,
            Some(reset_at) => reset_at.saturating_sub(now_secs) > self.reserve_horizon_secs,
        };
        left <= self.reserve && outside_horizon
    }

    fn gates_short(&self, window: &QuotaWindow) -> bool {
        self.session_ceiling > 0.0 && window.used_percent >= self.session_ceiling
    }

    fn paced_short(&self, window: &QuotaWindow, now_secs: i64) -> bool {
        if !self.pace || window.window_secs <= 0 {
            return false;
        }
        let Some(reset_at) = window.reset_at else {
            return false;
        };
        let elapsed = window
            .window_secs
            .saturating_sub(reset_at.saturating_sub(now_secs));
        if elapsed < PACE_MINIMUM_SECS {
            return false;
        }
        let projected = window.used_percent * (window.window_secs as f64) / (elapsed as f64);
        projected >= self.session_ceiling
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RankClass {
    Running = 0,
    Unstarted = 1,
    Unknown = 2,
    Paid = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum QuotaHealth {
    Clear = 0,
    Gated = 1,
    Spent = 2,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountRank {
    pub class: RankClass,
    pub health: QuotaHealth,
    pub paced: bool,
    pub deadline: Option<i64>,
    pub left: f64,
    pub recovers_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct RouteRequest {
    pub vendor: Vendor,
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
pub enum ContinuingAccountStatus {
    Ready(AccountRecord),
    Cooldown { retry_after: Duration },
    Unusable(QuotaError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingAccountView {
    pub account_id: String,
    pub state: String,
    pub rank: Option<usize>,
    pub deadline: Option<i64>,
    pub reason: Option<String>,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum QuotaError {
    #[error("no eligible accounts for vendor '{0:?}'")]
    NoAccounts(Vendor),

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
struct QuotaState {
    readings: HashMap<String, QuotaReading>,
    cooldowns: HashMap<(String, Option<String>), i64>,
    soft_pins: HashMap<(String, Vendor), String>,
}

pub struct QuotaRouter {
    store: Arc<PoolStore>,
    admission: AdmissionConfig,
    state: RwLock<QuotaState>,
}

impl QuotaRouter {
    pub fn new(store: Arc<PoolStore>, admission: AdmissionConfig) -> Self {
        Self {
            store,
            admission,
            state: RwLock::new(QuotaState::default()),
        }
    }

    pub fn admission_config(&self) -> AdmissionConfig {
        self.admission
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
            .filter(|reading| reading.is_current(now_secs))
            .cloned())
    }

    pub fn record_refusal(
        &self,
        account_id: &str,
        model: Option<&str>,
        reset_at: Option<i64>,
        now_secs: i64,
    ) -> Result<(), QuotaError> {
        let scope = model.map(str::to_owned);
        let reading = {
            let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
            let stored = state.readings.get(account_id);
            let current = stored.filter(|r| r.is_fresh(now_secs));
            let mut windows = current.map(|r| r.windows.clone()).unwrap_or_default();
            let kept = |window: &QuotaWindow| {
                window.window_secs != REFUSAL_WINDOW_SECS
                    || (scope.is_some() && window.model != scope)
            };
            windows.retain(kept);
            let balance = stored.map_or(BalanceState::Subscription, |r| r.balance);
            windows.push(QuotaWindow {
                model: scope,
                window_secs: REFUSAL_WINDOW_SECS,
                used_percent: 100.0,
                reset_at,
            });
            QuotaReading {
                observed_at: now_secs,
                windows,
                balance,
            }
        };
        self.publish_reading(account_id, reading).map(|_| ())
    }

    pub fn clear_readings(&self, account_id: &str) -> Result<(), QuotaError> {
        let mut state = self.state.write().map_err(|_| QuotaError::LockPoisoned)?;
        state.readings.remove(account_id);
        Ok(())
    }

    pub fn record_cooldown(
        &self,
        account_id: &str,
        model: Option<&str>,
        duration: Duration,
    ) -> Result<(), QuotaError> {
        let until_ms = now_unix_ms().saturating_add(duration_to_i64_ms(duration));
        let key = (account_id.to_owned(), model.map(canonical_model_key));
        let mut state = self.state.write().map_err(|_| QuotaError::LockPoisoned)?;
        match state.cooldowns.get(&key) {
            Some(existing) if *existing >= until_ms => {}
            _ => {
                state.cooldowns.insert(key, until_ms);
            }
        }
        Ok(())
    }

    pub fn clear_cooldowns(&self, account_id: &str) -> Result<(), QuotaError> {
        let mut state = self.state.write().map_err(|_| QuotaError::LockPoisoned)?;
        state.cooldowns.retain(|(id, _), _| id != account_id);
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
        vendor: Vendor,
        account_id: impl Into<String>,
    ) -> Result<(), QuotaError> {
        let mut state = self.state.write().map_err(|_| QuotaError::LockPoisoned)?;
        state
            .soft_pins
            .insert((session_id.into(), vendor), account_id.into());
        Ok(())
    }

    pub fn clear_soft_pin(&self, session_id: &str, vendor: Vendor) -> Result<(), QuotaError> {
        let mut state = self.state.write().map_err(|_| QuotaError::LockPoisoned)?;
        state.soft_pins.remove(&(session_id.to_owned(), vendor));
        Ok(())
    }

    pub fn get_soft_pin(
        &self,
        session_id: &str,
        vendor: Vendor,
    ) -> Result<Option<String>, QuotaError> {
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        Ok(state
            .soft_pins
            .get(&(session_id.to_owned(), vendor))
            .cloned())
    }

    pub async fn bind_session_affinity(
        &self,
        session_id: &str,
        vendor: Vendor,
        account_id: &str,
        now_secs: i64,
    ) -> Result<(), QuotaError> {
        self.store
            .set_session_affinity(session_id, vendor, account_id, now_secs)
            .await?;
        Ok(())
    }

    pub fn select_account(
        &self,
        req: &RouteRequest,
        tried: &HashSet<String>,
        now_secs: i64,
    ) -> Result<RouteSelection, QuotaError> {
        self.select_account_ms(req, tried, now_secs.saturating_mul(1000))
    }

    pub fn select_account_ms(
        &self,
        req: &RouteRequest,
        tried: &HashSet<String>,
        now_ms: i64,
    ) -> Result<RouteSelection, QuotaError> {
        let now_secs = now_ms / 1000;
        let accounts = self.store.list_accounts(Some(req.vendor))?;
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        let policy = if tried.is_empty() {
            RoutingPolicy::gates()
        } else {
            RoutingPolicy::failover()
        };
        let candidates = filter_candidates(&accounts, &state, req, tried, now_ms)?;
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
            .ok_or(QuotaError::NoAccounts(req.vendor))
    }

    pub async fn select_with_admission(
        &self,
        req: &RouteRequest,
        tried: &HashSet<String>,
    ) -> Result<RouteSelection, QuotaError> {
        let max_total = self.admission.max_cooldown + self.admission.max_jitter;
        let deadline = tokio::time::Instant::now() + max_total;
        loop {
            match self.select_account_ms(req, tried, now_unix_ms()) {
                Ok(selection) => return Ok(selection),
                Err(QuotaError::Cooldown { retry_after })
                    if !retry_after.is_zero() && retry_after <= self.admission.max_cooldown =>
                {
                    let delay =
                        retry_after + compute_jitter(retry_after, self.admission.max_jitter);
                    if tokio::time::Instant::now() + delay > deadline {
                        return Err(QuotaError::Cooldown { retry_after });
                    }
                    tokio::time::sleep(delay).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    pub fn routing_snapshot(
        &self,
        vendor: Vendor,
        model: &str,
        now_secs: i64,
    ) -> Result<Vec<RoutingAccountView>, QuotaError> {
        let now_ms = now_secs.saturating_mul(1000);
        let accounts = self.store.list_accounts(Some(vendor))?;
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        let mut views = Vec::with_capacity(accounts.len());
        let mut eligible = Vec::new();
        for acc in accounts {
            if let Some(blocked) = blocked_snapshot_view(&acc, &state, model, now_ms) {
                views.push(blocked);
            } else {
                eligible.push(acc);
            }
        }
        let ranked = rank_candidates(&eligible, &state, model, now_secs, RoutingPolicy::gates());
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
        views.sort_by(|a, b| match (a.rank, b.rank) {
            (Some(ra), Some(rb)) => ra.cmp(&rb),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => a.account_id.cmp(&b.account_id),
        });
        Ok(views)
    }

    fn pick_pinned_or_preferred(
        &self,
        req: &RouteRequest,
        state: &QuotaState,
        ranked: &[(AccountRecord, AccountRank)],
    ) -> Result<Option<RouteSelection>, QuotaError> {
        if let Some(session_id) = req.session_id.as_deref() {
            if let Some(pin_id) = state.soft_pins.get(&(session_id.to_owned(), req.vendor))
                && let Some((acc, _)) = ranked
                    .iter()
                    .find(|(a, r)| a.id == *pin_id && r.health == QuotaHealth::Clear)
            {
                return Ok(Some(RouteSelection {
                    account: acc.clone(),
                    reason: SelectionReason::SoftPin,
                }));
            }
            if let Some(aff_id) = self.store.get_session_affinity(session_id, req.vendor)?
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
        if let Some(pref_id) = self.store.get_preference(req.vendor)?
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

    pub fn continuing_account_status(
        &self,
        vendor: Vendor,
        model: &str,
        account_id: &str,
        now_ms: i64,
    ) -> Result<ContinuingAccountStatus, QuotaError> {
        let Some(acc) = self.store.get_account(account_id)? else {
            return Ok(ContinuingAccountStatus::Unusable(QuotaError::NoAccounts(
                vendor,
            )));
        };
        if acc.vendor != vendor || acc.state != AccountState::Active {
            return Ok(ContinuingAccountStatus::Unusable(QuotaError::NoAccounts(
                vendor,
            )));
        }
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        if let Some(rem_ms) = active_cooldown_remaining_ms(&state, &acc.id, model, now_ms) {
            let ms = u64::try_from(rem_ms.max(1)).unwrap_or(1);
            return Ok(ContinuingAccountStatus::Cooldown {
                retry_after: Duration::from_millis(ms),
            });
        }
        let now_secs = now_ms / 1000;
        if let Some(recovery) = freshly_spent(&state, &acc, model, now_secs) {
            return Ok(ContinuingAccountStatus::Unusable(QuotaError::AllSpent {
                retry_after: recovery_retry_after(recovery, now_secs),
            }));
        }
        let rank = compute_rank(
            reading_for_account(&state, &acc),
            model,
            now_secs,
            RoutingPolicy::failover(),
        );
        if rank.health == QuotaHealth::Spent {
            return Ok(ContinuingAccountStatus::Unusable(QuotaError::AllSpent {
                retry_after: recovery_retry_after(rank.recovers_at, now_secs),
            }));
        }
        Ok(ContinuingAccountStatus::Ready(acc))
    }

    pub async fn wait_for_continuing_account(
        &self,
        vendor: Vendor,
        model: &str,
        account_id: &str,
        deadline: tokio::time::Instant,
    ) -> Result<ContinuingAccountStatus, QuotaError> {
        loop {
            match self.continuing_account_status(vendor, model, account_id, now_unix_ms())? {
                ContinuingAccountStatus::Cooldown { retry_after }
                    if !retry_after.is_zero() && retry_after <= self.admission.max_cooldown =>
                {
                    let delay =
                        retry_after + compute_jitter(retry_after, self.admission.max_jitter);
                    if tokio::time::Instant::now() + delay > deadline {
                        return Ok(ContinuingAccountStatus::Cooldown { retry_after });
                    }
                    tokio::time::sleep(delay).await;
                }
                other => return Ok(other),
            }
        }
    }

    pub fn has_other_eligible_account(
        &self,
        vendor: Vendor,
        model: &str,
        exclude_id: &str,
        now_ms: i64,
    ) -> Result<bool, QuotaError> {
        let accounts = self.store.list_accounts(Some(vendor))?;
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        Ok(accounts.iter().any(|acc| {
            acc.id != exclude_id
                && is_eligible_candidate(&state, acc, model, now_ms, RoutingPolicy::failover())
        }))
    }

    pub fn is_soft_pin_eligible(
        &self,
        vendor: Vendor,
        model: &str,
        pin_id: &str,
        now_ms: i64,
    ) -> Result<bool, QuotaError> {
        let Some(acc) = self.store.get_account(pin_id)? else {
            return Ok(false);
        };
        if acc.vendor != vendor {
            return Ok(false);
        }
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        Ok(is_eligible_candidate(
            &state,
            &acc,
            model,
            now_ms,
            RoutingPolicy::gates(),
        ))
    }
}

fn is_eligible_candidate(
    state: &QuotaState,
    acc: &AccountRecord,
    model: &str,
    now_ms: i64,
    policy: RoutingPolicy,
) -> bool {
    if acc.state != AccountState::Active {
        return false;
    }
    if active_cooldown_remaining_ms(state, &acc.id, model, now_ms).is_some() {
        return false;
    }
    let now_secs = now_ms / 1000;
    if freshly_spent(state, acc, model, now_secs).is_some() {
        return false;
    }
    compute_rank(reading_for_account(state, acc), model, now_secs, policy).health
        == QuotaHealth::Clear
}

fn recovery_retry_after(recovery: Option<i64>, now_secs: i64) -> Option<Duration> {
    recovery.and_then(|rec| {
        u64::try_from(rec.saturating_sub(now_secs))
            .ok()
            .filter(|&s| s > 0)
            .map(Duration::from_secs)
    })
}

fn blocked_snapshot_view(
    acc: &AccountRecord,
    state: &QuotaState,
    model: &str,
    now_ms: i64,
) -> Option<RoutingAccountView> {
    if acc.state != AccountState::Active {
        return Some(RoutingAccountView {
            account_id: acc.id.clone(),
            state: acc.state.as_str().to_owned(),
            rank: None,
            deadline: None,
            reason: acc.quarantine_reason.clone(),
        });
    }
    active_cooldown_remaining_ms(state, &acc.id, model, now_ms).map(|_| RoutingAccountView {
        account_id: acc.id.clone(),
        state: "cooldown".to_owned(),
        rank: None,
        deadline: None,
        reason: None,
    })
}

fn filter_candidates(
    accounts: &[AccountRecord],
    state: &QuotaState,
    req: &RouteRequest,
    tried: &HashSet<String>,
    now_ms: i64,
) -> Result<Vec<AccountRecord>, QuotaError> {
    let now_secs = now_ms / 1000;
    let mut eligible = Vec::new();
    let mut min_cooldown_ms: Option<i64> = None;
    let mut min_spent_recovery: Option<i64> = None;
    let mut had_spent = false;
    for acc in accounts {
        if acc.state != AccountState::Active || tried.contains(&acc.id) {
            continue;
        }
        if let Some(rem) = active_cooldown_remaining_ms(state, &acc.id, &req.model, now_ms) {
            min_cooldown_ms = Some(min_cooldown_ms.map_or(rem, |m| m.min(rem)));
            continue;
        }
        if let Some(recovery) = freshly_spent(state, acc, &req.model, now_secs) {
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
    if let Some(rem_ms) = min_cooldown_ms {
        let secs = u64::try_from(rem_ms.max(1)).unwrap_or(1);
        return Err(QuotaError::Cooldown {
            retry_after: Duration::from_millis(secs),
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
    Err(QuotaError::NoAccounts(req.vendor))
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
            let reading = reading_for_account(state, acc);
            let rank = compute_rank(reading, model, now_secs, policy);
            (acc.clone(), rank)
        })
        .collect();
    ranked.sort_by(|(a, ra), (b, rb)| compare_ranks(ra, rb, &a.id, &b.id));
    ranked
}

fn reading_for_account<'a>(state: &'a QuotaState, acc: &AccountRecord) -> Option<&'a QuotaReading> {
    state.readings.get(&acc.id)
}

fn freshly_spent(
    state: &QuotaState,
    acc: &AccountRecord,
    model: &str,
    now_secs: i64,
) -> Option<Option<i64>> {
    let reading = reading_for_account(state, acc)?;
    if !reading.is_fresh(now_secs) {
        return None;
    }
    let mut spent = reading.balance == BalanceState::Empty;
    let mut undated = spent;
    let mut recovers: Option<i64> = None;
    for window in &reading.windows {
        if window.used_percent < 100.0 || !quota_window_applies(window, model) {
            continue;
        }
        if let Some(reset_at) = window.reset_at
            && reset_at <= now_secs
        {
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
    if !spent {
        return None;
    }
    Some(if undated { None } else { recovers })
}

struct WindowScan<'a> {
    running: Option<&'a QuotaWindow>,
    short: Option<&'a QuotaWindow>,
    long_state: LongWindowState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LongWindowState {
    None,
    Unstarted,
    Started,
}

pub fn compute_rank(
    reading: Option<&QuotaReading>,
    model: &str,
    now_secs: i64,
    policy: RoutingPolicy,
) -> AccountRank {
    let mut rank = default_rank();
    let Some(reading) = reading.filter(|r| r.is_current(now_secs)) else {
        return rank;
    };
    let Some(scan) = scan_windows(reading, model, now_secs, policy, &mut rank) else {
        return default_rank();
    };
    if reading.balance == BalanceState::Empty {
        rank.health = QuotaHealth::Spent;
    }
    let unstarted_long = scan.long_state == LongWindowState::Unstarted;
    finalize_rank_class(
        &mut rank,
        reading.balance,
        scan.running,
        scan.short,
        unstarted_long,
    );
    rank
}

fn default_rank() -> AccountRank {
    AccountRank {
        class: RankClass::Unknown,
        health: QuotaHealth::Clear,
        paced: false,
        deadline: None,
        left: 0.0,
        recovers_at: None,
    }
}

fn scan_windows<'a>(
    reading: &'a QuotaReading,
    model: &str,
    now_secs: i64,
    policy: RoutingPolicy,
    rank: &mut AccountRank,
) -> Option<WindowScan<'a>> {
    let mut scan = WindowScan {
        running: None,
        short: None,
        long_state: LongWindowState::None,
    };
    for window in &reading.windows {
        if !quota_window_applies(window, model) {
            continue;
        }
        if !reading.window_counts(window, now_secs) {
            continue;
        }
        let is_long = window.window_secs >= LONG_WINDOW_SECONDS;
        if window.reset_at.is_some_and(|r| r <= now_secs) {
            if is_long {
                return None;
            }
            continue;
        }
        apply_window_to_rank(window, is_long, now_secs, policy, rank);
        record_window_in_scan(&mut scan, window, is_long);
    }
    Some(scan)
}

fn record_window_in_scan<'a>(scan: &mut WindowScan<'a>, window: &'a QuotaWindow, is_long: bool) {
    if !is_long {
        if scan
            .short
            .is_none_or(|s| window.window_secs > s.window_secs)
        {
            scan.short = Some(window);
        }
        return;
    }
    if scan.long_state == LongWindowState::None {
        scan.long_state = LongWindowState::Unstarted;
    }
    if window.reset_at.is_some() {
        if should_replace_running(scan.running, window) {
            scan.running = Some(window);
        }
    } else if window.used_percent > 0.0 {
        scan.long_state = LongWindowState::Started;
    }
}

fn apply_window_to_rank(
    window: &QuotaWindow,
    is_long: bool,
    now_secs: i64,
    policy: RoutingPolicy,
    rank: &mut AccountRank,
) {
    let left = 100.0 - window.used_percent.round();
    if left <= 0.0 {
        rank.health = QuotaHealth::Spent;
        if let Some(reset_at) = window.reset_at {
            rank.recovers_at = Some(rank.recovers_at.map_or(reset_at, |r| r.max(reset_at)));
        }
    }
    if is_long {
        if policy.gates_long(window, left, now_secs) && rank.health == QuotaHealth::Clear {
            rank.health = QuotaHealth::Gated;
        }
    } else {
        if policy.gates_short(window) && rank.health == QuotaHealth::Clear {
            rank.health = QuotaHealth::Gated;
        }
        rank.paced = rank.paced || policy.paced_short(window, now_secs);
    }
}

fn should_replace_running(current: Option<&QuotaWindow>, next: &QuotaWindow) -> bool {
    let Some(curr) = current else {
        return true;
    };
    if next.used_percent > curr.used_percent {
        return true;
    }
    next.used_percent == curr.used_percent && next.reset_at < curr.reset_at
}

fn finalize_rank_class(
    rank: &mut AccountRank,
    balance: BalanceState,
    running: Option<&QuotaWindow>,
    short: Option<&QuotaWindow>,
    unstarted_long: bool,
) {
    if let Some(win) = running {
        rank.class = RankClass::Running;
        rank.deadline = win.reset_at;
        rank.left = 100.0 - win.used_percent;
    } else if unstarted_long {
        rank.class = RankClass::Unstarted;
        rank.left = 100.0;
    } else if let Some(win) = short.filter(|w| w.reset_at.is_some()) {
        rank.class = RankClass::Running;
        rank.deadline = win.reset_at;
        rank.left = 100.0 - win.used_percent;
    } else if balance == BalanceState::Prepaid {
        rank.class = RankClass::Paid;
    }
}

pub fn compare_ranks(a: &AccountRank, b: &AccountRank, a_id: &str, b_id: &str) -> Ordering {
    let a_spent = a.health == QuotaHealth::Spent;
    let b_spent = b.health == QuotaHealth::Spent;
    if a_spent != b_spent {
        return a_spent.cmp(&b_spent);
    }
    if a_spent {
        return compare_optional_asc(a.recovers_at, b.recovers_at).then_with(|| a_id.cmp(b_id));
    }
    a.health
        .cmp(&b.health)
        .then_with(|| a.class.cmp(&b.class))
        .then_with(|| {
            if a.class >= RankClass::Unknown {
                a_id.cmp(b_id)
            } else {
                a.paced
                    .cmp(&b.paced)
                    .then_with(|| compare_optional_asc(a.deadline, b.deadline))
                    .then_with(|| b.left.total_cmp(&a.left))
                    .then_with(|| a_id.cmp(b_id))
            }
        })
}

fn compare_optional_asc(a: Option<i64>, b: Option<i64>) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn active_cooldown_remaining_ms(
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

fn quota_window_applies(window: &QuotaWindow, model: &str) -> bool {
    let Some(scope_raw) = window.model.as_deref() else {
        return true;
    };
    let scope = canonical_model_key(scope_raw);
    !scope.is_empty() && canonical_model_key(model).contains(&scope)
}

pub fn canonical_model_key(raw: &str) -> String {
    raw.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn compute_jitter(retry_after: Duration, max_jitter: Duration) -> Duration {
    if max_jitter.is_zero() {
        return Duration::ZERO;
    }
    let tenth = retry_after / 10;
    let bound = tenth.max(Duration::from_millis(1)).min(max_jitter);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    let bound_nanos = u64::try_from(bound.as_nanos()).unwrap_or(u64::MAX).max(1);
    Duration::from_nanos(nanos % bound_nanos)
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
