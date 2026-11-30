use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use dyna_ci_core::{
    BoxFuture, BoxSizeName, CiError, EgressState, HostDriver, HostProvider, RUNNER_SLOTS, Runner,
    RunnerLayer, RunnerSpec, box_size,
};
use dyna_compute_hosts_contracts::{
    HostExecReq, HostExecRes, ReleaseHostReq, RenewHostReq, ReserveHostReq, ReserveWorkload,
};
use serde::Deserialize;
use serde_json::json;

use crate::host::{Host, call_json, call_void};
use crate::manifest::SERVICE_DYNA_IMAGES;

const CI_LABEL: &str = "dyna.ci";
const EGRESS_IMAGE_LABEL: &str = "dyna.ci.image";
const RUNNER_REPO_LABEL: &str = "dyna.ci.repo";
const RUNNER_ID_LABEL: &str = "dyna.ci.id";
const RUNNER_SLOT_LABEL: &str = "dyna.ci.slot";
const RUNNER_SIZE_LABEL: &str = "dyna.ci.size";
const EGRESS_NAME: &str = "dyna-ci-egress";
const EGRESS_MOUNT: &str = "/run/dyna-egress";
const RUNNER_ENTRYPOINT: &str = r#"["/usr/bin/tini","--","/opt/dyna-ci/entrypoint.sh"]"#;
const RESERVATION_TTL_SECS: u64 = 600;

pub(crate) struct PodmanHostProvider {
    host: Arc<dyn Host>,
    expected_image: Arc<RwLock<String>>,
}

impl PodmanHostProvider {
    pub(crate) fn new(host: Arc<dyn Host>) -> Self {
        Self {
            host,
            expected_image: Arc::new(RwLock::new(String::new())),
        }
    }
}

impl HostProvider for PodmanHostProvider {
    fn driver<'a>(&'a self, host_id: &'a str) -> BoxFuture<'a, Result<Arc<dyn HostDriver>, CiError>> {
        let driver = PodmanHostDriver {
            host: Arc::clone(&self.host),
            host_id: host_id.to_owned(),
            expected_image: Arc::clone(&self.expected_image),
        };
        Box::pin(async move { Ok(Arc::new(driver) as Arc<dyn HostDriver>) })
    }
}

pub(crate) struct PodmanHostDriver {
    pub host: Arc<dyn Host>,
    pub host_id: String,
    pub expected_image: Arc<RwLock<String>>,
}

impl PodmanHostDriver {
    async fn exec(
        &self,
        argv: Vec<String>,
        stdin: Option<String>,
        timeout_ms: Option<u64>,
    ) -> Result<HostExecRes, CiError> {
        let req = HostExecReq {
            host_id: self.host_id.clone(),
            argv,
            stdin,
            timeout_ms,
            stream_session_id: None,
        };
        call_json(self.host.as_ref(), dyna_compute_hosts_contracts::COMPUTE_HOSTS, "exec", &req)
            .await
            .map_err(|e| CiError::Other(e.message))
    }

    async fn reserve_for(&self, spec: &RunnerSpec) -> Result<(), CiError> {
        let req = ReserveHostReq {
            reservation_id: format!("ci-{}", spec.name),
            host_id: Some(self.host_id.clone()),
            cpu_milli: (spec.size.cpus as u32) * 1000,
            memory_mb: (spec.size.mem_bytes / (1024 * 1024)) as u64,
            ttl_secs: Some(RESERVATION_TTL_SECS),
            workload: ReserveWorkload::Any,
        };
        call_void(self.host.as_ref(), dyna_compute_hosts_contracts::COMPUTE_HOSTS, "reserve", &req)
            .await
            .map_err(|e| CiError::Other(e.message))
    }

    async fn release_for(&self, name: &str) {
        let req = ReleaseHostReq {
            reservation_id: format!("ci-{name}"),
        };
        let _ = call_void(self.host.as_ref(), dyna_compute_hosts_contracts::COMPUTE_HOSTS, "release", &req).await;
    }

    async fn renew_for(&self, name: &str) {
        let req = RenewHostReq {
            reservation_id: format!("ci-{name}"),
            ttl_secs: Some(RESERVATION_TTL_SECS),
        };
        let _ = call_void(self.host.as_ref(), dyna_compute_hosts_contracts::COMPUTE_HOSTS, "renew", &req).await;
    }
}

impl HostDriver for PodmanHostDriver {
    fn build_runner_image<'a>(
        &'a self,
        layer: Option<&'a RunnerLayer>,
    ) -> BoxFuture<'a, Result<String, CiError>> {
        Box::pin(async move {
            let scope = layer.map_or("global", |l| l.room.as_str());
            let req = json!({
                "name": "ci-runner",
                "scope": scope,
                "host_id": self.host_id,
            });
            #[derive(Deserialize)]
            struct BuildRes {
                image_ref: String,
            }
            let res: BuildRes =
                call_json(self.host.as_ref(), SERVICE_DYNA_IMAGES, "build", &req)
                    .await
                    .map_err(|e| CiError::Other(e.message))?;
            if layer.is_none() {
                *self.expected_image.write().unwrap_or_else(|e| e.into_inner()) =
                    res.image_ref.clone();
            }
            Ok(res.image_ref)
        })
    }

    fn prune_runner_layers<'a>(
        &'a self,
        keep_rooms: Vec<String>,
    ) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            let mut keep_tags = Vec::new();
            let shared = self
                .expected_image
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if !shared.is_empty() {
                keep_tags.push(shared);
            }
            for room in keep_rooms {
                let req = json!({ "name": "ci-runner", "scope": room });
                if let Ok(val) =
                    call_json::<_, _, serde_json::Value>(self.host.as_ref(), SERVICE_DYNA_IMAGES, "get", &req).await
                    && let Some(tag) = val.pointer("/definition/tag").and_then(serde_json::Value::as_str)
                {
                    keep_tags.push(tag.to_owned());
                }
            }
            let prune_req = json!({
                "host_id": self.host_id,
                "name_prefix": "ci-runner:",
                "keep_tags": keep_tags,
            });
            call_void(self.host.as_ref(), SERVICE_DYNA_IMAGES, "prune_host", &prune_req)
                .await
                .map_err(|e| CiError::Other(e.message))
        })
    }

    fn ensure_egress<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            let args = vec![
                "podman".to_owned(),
                "run".to_owned(),
                "--detach".to_owned(),
                "--replace".to_owned(),
                "--restart=always".to_owned(),
                "--name".to_owned(),
                EGRESS_NAME.to_owned(),
                "--label".to_owned(),
                format!("{CI_LABEL}=egress"),
                "--label".to_owned(),
                format!("{EGRESS_IMAGE_LABEL}={image}"),
                "--network=host".to_owned(),
                "--read-only".to_owned(),
                "--cap-drop=all".to_owned(),
                "--security-opt=no-new-privileges".to_owned(),
                "--user".to_owned(),
                "1001:1001".to_owned(),
                "--cpus=4".to_owned(),
                "--memory=1g".to_owned(),
                "--memory-swap=1g".to_owned(),
                "--pids-limit=512".to_owned(),
                "--volume".to_owned(),
                format!("{EGRESS_NAME}:{EGRESS_MOUNT}"),
                "--entrypoint".to_owned(),
                "/usr/local/bin/dyna-ci-egress".to_owned(),
                image.to_owned(),
                "--dir".to_owned(),
                EGRESS_MOUNT.to_owned(),
                "--slots".to_owned(),
                RUNNER_SLOTS.to_string(),
            ];
            let res = self.exec(args, None, Some(30_000)).await?;
            if res.exit_code != 0 {
                return Err(CiError::Other(format!("ensure egress failed: {}", res.stderr)));
            }
            Ok(())
        })
    }

    fn remove_egress<'a>(&'a self) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            let rm_args = vec![
                "podman".to_owned(),
                "rm".to_owned(),
                "--force".to_owned(),
                "--ignore".to_owned(),
                "--time".to_owned(),
                "0".to_owned(),
                EGRESS_NAME.to_owned(),
            ];
            let res = self.exec(rm_args, None, Some(30_000)).await?;
            if res.exit_code != 0 {
                return Err(CiError::Other(format!("remove egress failed: {}", res.stderr)));
            }
            let vol_args = vec![
                "podman".to_owned(),
                "volume".to_owned(),
                "rm".to_owned(),
                "--force".to_owned(),
                EGRESS_NAME.to_owned(),
            ];
            let _ = self.exec(vol_args, None, Some(30_000)).await;
            Ok(())
        })
    }

    fn start_runner<'a>(&'a self, spec: RunnerSpec) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            if spec.name.is_empty()
                || spec.name.starts_with('-')
                || spec.image.is_empty()
                || spec.config.is_empty()
                || spec.config.contains(['\n', '\0'])
                || spec.slot >= RUNNER_SLOTS
            {
                return Err(CiError::Other("invalid runner spec".to_owned()));
            }
            self.reserve_for(&spec).await?;
            let mut argv = vec![
                "bash".to_owned(),
                "-c".to_owned(),
                "IFS= read -r ACTIONS_RUNNER_INPUT_JITCONFIG && export ACTIONS_RUNNER_INPUT_JITCONFIG && exec \"$@\"".to_owned(),
                "dyna-runner".to_owned(),
            ];
            argv.extend(runner_podman_args(&spec));
            let res = self
                .exec(argv, Some(format!("{}\n", spec.config)), Some(60_000))
                .await;
            match res {
                Ok(out) if out.exit_code == 0 => Ok(()),
                Ok(out) => {
                    self.release_for(&spec.name).await;
                    let redacted = out.stderr.replace(&spec.config, "***");
                    Err(CiError::Other(format!("start runner failed: {redacted}")))
                }
                Err(err) => {
                    self.release_for(&spec.name).await;
                    Err(err)
                }
            }
        })
    }

    fn list_runners<'a>(
        &'a self,
        _reclaim: bool,
        _repos: Vec<String>,
    ) -> BoxFuture<'a, Result<(Vec<Runner>, EgressState), CiError>> {
        Box::pin(async move {
            let argv = vec![
                "podman".to_owned(),
                "ps".to_owned(),
                "--all".to_owned(),
                "--filter".to_owned(),
                format!("label={CI_LABEL}"),
                "--format".to_owned(),
                "json".to_owned(),
            ];
            let res = self.exec(argv, None, Some(30_000)).await?;
            if res.exit_code != 0 {
                return Err(CiError::Other(format!("podman ps failed: {}", res.stderr)));
            }
            let expected = self
                .expected_image
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let (runners, egress) = parse_podman_ps(&res.stdout, &expected)?;
            for r in &runners {
                if r.running {
                    self.renew_for(&r.name).await;
                }
            }
            Ok((runners, egress))
        })
    }

    fn remove_runner<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            if name.is_empty() || name.starts_with('-') {
                return Err(CiError::Other("invalid runner name".to_owned()));
            }
            let argv = vec![
                "podman".to_owned(),
                "rm".to_owned(),
                "--force".to_owned(),
                "--ignore".to_owned(),
                "--time".to_owned(),
                "0".to_owned(),
                name.to_owned(),
            ];
            let res = self.exec(argv, None, Some(30_000)).await?;
            self.release_for(name).await;
            if res.exit_code != 0 {
                return Err(CiError::Other(format!("remove runner failed: {}", res.stderr)));
            }
            Ok(())
        })
    }
}

pub(crate) fn runner_podman_args(s: &RunnerSpec) -> Vec<String> {
    let memory = s.size.mem_bytes.to_string();
    let disk = format!("size={}", (s.size.mem_bytes / 4) * 3);
    vec![
        "podman".to_owned(),
        "run".to_owned(),
        "--detach".to_owned(),
        "--rm".to_owned(),
        "--timeout=22200".to_owned(),
        "--name".to_owned(),
        s.name.clone(),
        "--label".to_owned(),
        format!("{CI_LABEL}=runner"),
        "--label".to_owned(),
        format!("{RUNNER_REPO_LABEL}={}", s.repo),
        "--label".to_owned(),
        format!("{RUNNER_ID_LABEL}={}", s.id),
        "--label".to_owned(),
        format!("{RUNNER_SLOT_LABEL}={}", s.slot),
        "--label".to_owned(),
        format!("{RUNNER_SIZE_LABEL}={}", s.size.name.as_str()),
        "--network=none".to_owned(),
        "--read-only".to_owned(),
        "--cap-drop=all".to_owned(),
        "--security-opt=no-new-privileges".to_owned(),
        "--user".to_owned(),
        "1001:1001".to_owned(),
        format!("--cpus={}", s.size.cpus),
        format!("--memory={memory}"),
        format!("--memory-swap={memory}"),
        format!("--pids-limit={}", s.size.pids),
        "--tmpfs".to_owned(),
        format!("/home/runner:rw,exec,U,mode=0755,{disk}"),
        "--tmpfs".to_owned(),
        format!("/tmp:rw,exec,mode=1777,{disk}"),
        "--mount".to_owned(),
        format!(
            "type=volume,source={EGRESS_NAME},destination={EGRESS_MOUNT},subpath={},ro",
            s.slot
        ),
        "--log-driver=k8s-file".to_owned(),
        "--log-opt=max-size=1m".to_owned(),
        "--env".to_owned(),
        "ACTIONS_RUNNER_INPUT_JITCONFIG".to_owned(),
        "--env".to_owned(),
        format!("DYNA_CI_REPO={}", s.repo),
        "--entrypoint".to_owned(),
        RUNNER_ENTRYPOINT.to_owned(),
        s.image.clone(),
    ]
}

#[derive(Deserialize)]
struct PsRecord {
    #[serde(rename = "Names", default)]
    names: Vec<String>,
    #[serde(rename = "Labels", default)]
    labels: BTreeMap<String, String>,
    #[serde(rename = "State", default)]
    state: String,
}

fn parse_podman_ps(stdout: &str, expected_image: &str) -> Result<(Vec<Runner>, EgressState), CiError> {
    if stdout.trim().is_empty() {
        return Ok((Vec::new(), EgressState::Absent));
    }
    let records: Vec<PsRecord> =
        serde_json::from_str(stdout).map_err(|e| CiError::Other(e.to_string()))?;
    let mut runners = Vec::new();
    let mut egress = EgressState::Absent;
    for rec in records {
        if rec.labels.get(CI_LABEL).map(String::as_str) == Some("egress") {
            let running = rec.state == "running";
            let img = rec
                .labels
                .get(EGRESS_IMAGE_LABEL)
                .map(String::as_str)
                .unwrap_or("");
            egress = if !running {
                EgressState::Stopped
            } else if !expected_image.is_empty() && img == expected_image {
                EgressState::Current
            } else {
                EgressState::Stale
            };
            continue;
        }
        let Some(name) = rec.names.first().cloned() else {
            return Err(CiError::Other("runner container has no name".to_owned()));
        };
        let id = rec
            .labels
            .get(RUNNER_ID_LABEL)
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let slot = rec
            .labels
            .get(RUNNER_SLOT_LABEL)
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        let size_name = match rec.labels.get(RUNNER_SIZE_LABEL).map(String::as_str) {
            Some("small") => BoxSizeName::Small,
            Some("medium") => BoxSizeName::Medium,
            Some("xlarge") => BoxSizeName::XLarge,
            _ => BoxSizeName::Large,
        };
        runners.push(Runner {
            name,
            repo: rec
                .labels
                .get(RUNNER_REPO_LABEL)
                .cloned()
                .unwrap_or_default(),
            id,
            slot,
            size: box_size(size_name),
            running: rec.state == "running",
        });
    }
    Ok((runners, egress))
}
