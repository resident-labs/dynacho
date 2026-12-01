use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;

pub const HOST_RATE_BYTES_PER_SEC: f64 = (64 * 1024 * 1024) as f64;
pub const BUSY_WINDOW: Duration = Duration::from_secs(1);
pub const BURST: Duration = Duration::from_millis(50);

struct JobRateState {
    moved_s: Option<f64>,
    turn_s: f64,
}

struct PacerState {
    origin: Instant,
    jobs: Vec<JobRateState>,
}

pub(crate) struct HostPacer {
    rate: f64,
    state: Mutex<PacerState>,
}

impl HostPacer {
    pub(crate) fn new(job_count: usize, rate: f64) -> Arc<Self> {
        let jobs = (0..job_count)
            .map(|_| JobRateState {
                moved_s: None,
                turn_s: 0.0,
            })
            .collect();
        Arc::new(Self {
            rate: rate.max(1.0),
            state: Mutex::new(PacerState {
                origin: Instant::now(),
                jobs,
            }),
        })
    }

    pub(crate) fn reserve_wait(&self, index: usize, bytes: usize) -> Duration {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        let now_s = Instant::now().duration_since(state.origin).as_secs_f64();
        if let Some(job) = state.jobs.get_mut(index) {
            job.moved_s = Some(now_s);
        }
        let window_s = BUSY_WINDOW.as_secs_f64();
        let busy = state
            .jobs
            .iter()
            .filter(|j| j.moved_s.is_some_and(|m| now_s - m < window_s))
            .count()
            .max(1);
        let earliest = now_s - BURST.as_secs_f64();
        let Some(job) = state.jobs.get_mut(index) else {
            return Duration::ZERO;
        };
        if job.turn_s < earliest {
            job.turn_s = earliest;
        }
        let wait_s = (job.turn_s - now_s).max(0.0);
        job.turn_s += (bytes as f64) * (busy as f64) / self.rate;
        Duration::from_secs_f64(wait_s)
    }
}

#[derive(Clone)]
pub(crate) struct JobSlot {
    index: usize,
    host: Arc<HostPacer>,
    tunnels: Arc<Semaphore>,
}

impl JobSlot {
    pub(crate) fn new(index: usize, host: Arc<HostPacer>, max_tunnels: usize) -> Self {
        Self {
            index,
            host,
            tunnels: Arc::new(Semaphore::new(max_tunnels)),
        }
    }

    pub(crate) fn try_acquire(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.tunnels.clone().try_acquire_owned().ok()
    }

    pub(crate) async fn pace(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let wait = self.host.reserve_wait(self.index, bytes);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}
