use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{Notify, watch};

use crate::pool::Pool;
use crate::traits::{
    BoxFuture, CiError, CiStore, Clock, GitHubApi, HostDriver, HostProvider, HostTelemetry,
    LayerProvider, ScaleCallback, ScalesetClient,
};
use crate::types::{
    BoxSizeName, CiRepo, EgressState, GIB, HostHealth, HostInfo, HostState, LifecycleBox, PoolNode,
    Registration, Runner, RunnerLayer, RunnerSpec, ScaleSetKey, ServiceRecord,
};

pub(crate) const REPO: &str = "owner/repo";

pub(crate) struct FakeClock(pub AtomicI64);

impl FakeClock {
    pub(crate) fn new(secs: i64) -> Self {
        Self(AtomicI64::new(secs))
    }

    pub(crate) fn advance(&self, delta_secs: i64) {
        self.0.fetch_add(delta_secs, Ordering::SeqCst);
    }

    pub(crate) fn now(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

impl Clock for FakeClock {
    fn now_secs(&self) -> i64 {
        self.now()
    }
}

#[derive(Default)]
pub(crate) struct StoreData {
    pub repos: Vec<CiRepo>,
    pub hosts: Vec<HostInfo>,
    pub boxes: Vec<LifecycleBox>,
    pub pools: Vec<PoolNode>,
    pub services: Vec<ServiceRecord>,
}

#[derive(Default)]
pub(crate) struct FakeStore {
    admission: Arc<tokio::sync::Mutex<()>>,
    pub data: Mutex<StoreData>,
}

impl CiStore for FakeStore {
    fn lock_admission<'a>(&'a self) -> BoxFuture<'a, Box<dyn Send + 'a>> {
        let mu = Arc::clone(&self.admission);
        Box::pin(async move {
            let guard = mu.lock_owned().await;
            Box::new(guard) as Box<dyn Send>
        })
    }

    fn ci_repos<'a>(&'a self) -> BoxFuture<'a, Result<Vec<CiRepo>, CiError>> {
        Box::pin(async move { Ok(self.data.lock().unwrap().repos.clone()) })
    }

    fn hosts<'a>(&'a self) -> BoxFuture<'a, Result<Vec<HostInfo>, CiError>> {
        Box::pin(async move { Ok(self.data.lock().unwrap().hosts.clone()) })
    }

    fn lifecycle_boxes<'a>(&'a self) -> BoxFuture<'a, Result<Vec<LifecycleBox>, CiError>> {
        Box::pin(async move { Ok(self.data.lock().unwrap().boxes.clone()) })
    }

    fn pools<'a>(&'a self) -> BoxFuture<'a, Result<Vec<PoolNode>, CiError>> {
        Box::pin(async move { Ok(self.data.lock().unwrap().pools.clone()) })
    }

    fn services<'a>(&'a self, _room: &'a str) -> BoxFuture<'a, Result<Vec<ServiceRecord>, CiError>> {
        Box::pin(async move { Ok(self.data.lock().unwrap().services.clone()) })
    }
}

#[derive(Default)]
pub(crate) struct DriverState {
    pub runners: Vec<Runner>,
    pub egress: EgressState,
    pub egress_ensured: usize,
    pub egress_removed: usize,
    pub builds: usize,
    pub specs: Vec<RunnerSpec>,
    pub removed: Vec<String>,
    pub start_err: Option<CiError>,
    pub list_err: Option<CiError>,
    pub list_calls: usize,
    pub hang_list: bool,
    pub reclaim_calls: usize,
    pub layer_builds: Vec<String>,
    pub fail_layer: Option<CiError>,
    pub hang_layer: bool,
    pub fail_shared: Option<CiError>,
    pub pruned: Vec<Vec<String>>,
}

#[derive(Default)]
pub(crate) struct FakeDriver {
    pub state: Mutex<DriverState>,
    pub gate: Mutex<Option<Arc<Notify>>>,
    pub on_egress: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    pub on_list: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl HostDriver for FakeDriver {
    fn build_runner_image<'a>(
        &'a self,
        layer: Option<&'a RunnerLayer>,
    ) -> BoxFuture<'a, Result<String, CiError>> {
        Box::pin(async move {
            let gate = self.gate.lock().unwrap().clone();
            if let Some(notify) = gate {
                notify.notified().await;
            }
            let hang = {
                let mut st = self.state.lock().unwrap();
                st.builds += 1;
                if layer.is_none()
                    && let Some(err) = st.fail_shared.clone()
                {
                    return Err(err);
                }
                if let Some(l) = layer {
                    st.layer_builds.push(l.id.clone());
                    if st.hang_layer {
                        true
                    } else if let Some(err) = st.fail_layer.clone() {
                        return Err(err);
                    } else {
                        return Ok(format!("layer-{}", l.id));
                    }
                } else {
                    return Ok("image".to_owned());
                }
            };
            if hang {
                std::future::pending::<()>().await;
            }
            Ok("image".to_owned())
        })
    }

    fn prune_runner_layers<'a>(
        &'a self,
        keep_rooms: Vec<String>,
    ) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            self.state.lock().unwrap().pruned.push(keep_rooms);
            Ok(())
        })
    }

    fn ensure_egress<'a>(&'a self, _image: &'a str) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            let cb = self.on_egress.lock().unwrap().clone();
            if let Some(f) = cb {
                f();
            }
            let mut st = self.state.lock().unwrap();
            st.egress_ensured += 1;
            st.egress = EgressState::Current;
            Ok(())
        })
    }

    fn remove_egress<'a>(&'a self) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.egress_removed += 1;
            st.egress = EgressState::Absent;
            Ok(())
        })
    }

    fn start_runner<'a>(&'a self, spec: RunnerSpec) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.specs.push(spec.clone());
            if let Some(err) = st.start_err.clone() {
                return Err(err);
            }
            st.runners.push(Runner {
                name: spec.name,
                repo: spec.repo,
                id: spec.id,
                slot: spec.slot,
                size: spec.size,
                running: true,
            });
            Ok(())
        })
    }

    fn list_runners<'a>(
        &'a self,
        reclaim: bool,
        _repos: Vec<String>,
    ) -> BoxFuture<'a, Result<(Vec<Runner>, EgressState), CiError>> {
        Box::pin(async move {
            let (hang, cb) = {
                let mut st = self.state.lock().unwrap();
                if reclaim {
                    st.reclaim_calls += 1;
                }
                st.list_calls += 1;
                (st.hang_list, self.on_list.lock().unwrap().clone())
            };
            if let Some(f) = cb {
                f();
            }
            if hang {
                std::future::pending::<()>().await;
            }
            let st = self.state.lock().unwrap();
            if let Some(err) = st.list_err.clone() {
                return Err(err);
            }
            Ok((st.runners.clone(), st.egress))
        })
    }

    fn remove_runner<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.removed.push(name.to_owned());
            st.runners.retain(|r| r.name != name);
            Ok(())
        })
    }
}

#[derive(Default)]
pub(crate) struct FakeHosts {
    pub drivers: Mutex<BTreeMap<String, Arc<FakeDriver>>>,
}

impl HostProvider for FakeHosts {
    fn driver<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Arc<dyn HostDriver>, CiError>> {
        Box::pin(async move {
            let d = self
                .drivers
                .lock()
                .unwrap()
                .get(host)
                .cloned()
                .ok_or_else(|| CiError::Other(format!("unknown host {host}")))?;
            Ok(d as Arc<dyn HostDriver>)
        })
    }
}

#[derive(Default)]
pub(crate) struct ApiData {
    pub deleted: Vec<i64>,
    pub listed: usize,
    pub leases: Vec<i64>,
    pub list: Vec<Registration>,
}

#[derive(Default)]
pub(crate) struct FakeApi {
    pub data: Mutex<ApiData>,
}

impl GitHubApi for FakeApi {
    fn delete_runner<'a>(&'a self, _repo: &'a str, id: i64) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            self.data.lock().unwrap().deleted.push(id);
            Ok(())
        })
    }

    fn list_runners<'a>(
        &'a self,
        _repo: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Registration>, CiError>> {
        Box::pin(async move {
            let mut data = self.data.lock().unwrap();
            data.listed += 1;
            Ok(data.list.clone())
        })
    }

    fn renew_lease<'a>(
        &'a self,
        _repo: &'a str,
        until_secs: i64,
    ) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            self.data.lock().unwrap().leases.push(until_secs);
            Ok(())
        })
    }
}

#[derive(Default)]
pub(crate) struct SetsData {
    pub next: i64,
    pub names: Vec<String>,
    pub sets: Vec<String>,
    pub jit_err: Option<CiError>,
    pub listening: BTreeMap<String, usize>,
    pub listen_err: Option<CiError>,
    pub deleted: Vec<String>,
}

#[derive(Default)]
pub(crate) struct FakeSets {
    pub data: Mutex<SetsData>,
}

impl ScalesetClient for FakeSets {
    fn listen<'a>(
        &'a self,
        repo: &'a str,
        set: &'a str,
        mut cancel: watch::Receiver<bool>,
        _scale: ScaleCallback,
    ) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            let err = {
                let mut d = self.data.lock().unwrap();
                *d.listening.entry(format!("{repo} {set}")).or_insert(0) += 1;
                d.listen_err.clone()
            };
            if let Some(e) = err {
                return Err(e);
            }
            while !*cancel.borrow() {
                if cancel.changed().await.is_err() {
                    break;
                }
            }
            Ok(())
        })
    }

    fn jit<'a>(
        &'a self,
        _repo: &'a str,
        set: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<(i64, String), CiError>> {
        Box::pin(async move {
            let mut d = self.data.lock().unwrap();
            if let Some(err) = d.jit_err.clone() {
                return Err(err);
            }
            d.next += 1;
            let id = d.next;
            d.names.push(name.to_owned());
            d.sets.push(set.to_owned());
            Ok((id, "jit-secret".to_owned()))
        })
    }

    fn delete<'a>(&'a self, repo: &'a str, set: &'a str) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            self.data
                .lock()
                .unwrap()
                .deleted
                .push(format!("{repo} {set}"));
            Ok(())
        })
    }
}

#[derive(Default)]
pub(crate) struct FakeTelemetry {
    pub memory: Mutex<BTreeMap<String, i64>>,
    pub cpu: Mutex<BTreeMap<String, f64>>,
    pub health: Mutex<BTreeMap<String, HostHealth>>,
    pub kicks: AtomicUsize,
}

impl HostTelemetry for FakeTelemetry {
    fn memory_used(&self, host: &str) -> Option<i64> {
        self.memory.lock().unwrap().get(host).copied()
    }

    fn cpu_used(&self, host: &str) -> Option<f64> {
        self.cpu.lock().unwrap().get(host).copied()
    }

    fn health(&self, host: &str) -> Option<HostHealth> {
        self.health.lock().unwrap().get(host).copied()
    }

    fn kick(&self) {
        self.kicks.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
pub(crate) struct FakeLayers {
    pub id: Mutex<String>,
    pub others: Mutex<BTreeMap<String, String>>,
    pub broken: Mutex<BTreeMap<String, String>>,
}

impl LayerProvider for FakeLayers {
    fn layer_id(&self, room: &str) -> Result<String, CiError> {
        if let Some(err) = self.broken.lock().unwrap().get(room).cloned() {
            return Err(CiError::Other(err));
        }
        if room == "room" {
            return Ok(self.id.lock().unwrap().clone());
        }
        Ok(self
            .others
            .lock()
            .unwrap()
            .get(room)
            .cloned()
            .unwrap_or_default())
    }

    fn layer(&self, room: &str) -> Result<Option<RunnerLayer>, CiError> {
        let id = self.layer_id(room)?;
        if id.is_empty() {
            return Ok(None);
        }
        Ok(Some(RunnerLayer {
            room: room.to_owned(),
            id,
            context: b"tar".to_vec(),
        }))
    }
}

pub(crate) fn ready_host(name: &str, mem_bytes: i64) -> HostInfo {
    HostInfo {
        name: name.to_owned(),
        state: HostState::Ready,
        health: HostHealth::Healthy,
        ci: true,
        no_agents: false,
        ci_scale: 1,
        cpus: 64,
        mem_bytes,
        mem_used: 0,
        cpu_used: None,
        disk_bytes: 100 * GIB,
        disk_floor: 20 * GIB,
        checked_at_secs: 1,
        rooms: Vec::new(),
        pool: String::new(),
        assigned_box: String::new(),
        problem: String::new(),
        services: Vec::new(),
    }
}

pub(crate) struct Fixture {
    pub pool: Arc<Pool>,
    pub store: Arc<FakeStore>,
    pub hosts: Arc<FakeHosts>,
    pub api: Arc<FakeApi>,
    pub sets: Arc<FakeSets>,
    pub clock: Arc<FakeClock>,
    pub telemetry: Arc<FakeTelemetry>,
}

impl Fixture {
    pub(crate) fn new(max: usize) -> Self {
        let store = Arc::new(FakeStore::default());
        {
            let mut d = store.data.lock().unwrap();
            d.repos.push(CiRepo {
                repo: REPO.to_owned(),
                room: "room".to_owned(),
                max,
                only: Vec::new(),
            });
            d.hosts.push(ready_host("pve", 64 * GIB));
        }
        let hosts = Arc::new(FakeHosts::default());
        hosts
            .drivers
            .lock()
            .unwrap()
            .insert("pve".to_owned(), Arc::new(FakeDriver::default()));
        let api = Arc::new(FakeApi::default());
        let sets = Arc::new(FakeSets::default());
        let clock = Arc::new(FakeClock::new(1_000_000));
        let telemetry = Arc::new(FakeTelemetry::default());
        let pool = Arc::new(
            Pool::new(
                Arc::clone(&store) as Arc<dyn CiStore>,
                Arc::clone(&hosts) as Arc<dyn HostProvider>,
                Arc::clone(&api) as Arc<dyn GitHubApi>,
                Arc::clone(&sets) as Arc<dyn ScalesetClient>,
                Arc::clone(&clock) as Arc<dyn Clock>,
            )
            .with_telemetry(Arc::clone(&telemetry) as Arc<dyn HostTelemetry>),
        );
        Self {
            pool,
            store,
            hosts,
            api,
            sets,
            clock,
            telemetry,
        }
    }

    pub(crate) fn with_layers(mut self, layers: Arc<FakeLayers>) -> Self {
        let pool = Arc::new(
            Pool::new(
                Arc::clone(&self.store) as Arc<dyn CiStore>,
                Arc::clone(&self.hosts) as Arc<dyn HostProvider>,
                Arc::clone(&self.api) as Arc<dyn GitHubApi>,
                Arc::clone(&self.sets) as Arc<dyn ScalesetClient>,
                Arc::clone(&self.clock) as Arc<dyn Clock>,
            )
            .with_telemetry(Arc::clone(&self.telemetry) as Arc<dyn HostTelemetry>)
            .with_layers(layers as Arc<dyn LayerProvider>),
        );
        self.pool = pool;
        self
    }

    pub(crate) fn driver(&self, name: &str) -> Arc<FakeDriver> {
        self.hosts.drivers.lock().unwrap().get(name).cloned().unwrap()
    }

    pub(crate) fn add_host(&self, host: HostInfo) -> Arc<FakeDriver> {
        let driver = Arc::new(FakeDriver::default());
        self.hosts
            .drivers
            .lock()
            .unwrap()
            .insert(host.name.clone(), Arc::clone(&driver));
        self.store.data.lock().unwrap().hosts.push(host);
        driver
    }

    pub(crate) async fn scale_size(&self, size: BoxSizeName, assigned: usize) -> usize {
        self.pool
            .scale(
                ScaleSetKey {
                    repo: REPO.to_owned(),
                    size,
                },
                assigned,
            )
            .await
    }

    pub(crate) async fn scale(&self, assigned: usize) -> usize {
        self.scale_size(BoxSizeName::Large, assigned).await
    }

    pub(crate) async fn tick(&self) {
        self.pool.tick().await.unwrap();
        self.pool.wait_builds().await;
    }

    pub(crate) async fn stop(&self) {
        self.pool.shutdown().await;
    }
}
