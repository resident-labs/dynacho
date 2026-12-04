use dyna_room::api::CloseSessionReq;
use nacho_contracts::agent::{ClearReq, ClearRes};

use super::*;
use crate::models::SessionRuntime;

struct SandboxCloseHost<'a> {
    host: &'a FakeHost,
    room_id: &'a str,
    subtree: &'a [&'a str],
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

#[tokio::test]
async fn close_releases_only_bound_sandboxes_after_committing_the_subtree() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let parent = start_child(&state, &host, room_id, "parent", &created.root_session.id)
        .await
        .session
        .id;
    let routed = start_child(&state, &host, room_id, "routed", &parent)
        .await
        .session
        .id;
    let local = start_child(&state, &host, room_id, "local", &parent)
        .await
        .session
        .id;
    let unbound = start_child(&state, &host, room_id, "unbound", &parent)
        .await
        .session
        .id;
    host.thread_sandboxes
        .lock()
        .unwrap()
        .retain(|(sid, _)| sid != &unbound);
    crate::runtime_route::set_thread_sandbox(&host, &parent, "incus-a").await;
    crate::runtime_route::set_thread_sandbox(&host, &routed, "sandbox-router").await;
    crate::runtime_route::set_thread_sandbox(&host, &local, "local").await;
    crate::runtime_route::set_thread_runtime(&host, &unbound, "incus-b").await;
    let subtree = [
        parent.as_str(),
        routed.as_str(),
        local.as_str(),
        unbound.as_str(),
    ];
    for sid in subtree {
        set_active_turn(&state, &host, room_id, sid, "pending").await;
    }
    let close_host = SandboxCloseHost {
        host: &host,
        room_id,
        subtree: &subtree,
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
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    let notices: Vec<_> = feed
        .iter()
        .filter(|entry| {
            entry
                .post
                .text
                .contains("could not release their sandboxes")
        })
        .map(|entry| entry.post.text.as_str())
        .collect();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains(&routed));
    assert!(!notices[0].contains(&parent));
    assert!(!notices[0].contains("backend refused deletion"));
}
