use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

use dyna_ci_core::{
    BoxSizeName, EgressState, HostDriver, HttpRequest, HttpTransport, RunnerSpec, box_size,
};
use nacho_contracts::accounts::AccountCredentialRes;
use dyna_compute_hosts_contracts::{
    ComputeHost, HostExecReq, HostExecRes, ListComputeHostsRes, ReleaseHostReq, ReserveHostReq,
};
use nacho_contracts::http::{HttpRequest as NachoHttpRequest, HttpResponse as NachoHttpResponse};
use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes};
use serde_json::{Value, json};

use crate::api::{self, CallMeta, CiPluginConfig, CiState};
use crate::github_http::NachoGitHubTransport;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{SERVICE, SERVICE_DYNA_IMAGES};
use crate::podman::PodmanHostDriver;

#[derive(Default)]
struct MockState {
    kv: BTreeMap<(String, String), (Value, u64)>,
    hosts: Vec<ComputeHost>,
    exec_calls: Vec<HostExecReq>,
    reservations: Vec<String>,
    releases: Vec<String>,
    github_token: String,
    http_error: Option<String>,
    http_responses: Vec<NachoHttpResponse>,
    http_auths: Vec<String>,
    ps_stdout: String,
    built_image_ref: String,
}

struct MockHost {
    state: Mutex<MockState>,
}

impl MockHost {
    fn new() -> Arc<Self> {
        let st = MockState {
            github_token: "tok-v1".to_owned(),
            built_image_ref: "dyna-img-ci-runner:abc".to_owned(),
            hosts: vec![ComputeHost {
                id: "pve".to_owned(),
                plugin_id: "test".to_owned(),
                service: "service.test".to_owned(),
                label: "pve".to_owned(),
                cpu_milli_total: 8000,
                cpu_milli_free: 8000,
                memory_mb_total: 16384,
                memory_mb_free: 16384,
                agents_enabled: true,
                reachable: true,
            }],
            ..MockState::default()
        };
        Arc::new(Self {
            state: Mutex::new(st),
        })
    }

    fn handle_storage(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let mut st = self.state.lock().unwrap();
        match method {
            "kv_get" => {
                let req: KvGetReq = serde_json::from_value(input).unwrap();
                let res = match st.kv.get(&(req.namespace, req.key)) {
                    Some((v, ver)) => KvGetRes {
                        value: Some(v.clone()),
                        version: *ver,
                    },
                    None => KvGetRes {
                        value: None,
                        version: 0,
                    },
                };
                Ok(serde_json::to_value(res).unwrap())
            }
            "kv_batch" => {
                let req: KvBatchReq = serde_json::from_value(input).unwrap();
                let mut versions = Vec::new();
                for op in req.ops {
                    if let KvBatchOp::Put {
                        namespace,
                        key,
                        value,
                        expected_version,
                    } = op
                    {
                        let actual = st.kv.get(&(namespace.clone(), key.clone())).map_or(0, |(_, v)| *v);
                        if expected_version.is_some_and(|exp| exp != actual) {
                            return Ok(serde_json::to_value(KvBatchRes {
                                applied: false,
                                versions: Vec::new(),
                                conflicts: Vec::new(),
                            })
                            .unwrap());
                        }
                        let next = actual + 1;
                        st.kv.insert((namespace, key), (value, next));
                        versions.push(next);
                    }
                }
                Ok(serde_json::to_value(KvBatchRes {
                    applied: true,
                    versions,
                    conflicts: Vec::new(),
                })
                .unwrap())
            }
            _ => Err(HostError::new("unknown_method", method)),
        }
    }

    fn handle_compute(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let mut st = self.state.lock().unwrap();
        match method {
            "list" => Ok(serde_json::to_value(ListComputeHostsRes {
                hosts: st.hosts.clone(),
            })
            .unwrap()),
            "reserve" => {
                let workload_json = input.get("workload").and_then(Value::as_str).unwrap_or("");
                assert_eq!(workload_json, "any");
                let req: ReserveHostReq = serde_json::from_value(input).unwrap();
                assert_eq!(req.workload, dyna_compute_hosts_contracts::ReserveWorkload::Any);
                st.reservations.push(req.reservation_id);
                Ok(Value::Null)
            }
            "renew" => Ok(Value::Null),
            "release" => {
                let req: ReleaseHostReq = serde_json::from_value(input).unwrap();
                st.releases.push(req.reservation_id);
                Ok(Value::Null)
            }
            "exec" => {
                let req: HostExecReq = serde_json::from_value(input).unwrap();
                let is_ps = req.argv.get(1).map(String::as_str) == Some("ps");
                st.exec_calls.push(req);
                let stdout = if is_ps {
                    st.ps_stdout.clone()
                } else {
                    String::new()
                };
                Ok(serde_json::to_value(HostExecRes {
                    stdout,
                    stderr: String::new(),
                    exit_code: 0,
                })
                .unwrap())
            }
            _ => Err(HostError::new("unknown_method", method)),
        }
    }
}

impl Host for MockHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            match service {
                services::STORAGE => self.handle_storage(method, input),
                dyna_compute_hosts_contracts::COMPUTE_HOSTS => self.handle_compute(method, input),
                services::GITHUB => {
                    let tok = self.state.lock().unwrap().github_token.clone();
                    let res = AccountCredentialRes {
                        scheme: "Bearer".to_owned(),
                        token: tok,
                        allowed_hosts: vec!["api.github.com".to_owned()],
                        identity: Some("bot".to_owned()),
                    };
                    Ok(serde_json::to_value(res).unwrap())
                }
                services::HTTP => {
                    let req: NachoHttpRequest = serde_json::from_value(input).unwrap();
                    let mut st = self.state.lock().unwrap();
                    if let Some(auth) = req.headers.get("Authorization") {
                        st.http_auths.push(auth.clone());
                    }
                    if let Some(err) = st.http_error.take() {
                        return Err(HostError::new("http_failed", err));
                    }
                    let resp = if st.http_responses.is_empty() {
                        NachoHttpResponse {
                            status: 200,
                            headers: BTreeMap::new(),
                            body: "{}".to_owned(),
                        }
                    } else {
                        st.http_responses.remove(0)
                    };
                    Ok(serde_json::to_value(resp).unwrap())
                }
                SERVICE_DYNA_IMAGES => {
                    let tag = self.state.lock().unwrap().built_image_ref.clone();
                    Ok(json!({ "image_ref": tag, "built": false }))
                }
                services::TIMER => Ok(Value::Null),
                _ => Err(HostError::new("unknown_service", service)),
            }
        })
    }
}

fn owner_meta(method: &str) -> CallMeta<'_> {
    CallMeta {
        caller: Some("dyna.owner"),
        service: SERVICE,
        method,
    }
}

#[tokio::test]
async fn rpc_repo_crud_works() {
    let host = MockHost::new();
    let state = CiState::new(Arc::clone(&host) as Arc<dyn Host>, &CiPluginConfig::default());

    let enabled = api::dispatch(
        &state,
        host.as_ref(),
        owner_meta("enable_repo"),
        json!({ "repo": "resident-labs/dyna", "room": "dyna", "max_runners": 4 }),
    )
    .await
    .unwrap();
    assert_eq!(enabled["repo"], "resident-labs/dyna");
    assert_eq!(enabled["max_runners"], 4);

    let listed = api::dispatch(&state, host.as_ref(), owner_meta("list_repos"), Value::Null)
        .await
        .unwrap();
    assert_eq!(listed["repos"].as_array().unwrap().len(), 1);

    let disabled = api::dispatch(
        &state,
        host.as_ref(),
        owner_meta("disable_repo"),
        json!({ "repo": "resident-labs/dyna" }),
    )
    .await
    .unwrap();
    assert_eq!(disabled["removed"], true);
}

#[tokio::test]
async fn rpc_host_ci_config_and_hold_host() {
    let host = MockHost::new();
    let state = CiState::new(Arc::clone(&host) as Arc<dyn Host>, &CiPluginConfig::default());

    let bad_scale = api::dispatch(
        &state,
        host.as_ref(),
        owner_meta("set_host_ci"),
        json!({ "host_id": "pve", "ci_enabled": true, "ci_scale": 5 }),
    )
    .await
    .unwrap_err();
    assert_eq!(bad_scale.code, "invalid_request");

    let host_cfg = api::dispatch(
        &state,
        host.as_ref(),
        owner_meta("set_host_ci"),
        json!({ "host_id": "pve", "ci_enabled": true, "ci_scale": 2 }),
    )
    .await
    .unwrap();
    assert_eq!(host_cfg["ci_enabled"], true);
    assert_eq!(host_cfg["ci_scale"], 2);

    let hold = api::dispatch(
        &state,
        host.as_ref(),
        owner_meta("hold_host"),
        json!({ "host_id": "pve" }),
    )
    .await
    .unwrap();
    assert_eq!(hold["can_drain"], true);
}

#[tokio::test]
async fn privileged_methods_fail_closed_on_none_and_untrusted_callers() {
    let host = MockHost::new();
    let state = CiState::new(Arc::clone(&host) as Arc<dyn Host>, &CiPluginConfig::default());
    let cases = [
        ("enable_repo", json!({ "repo": "o/r", "room": "r" })),
        ("disable_repo", json!({ "repo": "o/r" })),
        ("set_host_ci", json!({ "host_id": "pve", "ci_enabled": true })),
        ("hold_host", json!({ "host_id": "pve" })),
        ("tick", Value::Null),
    ];
    for (method, body) in cases {
        for caller in [None, Some("untrusted.plugin")] {
            let err = api::dispatch(
                &state,
                host.as_ref(),
                CallMeta {
                    caller,
                    service: SERVICE,
                    method,
                },
                body.clone(),
            )
            .await
            .unwrap_err();
            assert_eq!(err.code, "forbidden", "{method} caller={caller:?}");
        }
    }
    let allowed = api::dispatch(
        &state,
        host.as_ref(),
        CallMeta {
            caller: Some("dyna.rooms"),
            service: SERVICE,
            method: "hold_host",
        },
        json!({ "host_id": "pve" }),
    )
    .await
    .unwrap();
    assert_eq!(allowed["can_drain"], true);
}

#[tokio::test]
async fn podman_driver_hardens_runner_reserves_and_parses_egress() {
    let host = MockHost::new();
    let driver = PodmanHostDriver {
        host: Arc::clone(&host) as Arc<dyn Host>,
        host_id: "pve".to_owned(),
        expected_image: Arc::new(RwLock::new("dyna-img-ci-runner:abc".to_owned())),
    };

    let spec = RunnerSpec {
        name: "dyna-ci-pve-0001".to_owned(),
        image: "dyna-img-ci-runner:abc".to_owned(),
        config: "secret-jit-config".to_owned(),
        repo: "resident-labs/dyna".to_owned(),
        id: 7,
        slot: 2,
        size: box_size(BoxSizeName::Medium),
    };
    driver.start_runner(spec).await.unwrap();
    {
        let st = host.state.lock().unwrap();
        assert_eq!(st.reservations, vec!["ci-dyna-ci-pve-0001"]);
        let exec = &st.exec_calls[0];
        assert_eq!(exec.stdin.as_deref(), Some("secret-jit-config\n"));
        assert!(exec.argv.contains(&"--network=none".to_owned()));
        assert!(exec.argv.contains(&"--read-only".to_owned()));
        assert!(exec.argv.contains(&"--cap-drop=all".to_owned()));
        assert!(exec.argv.contains(&"--timeout=22200".to_owned()));
        assert!(!exec.argv.iter().any(|a| a.contains("secret-jit-config")));
    }

    host.state.lock().unwrap().ps_stdout = json!([
        {
            "Names": ["dyna-ci-egress"],
            "Labels": { "dyna.ci": "egress", "dyna.ci.image": "dyna-img-ci-runner:abc" },
            "State": "running"
        },
        {
            "Names": ["dyna-ci-pve-0001"],
            "Labels": {
                "dyna.ci": "runner",
                "dyna.ci.repo": "resident-labs/dyna",
                "dyna.ci.id": "7",
                "dyna.ci.slot": "2",
                "dyna.ci.size": "medium"
            },
            "State": "running"
        }
    ])
    .to_string();
    let (runners, egress) = driver.list_runners(false, Vec::new()).await.unwrap();
    assert_eq!(egress, EgressState::Current);
    assert_eq!(runners.len(), 1);
    assert_eq!(runners[0].slot, 2);

    driver.remove_runner("dyna-ci-pve-0001").await.unwrap();
    assert_eq!(
        host.state.lock().unwrap().releases,
        vec!["ci-dyna-ci-pve-0001"]
    );
}

#[tokio::test]
async fn github_transport_refreshes_token_on_401() {
    let host = MockHost::new();
    {
        let mut st = host.state.lock().unwrap();
        st.http_responses = vec![
            NachoHttpResponse {
                status: 401,
                headers: BTreeMap::new(),
                body: r#"{"message":"bad credentials"}"#.to_owned(),
            },
            NachoHttpResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: r#"{"ok":true}"#.to_owned(),
            },
        ];
    }
    let transport = NachoGitHubTransport::new(Arc::clone(&host) as Arc<dyn Host>, None);
    transport.refresh_token().await.unwrap();
    host.state.lock().unwrap().github_token = "tok-v2".to_owned();
    let req = HttpRequest {
        method: "GET".to_owned(),
        path: "/user".to_owned(),
        query: String::new(),
        headers: BTreeMap::new(),
        body: None,
    };
    let res = transport.send(req).await.unwrap();
    assert_eq!(res.status, 200);
    assert_eq!(
        host.state.lock().unwrap().http_auths,
        vec!["Bearer tok-v1", "Bearer tok-v2"]
    );
}

#[tokio::test]
async fn github_transport_redacts_token_in_errors_and_4xx_bodies() {
    let host = MockHost::new();
    host.state.lock().unwrap().github_token = "ghp_supersecret".to_owned();
    let transport = NachoGitHubTransport::new(Arc::clone(&host) as Arc<dyn Host>, None);
    transport.refresh_token().await.unwrap();

    host.state.lock().unwrap().http_error = Some("failed with ghp_supersecret".to_owned());
    let req = HttpRequest {
        method: "GET".to_owned(),
        path: "/user".to_owned(),
        query: String::new(),
        headers: BTreeMap::new(),
        body: None,
    };
    let err = transport.send(req.clone()).await.unwrap_err();
    assert!(!err.contains("ghp_supersecret"));
    assert!(err.contains("***"));

    host.state.lock().unwrap().http_responses = vec![NachoHttpResponse {
        status: 403,
        headers: BTreeMap::new(),
        body: r#"{"message":"bad ghp_supersecret"}"#.to_owned(),
    }];
    let res = transport.send(req).await.unwrap();
    let body = String::from_utf8(res.body).unwrap();
    assert!(!body.contains("ghp_supersecret"));
    assert!(body.contains("***"));
}
