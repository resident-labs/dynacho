use dyna_room::api::CloseSessionReq;
use nacho_contracts::agent::{ClearReq, ClearRes};

use super::*;
use crate::models::SessionRuntime;

struct SandboxCloseHost<'a> {
    host: &'a FakeHost,
    room_id: &'a str,
    subtree: &'a [&'a str],
    missing_registry_method: Option<&'a str>,
    clear_calls: Mutex<Vec<(String, String)>>,
}

impl Host for SandboxCloseHost<'_> {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            match (service, method) {
                (services::RUNTIMES, method) if self.missing_registry_method == Some(method) => {
                    Err(HostError::new(
                        "service_not_found",
                        "runtime registry unavailable",
                    ))
                }
                (services::RUNTIMES, "list") => {
                    let mut listed = FakeHost::list_test_runtimes();
                    listed["default_runtime_id"] = json!("incus-b");
                    listed["runtimes"].as_array_mut().unwrap().push(json!({
                        "id": "sandbox-router",
                        "plugin_id": "dyna.sandbox-router",
                        "service": "service.sandbox_router",
                        "label": "Router",
                        "icon": "box",
                        "description": "test",
                        "readiness": "ready"
                    }));
                    Ok(listed)
                }
                (_, "clear") => {
                    let request: ClearReq = decode(input)?;
                    assert!(
                        self.host
                            .events
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|(topic, _)| { topic == crate::manifest::TOPIC_SESSION_CLOSED })
                    );
                    let tree = store::get_tree(self.host, self.room_id).await?.unwrap();
                    for sid in self.subtree {
                        assert_eq!(tree.sessions[*sid].state, SessionState::Closed);
                        let runtime: SessionRuntime =
                            store::get_kv(self.host, store::NS_SESS, &store::sess_key(sid))
                                .await?
                                .unwrap();
                        assert!(runtime.active_turn.is_none());
                    }
                    self.clear_calls
                        .lock()
                        .unwrap()
                        .push((service.to_owned(), request.session_id.clone()));
                    if service == "service.sandbox_router" {
                        return Err(HostError::new("delete_failed", "backend refused deletion"));
                    }
                    encode(&ClearRes {
                        session_id: request.session_id,
                        cleared: true,
                    })
                }
                _ => self.host.call(service, method, input).await,
            }
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.host.emit(topic, data)
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.host.emit_intercept(topic, data)
    }
}

async fn start_bound_child(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    parent: &str,
    (name, runtime): (&str, Option<&str>),
) -> String {
    let id = start_child(state, host, room_id, name, parent)
        .await
        .session
        .id;
    if let Some(runtime) = runtime {
        crate::runtime_route::set_thread_sandbox(host, &id, runtime).await;
    } else {
        host.thread_sandboxes
            .lock()
            .unwrap()
            .retain(|(sid, _)| sid != &id);
        crate::runtime_route::set_thread_runtime(host, &id, "incus-b").await;
    }
    set_active_turn(state, host, room_id, &id, "pending").await;
    id
}

async fn cleanup_notices(host: &FakeHost, room_id: &str) -> Vec<String> {
    store::read_feed(host, room_id, 0, None)
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.post.text)
        .filter(|text| text.contains("could not release their sandboxes"))
        .collect()
}

async fn start_subtree(state: &RoomsState, host: &FakeHost, room: &CreateRoomRes) -> [String; 5] {
    let room_id = &room.room.id;
    let parent = start_bound_child(
        state,
        host,
        room_id,
        &room.root_session.id,
        ("parent", Some("incus-a")),
    )
    .await;
    let routed = start_bound_child(
        state,
        host,
        room_id,
        &parent,
        ("routed", Some("sandbox-router")),
    )
    .await;
    let missing = start_bound_child(
        state,
        host,
        room_id,
        &parent,
        ("missing", Some("unregistered")),
    )
    .await;
    let local = start_bound_child(state, host, room_id, &parent, ("local", Some("local"))).await;
    let unbound = start_bound_child(state, host, room_id, &parent, ("unbound", None)).await;
    [parent, routed, missing, local, unbound]
}

#[tokio::test]
async fn close_releases_only_bound_sandboxes_after_committing_the_subtree() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let [parent, routed, missing, local, unbound] = start_subtree(&state, &host, &created).await;
    let subtree = [
        parent.as_str(),
        routed.as_str(),
        missing.as_str(),
        local.as_str(),
        unbound.as_str(),
    ];
    let close_host = SandboxCloseHost {
        host: &host,
        room_id,
        subtree: &subtree,
        missing_registry_method: None,
        clear_calls: Mutex::default(),
    };
    let req = CloseSessionReq {
        room_id: room_id.clone(),
        session_id: parent.clone(),
    };

    *host.fail_put.lock().unwrap() = Some(store::NS_TREE.to_owned());
    assert!(
        ops::close_session(&state, &close_host, Principal::Owner, req.clone())
            .await
            .is_err()
    );
    assert!(close_host.clear_calls.lock().unwrap().is_empty());

    let closed = ops::close_session(&state, &close_host, Principal::Owner, req)
        .await
        .unwrap();
    assert_eq!(closed.closed.len(), subtree.len());
    assert_eq!(
        *close_host.clear_calls.lock().unwrap(),
        [
            ("service.sandbox_router".to_owned(), routed.clone()),
            ("service.runtime.incus_a".to_owned(), parent.clone()),
        ]
    );
    let notices = cleanup_notices(&host, room_id).await;
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains(&routed));
    assert!(notices[0].contains(&missing));
    assert!(!notices[0].contains(&parent));
    assert!(!notices[0].contains(&local));
    assert!(!notices[0].contains(&unbound));
    assert!(!notices[0].contains("backend refused deletion"));
}

#[tokio::test]
async fn close_reports_a_missing_registry_only_after_finding_a_binding() {
    for method in ["get_thread_sandbox", "list"] {
        let state = RoomsState::new(RoomsConfig::default());
        let host = FakeHost::default();
        let created = setup_room(&state, &host).await;
        let room_id = &created.room.id;
        let id = start_bound_child(
            &state,
            &host,
            room_id,
            &created.root_session.id,
            ("child", Some("incus-a")),
        )
        .await;
        let close_host = SandboxCloseHost {
            host: &host,
            room_id,
            subtree: &[id.as_str()],
            missing_registry_method: Some(method),
            clear_calls: Mutex::default(),
        };
        let req = CloseSessionReq {
            room_id: room_id.clone(),
            session_id: id.clone(),
        };
        let result = ops::close_session(&state, &close_host, Principal::Owner, req)
            .await
            .unwrap();
        assert_eq!(result.closed.as_slice(), std::slice::from_ref(&id));
        assert!(close_host.clear_calls.lock().unwrap().is_empty());
        let notices = cleanup_notices(&host, room_id).await;
        if method == "list" {
            assert_eq!(notices.len(), 1);
            assert!(notices[0].contains(&id));
        } else {
            assert!(notices.is_empty());
        }
    }
}
