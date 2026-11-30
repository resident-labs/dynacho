use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use tokio::time::timeout;

use crate::admission::{admit, admit_service};
use crate::pool::{Pool, PoolState, Survey, SurveyedHost};
use crate::traits::{CiError, HostDriver};
use crate::types::{
    BoxRecord, BoxSize, BoxState, EgressState, HostHealth, HostInfo, NAME_PREFIX, PendingReason,
    RUNNER_IMAGE, RUNNER_SLOTS, Runner, RunnerImageProblem, RunnerLayer, ScaleSetKey,
    ServicePendingReason, ServiceState,
};

pub(crate) const RETRY_AFTER_SECS: i64 = 5 * 60;
pub(crate) const DEFAULT_LAYER_LIMIT: Duration = Duration::from_secs(600);
pub(crate) const SCALE_LIMIT: Duration = Duration::from_secs(1_200);
const MAX_REASON: usize = 400;

pub(crate) struct BuiltImage {
    pub image: String,
    pub reason: String,
}

pub(crate) fn layer_id(layer: Option<&RunnerLayer>) -> String {
    layer.map_or_else(String::new, |l| l.id.clone())
}

pub(crate) fn runner_box(name: &str, host: &str, size: BoxSize) -> BoxRecord {
    BoxRecord {
        id: name.to_owned(),
        room: String::new(),
        host: host.to_owned(),
        image: RUNNER_IMAGE.to_owned(),
        slice: String::new(),
        size,
        state: BoxState::Ready,
        reason: PendingReason::None,
        placed_at_secs: 0,
    }
}

pub(crate) fn runner_request(id: String, room: &str, size: BoxSize) -> BoxRecord {
    BoxRecord {
        id,
        room: room.to_owned(),
        host: String::new(),
        image: RUNNER_IMAGE.to_owned(),
        slice: String::new(),
        size,
        state: BoxState::Pending,
        reason: PendingReason::PoolNode,
        placed_at_secs: 0,
    }
}

pub(crate) fn wait_id(key: &ScaleSetKey, job: usize) -> String {
    format!(
        "{NAME_PREFIX}wait-{}-{}-{job}",
        key.repo.replace('/', "-"),
        key.size.as_str()
    )
}

pub(crate) fn free_slot(runners: &[Runner]) -> Result<usize, CiError> {
    let mut used = [false; RUNNER_SLOTS];
    for r in runners {
        if r.running && r.slot < RUNNER_SLOTS {
            used[r.slot] = true;
        }
    }
    used.iter()
        .position(|&busy| !busy)
        .ok_or_else(|| CiError::Other("every slot on this host is in use".to_owned()))
}

pub(crate) fn waits_for_room(h: &HostInfo, view: &Survey) -> bool {
    for svc in &view.services {
        let waiting_compute = svc.state == ServiceState::Pending
            && matches!(
                svc.reason,
                ServicePendingReason::NoCpu | ServicePendingReason::NoMemory
            );
        if !waiting_compute || (!svc.host.is_empty() && svc.host != h.name) {
            continue;
        }
        if admit_service(std::slice::from_ref(h), &view.boxes, svc).host == h.name {
            return true;
        }
    }
    for row in &view.rows {
        let waiting_compute = row.record.state == BoxState::Pending
            && row.record.image != RUNNER_IMAGE
            && matches!(row.record.reason, PendingReason::Cpu | PendingReason::Memory);
        if !waiting_compute || (!row.record.host.is_empty() && row.record.host != h.name) {
            continue;
        }
        if admit(std::slice::from_ref(h), &view.boxes, &row.record, &row.only).host == h.name {
            return true;
        }
    }
    false
}

impl PoolState {
    pub(crate) fn image_for(&self, host: &str, layer: Option<&RunnerLayer>) -> String {
        let lid = layer_id(layer);
        if let Some(img) = self.images.get(&(host.to_owned(), lid.clone()))
            && !img.is_empty()
        {
            return img.clone();
        }
        if self.fell_back.contains_key(&(host.to_owned(), lid)) {
            return self
                .images
                .get(&(host.to_owned(), String::new()))
                .cloned()
                .unwrap_or_default();
        }
        String::new()
    }

    pub(crate) fn waiting_retry(&self, host: &str, lid: &str, now: i64) -> bool {
        let key = (host.to_owned(), lid.to_owned());
        let failed_at = self.failed.get(&key).or_else(|| self.fell_back.get(&key));
        failed_at.is_some_and(|&at| now < at + RETRY_AFTER_SECS)
    }
}

impl Pool {
    pub(crate) async fn build_images(
        &self,
        driver: &dyn HostDriver,
        layer_ref: Option<&RunnerLayer>,
    ) -> Result<BuiltImage, CiError> {
        let shared = driver.build_runner_image(None).await?;
        let Some(ref_layer) = layer_ref else {
            return Ok(BuiltImage {
                image: shared,
                reason: String::new(),
            });
        };
        let limit = self.layer_limit.unwrap_or(DEFAULT_LAYER_LIMIT);
        let loaded = match self.layers.as_deref() {
            Some(provider) => provider.layer(&ref_layer.room),
            None => Ok(None),
        };
        let layer = match loaded {
            Ok(Some(l)) if l.id == ref_layer.id => l,
            Ok(_) => {
                return Ok(BuiltImage {
                    image: shared,
                    reason: "the room saved another image meanwhile; the next pass builds it"
                        .to_owned(),
                });
            }
            Err(err) => {
                return Ok(BuiltImage {
                    image: shared,
                    reason: err.to_string(),
                });
            }
        };
        match timeout(limit, driver.build_runner_image(Some(&layer))).await {
            Ok(Ok(image)) => Ok(BuiltImage {
                image,
                reason: String::new(),
            }),
            Ok(Err(CiError::Cancelled)) => Err(CiError::Cancelled),
            Ok(Err(err)) => Ok(BuiltImage {
                image: shared,
                reason: format_build_error(&err),
            }),
            Err(_) => Ok(BuiltImage {
                image: shared,
                reason: format!("the build took longer than {limit:?}"),
            }),
        }
    }

    pub(crate) fn remember(
        &self,
        state: &mut PoolState,
        host: &str,
        layer: Option<&RunnerLayer>,
        result: BuiltImage,
    ) {
        let key = (host.to_owned(), layer_id(layer));
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(l) = layer
            && !result.reason.is_empty()
        {
            let reason = truncate_reason(&result.reason);
            state
                .images
                .insert((host.to_owned(), String::new()), result.image);
            state.fell_back.insert(key, self.clock.now_secs());
            shown
                .problems
                .entry(host.to_owned())
                .or_default()
                .insert(
                    l.room.clone(),
                    RunnerImageProblem {
                        room: l.room.clone(),
                        image: l.id.clone(),
                        reason,
                    },
                );
            return;
        }
        state.images.insert(key.clone(), result.image);
        state.fell_back.remove(&key);
        state.failed.remove(&key);
        if let Some(l) = layer
            && let Some(rooms) = shown.problems.get_mut(host)
        {
            rooms.remove(&l.room);
        }
    }

    pub(crate) async fn prepare(
        &self,
        state: &mut PoolState,
        host: &mut SurveyedHost,
        layer: Option<&RunnerLayer>,
    ) -> Result<String, CiError> {
        let mut image = state.image_for(&host.host.name, layer);
        if image.is_empty() {
            let result = self.build_images(host.driver.as_ref(), layer).await?;
            image = result.image.clone();
            self.remember(state, &host.host.name, layer, result);
        }
        let serving = host.runners.iter().any(|r| r.running);
        let needs_egress = host.egress != EgressState::Current
            && !(host.egress == EgressState::Stale && serving);
        if needs_egress {
            host.driver.ensure_egress(&image).await?;
            host.egress = EgressState::Current;
        }
        Ok(image)
    }

    pub(crate) fn spawn_build_ahead(
        self: &Arc<Self>,
        state: &mut PoolState,
        host: &SurveyedHost,
        layers: &BTreeMap<String, RunnerLayer>,
    ) {
        let name = host.host.name.clone();
        if !host.host.ci
            || host.host.health == HostHealth::Degraded
            || state.building.contains(&name)
        {
            return;
        }
        let now = self.clock.now_secs();
        let (want, rooms) = collect_build_targets(state, &name, layers, now);
        let prune_key = rooms.join(",");
        let prune = state.pruned.get(&name).is_none_or(|p| p != &prune_key);
        if want.is_empty() && !prune {
            return;
        }
        state.building.insert(name.clone());
        let pool = Arc::clone(self);
        let driver = Arc::clone(&host.driver);
        let handle = tokio::spawn(async move {
            let mut outcomes = Vec::with_capacity(want.len());
            for layer in &want {
                let res = timeout(
                    SCALE_LIMIT,
                    pool.build_images(driver.as_ref(), layer.as_ref()),
                )
                .await
                .unwrap_or(Err(CiError::Timeout));
                outcomes.push(res);
            }
            let prune_ok = if prune {
                timeout(SCALE_LIMIT, driver.prune_runner_layers(rooms))
                    .await
                    .is_ok_and(|r| r.is_ok())
            } else {
                false
            };
            let mut st = pool.mu.lock().await;
            st.building.remove(&name);
            if prune && prune_ok {
                st.pruned.insert(name.clone(), prune_key);
            }
            let now = pool.clock.now_secs();
            for (layer, outcome) in want.into_iter().zip(outcomes) {
                match outcome {
                    Ok(built) => pool.remember(&mut st, &name, layer.as_ref(), built),
                    Err(_) => {
                        st.failed.insert((name.clone(), layer_id(layer.as_ref())), now);
                    }
                }
            }
        });
        state.build_tasks.retain(|h| !h.is_finished());
        state.build_tasks.push(handle);
    }
}

fn collect_build_targets(
    state: &PoolState,
    host: &str,
    layers: &BTreeMap<String, RunnerLayer>,
    now: i64,
) -> (Vec<Option<RunnerLayer>>, Vec<String>) {
    let mut want = Vec::new();
    let shared_key = (host.to_owned(), String::new());
    if !state.images.contains_key(&shared_key) && !state.waiting_retry(host, "", now) {
        want.push(None);
    }
    let mut seen_ids = BTreeSet::new();
    let mut rooms = BTreeSet::new();
    for layer in layers.values() {
        rooms.insert(layer.room.clone());
        let key = (host.to_owned(), layer.id.clone());
        if seen_ids.contains(&layer.id)
            || state.images.contains_key(&key)
            || state.waiting_retry(host, &layer.id, now)
        {
            continue;
        }
        seen_ids.insert(layer.id.clone());
        want.push(Some(layer.clone()));
    }
    (want, rooms.into_iter().collect())
}

fn format_build_error(err: &CiError) -> String {
    match err {
        CiError::Build { message, log_tail } if !log_tail.is_empty() => {
            format!("{message}: {log_tail}")
        }
        other => other.to_string(),
    }
}

fn truncate_reason(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = collapsed.chars().collect();
    if chars.len() <= MAX_REASON {
        return collapsed;
    }
    let tail: String = chars[chars.len() - MAX_REASON..].iter().collect();
    format!("…{tail}")
}
