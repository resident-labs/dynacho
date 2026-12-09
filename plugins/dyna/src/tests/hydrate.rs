use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use dyna_session_contracts::ComputeReady;
use nacho_contracts::accounts::AccountCredentialRes;
use nacho_contracts::github::{GithubAuthMode, GithubStatusRes};
use nacho_contracts::services;
use serde_json::{Value, json};

use super::*;
use crate::hydrate::{
    CheckoutBinding, CheckoutBindingState, ComputeCheckoutProbeState, ComputeHydrateError,
    ComputeHydrateStatus, ComputeHydrateTransfer, RemoveComputeRepoReq, RemoveFuture, HydrateComputeRepoReq, HydrateComputeRepoRes,
    HydrateFuture, NS_PUSH_BINDING, NS_PUSH_INFLIGHT, ProbeComputeRepoReq, ProbeComputeRepoRes,
    ProbeFuture, derive_target_branch, on_compute_ready, on_sessions_closed, push_binding_key,
};
use crate::room_settings::{RegisterRepoReq, register_repo};

const COMMIT_A: &str = "1111111111111111111111111111111111111111";
const TREE_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEAD_A: &str = "2222222222222222222222222222222222222222";
const COMMIT_B: &str = "3333333333333333333333333333333333333333";
const TREE_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HEAD_B: &str = "4444444444444444444444444444444444444444";

#[derive(Clone)]
struct BranchTip {
    commit_sha: String,
    tree_sha: String,
}

type HydrateHook = Box<dyn Fn(&HydrateComputeRepoReq) + Send + Sync>;
type ProbeHook = Box<dyn Fn(&ProbeComputeRepoReq) + Send + Sync>;

#[derive(Default)]
struct FakeHydrateTransfer {
    probe_calls: Mutex<Vec<ProbeComputeRepoReq>>,
    probe_replies: Mutex<VecDeque<Result<ProbeComputeRepoRes, ComputeHydrateError>>>,
    hydrate_calls: Mutex<Vec<HydrateComputeRepoReq>>,
    hydrate_replies: Mutex<VecDeque<Result<HydrateComputeRepoRes, ComputeHydrateError>>>,
    on_hydrate: Mutex<Option<HydrateHook>>,
    on_probe: Mutex<Option<ProbeHook>>,
}

impl FakeHydrateTransfer {
    fn queue_probe(&self, res: ProbeComputeRepoRes) {
        self.probe_replies.lock().unwrap().push_back(Ok(res));
    }

    fn queue_hydrate(&self, res: HydrateComputeRepoRes) {
        self.hydrate_replies.lock().unwrap().push_back(Ok(res));
    }
}

impl ComputeHydrateTransfer for FakeHydrateTransfer {
    fn remove_repo<'a>(&'a self, _req: RemoveComputeRepoReq) -> RemoveFuture<'a> {
        Box::pin(async move { Ok(()) })
    }

    fn hydrate_repo<'a>(&'a self, req: HydrateComputeRepoReq) -> HydrateFuture<'a> {
        Box::pin(async move {
            if let Some(hook) = self.on_hydrate.lock().unwrap().as_ref() {
                hook(&req);
            }
            self.hydrate_calls.lock().unwrap().push(req);
            self.hydrate_replies
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| ComputeHydrateError::new("no_reply", "no queued hydrate reply"))?
        })
    }

    fn probe_repo<'a>(&'a self, req: ProbeComputeRepoReq) -> ProbeFuture<'a> {
        Box::pin(async move {
            if let Some(hook) = self.on_probe.lock().unwrap().as_ref() {
                hook(&req);
            }
            self.probe_calls.lock().unwrap().push(req);
            self.probe_replies
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| ComputeHydrateError::new("no_reply", "no queued probe reply"))?
        })
    }
}

struct HydrateHost {
    inner: FakeHost,
    default_branches: Mutex<BTreeMap<String, String>>,
    branches: Mutex<BTreeMap<(String, String), BranchTip>>,
    read_branch_calls: Mutex<Vec<(String, Option<String>)>>,
    fail_next_ready_put: Mutex<bool>,
}

impl Default for HydrateHost {
    fn default() -> Self {
        Self {
            inner: FakeHost::default(),
            default_branches: Mutex::new(BTreeMap::new()),
            branches: Mutex::new(BTreeMap::new()),
            read_branch_calls: Mutex::new(Vec::new()),
            fail_next_ready_put: Mutex::new(false),
        }
    }
}

impl HydrateHost {
    fn set_default_branch(&self, repo: &str, branch: &str, commit: &str, tree: &str) {
        self.default_branches
            .lock()
            .unwrap()
            .insert(repo.to_ascii_lowercase(), branch.to_owned());
        self.set_branch(repo, branch, commit, tree);
    }

    fn set_branch(&self, repo: &str, branch: &str, commit: &str, tree: &str) {
        self.branches.lock().unwrap().insert(
            (repo.to_ascii_lowercase(), branch.to_owned()),
            BranchTip {
                commit_sha: commit.to_owned(),
                tree_sha: tree.to_owned(),
            },
        );
    }

    fn binding(&self, session_id: &str, repo: &str) -> Option<CheckoutBinding> {
        let key = push_binding_key(session_id, repo);
        let value = self
            .inner
            .kv
            .lock()
            .unwrap()
            .get(&(NS_PUSH_BINDING.to_owned(), key))
            .cloned()?;
        serde_json::from_value(value).ok()
    }

    fn handle_github(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "status" => encode(&GithubStatusRes {
                connected: true,
                account: Some("aria".to_owned()),
                auth_mode: Some(GithubAuthMode::Token),
                app_id: None,
                installation_id: None,
                api_base: "https://api.github.com".to_owned(),
            }),
            "get_credential" => encode(&AccountCredentialRes {
                scheme: "Bearer".to_owned(),
                token: "ghp_test_token".to_owned(),
                allowed_hosts: vec!["api.github.com".to_owned()],
                identity: Some("aria".to_owned()),
            }),
            "read_branch" => self.handle_read_branch(input),
            other => Err(HostError::new(
                "unknown_method",
                format!("unexpected github method {other}"),
            )),
        }
    }

    fn handle_read_branch(&self, input: Value) -> Result<Value, HostError> {
        let owner = input["owner"].as_str().unwrap_or_default();
        let name = input["repo"].as_str().unwrap_or_default();
        let repo = format!("{owner}/{name}").to_ascii_lowercase();
        let requested = input["branch"].as_str().map(str::to_owned);
        self.read_branch_calls
            .lock()
            .unwrap()
            .push((repo.clone(), requested.clone()));
        let branch = match requested {
            Some(b) => b,
            None => self
                .default_branches
                .lock()
                .unwrap()
                .get(&repo)
                .cloned()
                .unwrap_or_else(|| "main".to_owned()),
        };
        if let Some(tip) = self
            .branches
            .lock()
            .unwrap()
            .get(&(repo, branch.clone()))
            .cloned()
        {
            Ok(json!({
                "exists": true,
                "branch": branch,
                "commit_sha": tip.commit_sha,
                "tree_sha": tip.tree_sha,
                "parents": [],
            }))
        } else {
            Ok(json!({
                "exists": false,
                "branch": branch,
                "commit_sha": Value::Null,
                "tree_sha": Value::Null,
                "parents": [],
            }))
        }
    }
}

impl Host for HydrateHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        if service == services::GITHUB {
            let out = self.handle_github(method, input);
            return Box::pin(async move { out });
        }
        if service == services::STORAGE && method == "kv_put" {
            let ns = input["namespace"].as_str().unwrap_or_default();
            let state = input["value"]["state"].as_str().unwrap_or_default();
            if ns == NS_PUSH_BINDING && state == "ready" {
                let mut fail = self.fail_next_ready_put.lock().unwrap();
                if *fail {
                    *fail = false;
                    return Box::pin(async {
                        Err(HostError::new("storage_failed", "simulated lost confirmation"))
                    });
                }
            }
        }
        self.inner.call(service, method, input)
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.inner.emit(topic, data)
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.inner.emit_intercept(topic, data)
    }

    fn spawn_wake(&self, room_id: String, session_id: String) {
        self.inner.spawn_wake(room_id, session_id);
    }
}

fn ready_event(session_id: &str, generation: &str, workspace_id: &str) -> ComputeReady {
    ComputeReady {
        session_id: session_id.to_owned(),
        provider_id: "cf-container".to_owned(),
        service: "service.compute.cf".to_owned(),
        generation: generation.to_owned(),
        workspace_id: workspace_id.to_owned(),
    }
}

async fn setup_room_with_repos(
    host: &HydrateHost,
    transfer: Arc<FakeHydrateTransfer>,
    repos: &[&str],
) -> (RoomsState, String, String) {
    let state = RoomsState::new(RoomsConfig::default())
        .with_compute_hydrate(Some(transfer as Arc<dyn ComputeHydrateTransfer>));
    let created = ops::create_room(
        &state,
        host,
        ops::CreateRoomReq {
            id: None,
            name: "lab".to_owned(),
            folder_id: None,
            runtime: None,
            approval_required: false,
            root_name: Some("root".to_owned()),
            root_profile: String::new(),
            root_host: String::new(),
        },
    )
    .await
    .unwrap();
    for repo in repos {
        register_repo(
            &state,
            host,
            RegisterRepoReq {
                room_id: created.room.id.clone(),
                repo: (*repo).to_owned(),
                pr_events: Some(false),
            },
        )
        .await
        .unwrap();
    }
    (state, created.room.id, created.room.root_session_id)
}

#[test]
fn derive_target_branch_rejects_invalid_and_default_branch() {
    assert_eq!(
        derive_target_branch("boxes-dynacho-hydrate-impl", "ses_1", "main"),
        "boxes-dynacho-hydrate-impl"
    );
    assert_eq!(derive_target_branch("main", "ses_1", "main"), "dyna/ses_1");
    assert_eq!(
        derive_target_branch("bad branch name", "ses_2", "main"),
        "dyna/ses_2"
    );
    assert_eq!(derive_target_branch("a..b", "ses_3", "main"), "dyna/ses_3");
    assert_eq!(derive_target_branch("HEAD", "ses_4", "main"), "dyna/ses_4");
    assert_eq!(
        derive_target_branch("foo.lock", "ses_5", "main"),
        "dyna/ses_5"
    );
    assert_eq!(derive_target_branch("", "ses_6", "main"), "dyna/ses_6");
}

#[tokio::test]
async fn first_hydrate_persists_hydrating_before_transfer_then_ready() {
    let host = Arc::new(HydrateHost::default());
    host.set_default_branch("owner/repo", "main", COMMIT_A, TREE_A);
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, _, sid) = setup_room_with_repos(&host, Arc::clone(&transfer), &["owner/repo"]).await;
    let host_check = Arc::clone(&host);
    let sid_check = sid.clone();
    *transfer.on_hydrate.lock().unwrap() = Some(Box::new(move |_| {
        let mid = host_check.binding(&sid_check, "owner/repo").unwrap();
        assert_eq!(
            mid.state,
            CheckoutBindingState::Hydrating {
                planned_commit: COMMIT_A.to_owned(),
                planned_tree: TREE_A.to_owned(),
            }
        );
    }));
    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        state: ComputeCheckoutProbeState::Absent,
    });
    transfer.queue_hydrate(HydrateComputeRepoRes {
        status: ComputeHydrateStatus::Hydrated,
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        repo_subpath: "owner/repo".to_owned(),
        branch: "root".to_owned(),
        head_sha: HEAD_A.to_owned(),
        tree_sha: TREE_A.to_owned(),
    });

    on_compute_ready(&state, &*host, &ready_event(&sid, "gen-1", "ws-1"))
        .await
        .unwrap();

    let binding = host.binding(&sid, "owner/repo").unwrap();
    assert_eq!(binding.workspace_id, "ws-1");
    assert_eq!(binding.branch, "root");
    assert_eq!(
        binding.state,
        CheckoutBindingState::Ready {
            github_parent_sha: COMMIT_A.to_owned(),
            expected_base_tree_sha: TREE_A.to_owned(),
            last_head_sha: Some(HEAD_A.to_owned()),
        }
    );

    on_compute_ready(&state, &*host, &ready_event(&sid, "gen-1", "ws-1"))
        .await
        .unwrap();
    assert_eq!(transfer.hydrate_calls.lock().unwrap().len(), 1);
    assert_eq!(transfer.probe_calls.lock().unwrap().len(), 1);
}

async fn seed_ready_binding(
    host: &HydrateHost,
    transfer: &Arc<FakeHydrateTransfer>,
) -> (RoomsState, String) {
    host.set_default_branch("owner/repo", "main", COMMIT_A, TREE_A);
    let (state, _, sid) = setup_room_with_repos(host, Arc::clone(transfer), &["owner/repo"]).await;
    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        state: ComputeCheckoutProbeState::Absent,
    });
    transfer.queue_hydrate(HydrateComputeRepoRes {
        status: ComputeHydrateStatus::Hydrated,
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        repo_subpath: "owner/repo".to_owned(),
        branch: "root".to_owned(),
        head_sha: HEAD_A.to_owned(),
        tree_sha: TREE_A.to_owned(),
    });
    on_compute_ready(&state, host, &ready_event(&sid, "gen-1", "ws-1"))
        .await
        .unwrap();
    (state, sid)
}

#[tokio::test]
async fn restore_rebinds_compatible_and_rejects_conflicts() {
    let host = HydrateHost::default();
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, sid) = seed_ready_binding(&host, &transfer).await;

    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-2".to_owned(),
        workspace_id: "ws-2".to_owned(),
        state: ComputeCheckoutProbeState::PlainCheckout {
            head_sha: Some(HEAD_B.to_owned()),
            has_expected_tree: true,
        },
    });
    on_compute_ready(&state, &host, &ready_event(&sid, "gen-2", "ws-2"))
        .await
        .unwrap();
    let rebound = host.binding(&sid, "owner/repo").unwrap();
    assert_eq!(rebound.workspace_id, "ws-2");
    assert_eq!(
        rebound.state,
        CheckoutBindingState::Ready {
            github_parent_sha: COMMIT_A.to_owned(),
            expected_base_tree_sha: TREE_A.to_owned(),
            last_head_sha: Some(HEAD_A.to_owned()),
        }
    );
    assert_eq!(transfer.hydrate_calls.lock().unwrap().len(), 1);

    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-3".to_owned(),
        workspace_id: "ws-3".to_owned(),
        state: ComputeCheckoutProbeState::PlainCheckout {
            head_sha: Some(HEAD_B.to_owned()),
            has_expected_tree: false,
        },
    });
    let err = on_compute_ready(&state, &host, &ready_event(&sid, "gen-3", "ws-3"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "checkout_conflict");
    assert_eq!(host.binding(&sid, "owner/repo").unwrap().workspace_id, "ws-2");

    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-4".to_owned(),
        workspace_id: "ws-4".to_owned(),
        state: ComputeCheckoutProbeState::Unsupported {
            reason: "non-git directory".to_owned(),
        },
    });
    let err = on_compute_ready(&state, &host, &ready_event(&sid, "gen-4", "ws-4"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "checkout_conflict");
}

#[tokio::test]
async fn restore_absent_rehydrates_fresh_binding() {
    let host = HydrateHost::default();
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, sid) = seed_ready_binding(&host, &transfer).await;

    host.set_default_branch("owner/repo", "main", COMMIT_B, TREE_B);
    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-5".to_owned(),
        workspace_id: "ws-5".to_owned(),
        state: ComputeCheckoutProbeState::Absent,
    });
    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-5".to_owned(),
        workspace_id: "ws-5".to_owned(),
        state: ComputeCheckoutProbeState::Absent,
    });
    transfer.queue_hydrate(HydrateComputeRepoRes {
        status: ComputeHydrateStatus::Hydrated,
        generation: "gen-5".to_owned(),
        workspace_id: "ws-5".to_owned(),
        repo_subpath: "owner/repo".to_owned(),
        branch: "root".to_owned(),
        head_sha: HEAD_B.to_owned(),
        tree_sha: TREE_B.to_owned(),
    });
    on_compute_ready(&state, &host, &ready_event(&sid, "gen-5", "ws-5"))
        .await
        .unwrap();
    let rehydrated = host.binding(&sid, "owner/repo").unwrap();
    assert_eq!(rehydrated.workspace_id, "ws-5");
    assert_eq!(
        rehydrated.state,
        CheckoutBindingState::Ready {
            github_parent_sha: COMMIT_B.to_owned(),
            expected_base_tree_sha: TREE_B.to_owned(),
            last_head_sha: Some(HEAD_B.to_owned()),
        }
    );
}

#[tokio::test]
async fn lost_confirmation_retry_reuses_persisted_plan_when_remote_moves() {
    let host = HydrateHost::default();
    host.set_default_branch("owner/repo", "main", COMMIT_A, TREE_A);
    *host.fail_next_ready_put.lock().unwrap() = true;
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, _, sid) = setup_room_with_repos(&host, Arc::clone(&transfer), &["owner/repo"]).await;
    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        state: ComputeCheckoutProbeState::Absent,
    });
    transfer.queue_hydrate(HydrateComputeRepoRes {
        status: ComputeHydrateStatus::Hydrated,
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        repo_subpath: "owner/repo".to_owned(),
        branch: "root".to_owned(),
        head_sha: HEAD_A.to_owned(),
        tree_sha: TREE_A.to_owned(),
    });
    let err = on_compute_ready(&state, &host, &ready_event(&sid, "gen-1", "ws-1"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "storage_failed");
    assert_eq!(
        host.binding(&sid, "owner/repo").unwrap().state,
        CheckoutBindingState::Hydrating {
            planned_commit: COMMIT_A.to_owned(),
            planned_tree: TREE_A.to_owned(),
        }
    );

    host.set_default_branch("owner/repo", "main", COMMIT_B, TREE_B);
    let calls_before = host.read_branch_calls.lock().unwrap().len();
    transfer.queue_hydrate(HydrateComputeRepoRes {
        status: ComputeHydrateStatus::AlreadyPresent,
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        repo_subpath: "owner/repo".to_owned(),
        branch: "root".to_owned(),
        head_sha: HEAD_A.to_owned(),
        tree_sha: TREE_A.to_owned(),
    });
    on_compute_ready(&state, &host, &ready_event(&sid, "gen-1", "ws-1"))
        .await
        .unwrap();

    assert_eq!(host.read_branch_calls.lock().unwrap().len(), calls_before);
    let hydrate_calls = transfer.hydrate_calls.lock().unwrap();
    assert_eq!(hydrate_calls.len(), 2);
    assert_eq!(hydrate_calls[1].base_commit, COMMIT_A);
    assert_eq!(hydrate_calls[1].expected_tree_sha, TREE_A);
    assert_eq!(
        host.binding(&sid, "owner/repo").unwrap().state,
        CheckoutBindingState::Ready {
            github_parent_sha: COMMIT_A.to_owned(),
            expected_base_tree_sha: TREE_A.to_owned(),
            last_head_sha: Some(HEAD_A.to_owned()),
        }
    );
}

#[tokio::test]
async fn multi_repo_room_hydrates_both_repos_sharing_one_workspace() {
    let host = HydrateHost::default();
    host.set_default_branch("owner/a", "main", COMMIT_A, TREE_A);
    host.set_default_branch("owner/b", "main", COMMIT_B, TREE_B);
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, _, sid) =
        setup_room_with_repos(&host, Arc::clone(&transfer), &["owner/b", "owner/a"]).await;
    for (subpath, head, tree) in [("owner/a", HEAD_A, TREE_A), ("owner/b", HEAD_B, TREE_B)] {
        transfer.queue_probe(ProbeComputeRepoRes {
            generation: "gen-1".to_owned(),
            workspace_id: "ws-shared".to_owned(),
            state: ComputeCheckoutProbeState::Absent,
        });
        transfer.queue_hydrate(HydrateComputeRepoRes {
            status: ComputeHydrateStatus::Hydrated,
            generation: "gen-1".to_owned(),
            workspace_id: "ws-shared".to_owned(),
            repo_subpath: subpath.to_owned(),
            branch: "root".to_owned(),
            head_sha: head.to_owned(),
            tree_sha: tree.to_owned(),
        });
    }

    on_compute_ready(&state, &host, &ready_event(&sid, "gen-1", "ws-shared"))
        .await
        .unwrap();

    let binding_a = host.binding(&sid, "owner/a").unwrap();
    let binding_b = host.binding(&sid, "owner/b").unwrap();
    assert_eq!(binding_a.workspace_id, "ws-shared");
    assert_eq!(binding_b.workspace_id, "ws-shared");
    assert_eq!(binding_a.repo_subpath, "owner/a");
    assert_eq!(binding_b.repo_subpath, "owner/b");
}

#[tokio::test]
async fn tree_mismatch_and_unrecognized_existing_checkout_fail_closed() {
    let host = HydrateHost::default();
    host.set_default_branch("owner/repo", "main", COMMIT_A, TREE_A);
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, _, sid) = setup_room_with_repos(&host, Arc::clone(&transfer), &["owner/repo"]).await;

    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        state: ComputeCheckoutProbeState::PlainCheckout {
            head_sha: Some(HEAD_A.to_owned()),
            has_expected_tree: true,
        },
    });
    let err = on_compute_ready(&state, &host, &ready_event(&sid, "gen-1", "ws-1"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "checkout_conflict");
    assert!(host.binding(&sid, "owner/repo").is_none());

    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        state: ComputeCheckoutProbeState::Absent,
    });
    transfer.queue_hydrate(HydrateComputeRepoRes {
        status: ComputeHydrateStatus::Hydrated,
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        repo_subpath: "owner/repo".to_owned(),
        branch: "root".to_owned(),
        head_sha: HEAD_A.to_owned(),
        tree_sha: TREE_B.to_owned(),
    });
    let err = on_compute_ready(&state, &host, &ready_event(&sid, "gen-1", "ws-1"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "tree_mismatch");
    assert!(matches!(
        host.binding(&sid, "owner/repo").unwrap().state,
        CheckoutBindingState::Hydrating { .. }
    ));
}

#[tokio::test]
async fn fresh_install_already_present_conflict_stays_closed_on_retry() {
    let host = HydrateHost::default();
    host.set_default_branch("owner/repo", "main", COMMIT_A, TREE_A);
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, _, sid) = setup_room_with_repos(&host, Arc::clone(&transfer), &["owner/repo"]).await;

    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        state: ComputeCheckoutProbeState::Absent,
    });
    transfer.queue_hydrate(HydrateComputeRepoRes {
        status: ComputeHydrateStatus::AlreadyPresent,
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        repo_subpath: "owner/repo".to_owned(),
        branch: "root".to_owned(),
        head_sha: HEAD_A.to_owned(),
        tree_sha: TREE_A.to_owned(),
    });
    let err1 = on_compute_ready(&state, &host, &ready_event(&sid, "gen-1", "ws-1"))
        .await
        .unwrap_err();
    assert_eq!(err1.code, "checkout_conflict");
    assert!(host.binding(&sid, "owner/repo").is_none());

    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        state: ComputeCheckoutProbeState::PlainCheckout {
            head_sha: Some(HEAD_A.to_owned()),
            has_expected_tree: true,
        },
    });
    let err2 = on_compute_ready(&state, &host, &ready_event(&sid, "gen-1", "ws-1"))
        .await
        .unwrap_err();
    assert_eq!(err2.code, "checkout_conflict");
    assert!(host.binding(&sid, "owner/repo").is_none());
    assert_eq!(transfer.hydrate_calls.lock().unwrap().len(), 1);
}

async fn seed_unconfirmed_hydrating(
    host: &HydrateHost,
    transfer: &Arc<FakeHydrateTransfer>,
) -> (RoomsState, String) {
    host.set_default_branch("owner/repo", "main", COMMIT_A, TREE_A);
    *host.fail_next_ready_put.lock().unwrap() = true;
    let (state, _, sid) = setup_room_with_repos(host, Arc::clone(transfer), &["owner/repo"]).await;
    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        state: ComputeCheckoutProbeState::Absent,
    });
    transfer.queue_hydrate(HydrateComputeRepoRes {
        status: ComputeHydrateStatus::Hydrated,
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        repo_subpath: "owner/repo".to_owned(),
        branch: "root".to_owned(),
        head_sha: HEAD_A.to_owned(),
        tree_sha: TREE_A.to_owned(),
    });
    assert!(
        on_compute_ready(&state, host, &ready_event(&sid, "gen-1", "ws-1"))
            .await
            .is_err()
    );
    (state, sid)
}

#[tokio::test]
async fn unconfirmed_hydrating_workspace_change_rejects_unresolvable_head_and_wrong_branch() {
    let host = HydrateHost::default();
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, sid) = seed_unconfirmed_hydrating(&host, &transfer).await;

    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-2".to_owned(),
        workspace_id: "ws-2".to_owned(),
        state: ComputeCheckoutProbeState::PlainCheckout {
            head_sha: None,
            has_expected_tree: true,
        },
    });
    let err = on_compute_ready(&state, &host, &ready_event(&sid, "gen-2", "ws-2"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "checkout_conflict");

    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-2".to_owned(),
        workspace_id: "ws-2".to_owned(),
        state: ComputeCheckoutProbeState::PlainCheckout {
            head_sha: Some(HEAD_A.to_owned()),
            has_expected_tree: true,
        },
    });
    transfer.queue_hydrate(HydrateComputeRepoRes {
        status: ComputeHydrateStatus::AlreadyPresent,
        generation: "gen-2".to_owned(),
        workspace_id: "ws-2".to_owned(),
        repo_subpath: "owner/repo".to_owned(),
        branch: "wrong-branch".to_owned(),
        head_sha: HEAD_A.to_owned(),
        tree_sha: TREE_A.to_owned(),
    });
    let err = on_compute_ready(&state, &host, &ready_event(&sid, "gen-2", "ws-2"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "checkout_conflict");
    assert!(matches!(
        host.binding(&sid, "owner/repo").unwrap().state,
        CheckoutBindingState::Hydrating { .. }
    ));
}

#[tokio::test]
async fn revoking_repo_during_probe_aborts_before_any_archive_transfer() {
    let host = Arc::new(HydrateHost::default());
    host.set_default_branch("owner/repo", "main", COMMIT_A, TREE_A);
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, room_id, sid) =
        setup_room_with_repos(&host, Arc::clone(&transfer), &["owner/repo"]).await;
    let host_revoke = Arc::clone(&host);
    *transfer.on_probe.lock().unwrap() = Some(Box::new(move |_| {
        let mut kv = host_revoke.inner.kv.lock().unwrap();
        let entry = kv
            .get_mut(&(store::NS_META.to_owned(), store::room_key(&room_id)))
            .unwrap();
        entry["repos"] = json!([]);
    }));
    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        state: ComputeCheckoutProbeState::Absent,
    });

    let err = on_compute_ready(&state, &*host, &ready_event(&sid, "gen-1", "ws-1"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "repo_not_authorized");
    assert!(transfer.hydrate_calls.lock().unwrap().is_empty());
    assert!(host.binding(&sid, "owner/repo").is_none());
}

#[tokio::test]
async fn hydrating_w1_to_absent_w2_rejects_already_present_and_clears_plan() {
    let host = HydrateHost::default();
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, sid) = seed_unconfirmed_hydrating(&host, &transfer).await;

    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-2".to_owned(),
        workspace_id: "ws-2".to_owned(),
        state: ComputeCheckoutProbeState::Absent,
    });
    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-2".to_owned(),
        workspace_id: "ws-2".to_owned(),
        state: ComputeCheckoutProbeState::Absent,
    });
    transfer.queue_hydrate(HydrateComputeRepoRes {
        status: ComputeHydrateStatus::AlreadyPresent,
        generation: "gen-2".to_owned(),
        workspace_id: "ws-2".to_owned(),
        repo_subpath: "owner/repo".to_owned(),
        branch: "root".to_owned(),
        head_sha: HEAD_A.to_owned(),
        tree_sha: TREE_A.to_owned(),
    });
    let err = on_compute_ready(&state, &host, &ready_event(&sid, "gen-2", "ws-2"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "checkout_conflict");
    assert!(host.binding(&sid, "owner/repo").is_none());
}

#[tokio::test]
async fn revoking_repo_during_confirmed_restore_denies_rebind_and_preserves_checkpoint() {
    let host = Arc::new(HydrateHost::default());
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, sid) = seed_ready_binding(&host, &transfer).await;
    let room_id = store::get_session_room(&*host, &sid).await.unwrap().unwrap();
    let before = host.binding(&sid, "owner/repo").unwrap();

    let host_revoke = Arc::clone(&host);
    *transfer.on_probe.lock().unwrap() = Some(Box::new(move |_| {
        let mut kv = host_revoke.inner.kv.lock().unwrap();
        let entry = kv
            .get_mut(&(store::NS_META.to_owned(), store::room_key(&room_id)))
            .unwrap();
        entry["repos"] = json!([]);
    }));
    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-2".to_owned(),
        workspace_id: "ws-2".to_owned(),
        state: ComputeCheckoutProbeState::PlainCheckout {
            head_sha: Some(HEAD_B.to_owned()),
            has_expected_tree: true,
        },
    });
    let err = on_compute_ready(&state, &*host, &ready_event(&sid, "gen-2", "ws-2"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "repo_not_authorized");
    assert_eq!(host.binding(&sid, "owner/repo").unwrap(), before);
    assert_eq!(transfer.hydrate_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn revoking_repo_during_cold_restore_denies_transfer_and_preserves_checkpoint() {
    let host = Arc::new(HydrateHost::default());
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, sid) = seed_ready_binding(&host, &transfer).await;
    let room_id = store::get_session_room(&*host, &sid).await.unwrap().unwrap();
    let before = host.binding(&sid, "owner/repo").unwrap();

    let host_revoke = Arc::clone(&host);
    *transfer.on_probe.lock().unwrap() = Some(Box::new(move |_| {
        let mut kv = host_revoke.inner.kv.lock().unwrap();
        let entry = kv
            .get_mut(&(store::NS_META.to_owned(), store::room_key(&room_id)))
            .unwrap();
        entry["repos"] = json!([]);
    }));
    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-2".to_owned(),
        workspace_id: "ws-2".to_owned(),
        state: ComputeCheckoutProbeState::Absent,
    });
    let err = on_compute_ready(&state, &*host, &ready_event(&sid, "gen-2", "ws-2"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "repo_not_authorized");
    assert_eq!(host.binding(&sid, "owner/repo").unwrap(), before);
    assert_eq!(transfer.hydrate_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn session_closed_deletes_binding_and_evicts_hydration_gates() {
    let host = HydrateHost::default();
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, sid) = seed_ready_binding(&host, &transfer).await;
    let prefix = format!("hydrate:{sid}:");
    assert!(state.has_gate_with_prefix(&prefix));
    assert!(host.binding(&sid, "owner/repo").is_some());

    on_sessions_closed(&state, &host, std::slice::from_ref(&sid)).await;
    assert!(!state.has_gate_with_prefix(&prefix));
    assert!(host.binding(&sid, "owner/repo").is_none());
}

#[tokio::test]
async fn session_closed_preserves_binding_while_push_intent_unsettled() {
    let host = HydrateHost::default();
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, sid) = seed_ready_binding(&host, &transfer).await;
    let key = push_binding_key(&sid, "owner/repo");
    store::put_kv(&host, NS_PUSH_INFLIGHT, &key, &json!({ "pending_id": "p1" }))
        .await
        .unwrap();

    on_sessions_closed(&state, &host, std::slice::from_ref(&sid)).await;
    assert!(host.binding(&sid, "owner/repo").is_some());
    assert!(!state.has_gate_with_prefix(&format!("hydrate:{sid}:")));
}

#[tokio::test]
async fn compute_ready_skips_closed_session() {
    let host = HydrateHost::default();
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, sid) = seed_ready_binding(&host, &transfer).await;
    let room_id = store::get_session_room(&host, &sid).await.unwrap().unwrap();
    on_sessions_closed(&state, &host, std::slice::from_ref(&sid)).await;
    assert!(host.binding(&sid, "owner/repo").is_none());

    let mut tree = store::get_stored_tree(&host, &room_id).await.unwrap().unwrap();
    tree.sessions.get_mut(&sid).unwrap().state = dyna_room::types::SessionState::Closed;
    store::put_kv(&host, store::NS_TREE, &store::room_key(&room_id), &tree)
        .await
        .unwrap();

    on_compute_ready(&state, &host, &ready_event(&sid, "gen-2", "ws-2"))
        .await
        .unwrap();
    assert!(host.binding(&sid, "owner/repo").is_none());
    assert!(!state.has_gate_with_prefix(&format!("hydrate:{sid}:")));
    assert_eq!(transfer.hydrate_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn close_during_first_probe_aborts_without_writing_binding_or_starting_transfer() {
    let host = Arc::new(HydrateHost::default());
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, room_id, sid) =
        setup_room_with_repos(&host, Arc::clone(&transfer), &["owner/repo"]).await;
    let state = Arc::new(state);
    host.set_branch("owner/repo", "main", COMMIT_A, TREE_A);

    let host_close = Arc::clone(&host);
    let room_close = room_id.clone();
    let sid_close = sid.clone();
    let state_close = Arc::clone(&state);
    *transfer.on_probe.lock().unwrap() = Some(Box::new(move |_| {
        let mut kv = host_close.inner.kv.lock().unwrap();
        let entry = kv
            .get_mut(&(store::NS_TREE.to_owned(), store::room_key(&room_close)))
            .unwrap();
        entry["sessions"][&sid_close]["state"] = json!("closed");
        drop(kv);
        state_close.drop_gates_with_prefix(&format!("hydrate:{sid_close}:"));
    }));
    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        state: ComputeCheckoutProbeState::Absent,
    });

    let err = on_compute_ready(&state, &*host, &ready_event(&sid, "gen-1", "ws-1"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "session_closed");
    assert!(host.binding(&sid, "owner/repo").is_none());
    assert!(transfer.hydrate_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn binding_write_serializes_with_room_close_gate() {
    let host = Arc::new(HydrateHost::default());
    let transfer = Arc::new(FakeHydrateTransfer::default());
    let (state, room_id, sid) =
        setup_room_with_repos(&host, Arc::clone(&transfer), &["owner/repo"]).await;
    let state = Arc::new(state);
    host.set_branch("owner/repo", "main", COMMIT_A, TREE_A);
    let probed = Arc::new(tokio::sync::Notify::new());
    let probed_cb = Arc::clone(&probed);
    *transfer.on_probe.lock().unwrap() = Some(Box::new(move |_| {
        probed_cb.notify_one();
    }));
    transfer.queue_probe(ProbeComputeRepoRes {
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        state: ComputeCheckoutProbeState::Absent,
    });

    let room_guard = state.gate(&store::room_key(&room_id)).hold_owned().await;
    let task_state = Arc::clone(&state);
    let task_host = Arc::clone(&host);
    let task_sid = sid.clone();
    let hydrate_task = tokio::spawn(async move {
        on_compute_ready(&task_state, &*task_host, &ready_event(&task_sid, "gen-1", "ws-1")).await
    });

    probed.notified().await;
    tokio::task::yield_now().await;
    assert!(!hydrate_task.is_finished());
    assert!(host.binding(&sid, "owner/repo").is_none());

    {
        let mut kv = host.inner.kv.lock().unwrap();
        let entry = kv
            .get_mut(&(store::NS_TREE.to_owned(), store::room_key(&room_id)))
            .unwrap();
        entry["sessions"][&sid]["state"] = json!("closed");
    }
    drop(room_guard);

    let err = hydrate_task.await.unwrap().unwrap_err();
    assert_eq!(err.code, "session_closed");
    assert!(host.binding(&sid, "owner/repo").is_none());
    assert!(transfer.hydrate_calls.lock().unwrap().is_empty());
}
