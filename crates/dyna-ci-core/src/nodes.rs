use crate::admission::{admit, runner_hosts};
use crate::pool::Pool;
use crate::traits::CiError;
use crate::types::{BoxRecord, HostHeldError, LifecycleBox, ScaleSetKey};

impl Pool {
    pub fn runners(&self) -> (Vec<BoxRecord>, Vec<LifecycleBox>) {
        let shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        let mut waiting = Vec::new();
        for rows in shown.waiting.values() {
            waiting.extend(rows.iter().cloned());
        }
        (shown.placed.clone(), waiting)
    }

    pub async fn hold<F>(&self, host: &str, drain: F) -> Result<(), CiError>
    where
        F: FnOnce() -> Result<(), CiError>,
    {
        let _guard = self.store.lock_admission().await;
        let shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        let held: Vec<String> = shown
            .placed
            .iter()
            .filter(|b| b.host == host)
            .map(|b| format!("CI runner {}", b.id))
            .collect();
        if !held.is_empty() {
            return Err(CiError::HostHeld(HostHeldError {
                host: host.to_owned(),
                held,
            }));
        }
        drain()
    }

    pub async fn claim(
        &self,
        runner: BoxRecord,
        assigned: Option<&str>,
    ) -> Result<(), CiError> {
        let _guard = self.store.lock_admission().await;
        let mut hosts = self.store.hosts().await?;
        if !runner_hosts(&hosts).iter().any(|h| h.name == runner.host) {
            return Err(CiError::Other(format!(
                "host {} no longer takes runners",
                runner.host
            )));
        }
        let rows = self.store.lifecycle_boxes().await?;
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        let mut boxes = shown.placed.clone();
        for row in rows {
            boxes.push(row.record);
        }
        if let Some(tel) = self.telemetry.as_deref() {
            for h in &mut hosts {
                if let Some(mem) = tel.memory_used(&h.name) {
                    h.mem_used = mem;
                }
            }
        }
        let target_hosts: Vec<_> = runner_hosts(&hosts)
            .into_iter()
            .filter(|h| h.name == runner.host)
            .collect();
        let mut request = runner.clone();
        if let Some(box_id) = assigned
            && !box_id.is_empty()
        {
            request.id = box_id.to_owned();
        }
        let placement = admit(&target_hosts, &boxes, &request, &[]);
        if placement.host.is_empty() {
            return Err(CiError::Other(format!(
                "host {} no longer fits the runner ({:?})",
                runner.host, placement.reason
            )));
        }
        shown.placed.push(runner);
        Ok(())
    }

    pub(crate) fn record_waiting(&self, key: ScaleSetKey, rows: Vec<LifecycleBox>) {
        let changed = {
            let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
            let prev = shown.waiting.get(&key);
            let same = match prev {
                Some(old) => {
                    old.len() == rows.len()
                        && old
                            .iter()
                            .zip(rows.iter())
                            .all(|(a, b)| a.record.id == b.record.id)
                }
                None => rows.is_empty(),
            };
            if rows.is_empty() {
                shown.waiting.remove(&key);
            } else {
                shown.waiting.insert(key, rows);
            }
            !same
        };
        if changed && let Some(tel) = self.telemetry.as_deref() {
            tel.kick();
        }
    }
}
