use dyna_room::api::CloseSessionReq;
use nacho_contracts::compute::ComputeSessionReq;

use super::*;
use crate::models::SessionRuntime;

struct ComputeCloseHost<'a> {
    host: &'a FakeHost,
    room_id: &'a str,
    subtree: &'a [&'a str],
    fail_session: Option<&'a str>,
    compute_missing: bool,
    clear_calls: Mutex<Vec<String>>,
}

impl Host for ComputeCloseHost<'_> {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            match (service, method) {
                (services::RUNTIMES, "unpin_compute") if self.compute_missing => Err(HostError::new(
                    "service_not_found",
                    "runtime registry unavailable",
                )),
                (services::RUNTIMES, "unpin_compute") => {
                    let request: ComputeSessionReq = decode(input)?;
                    assert!(
                        self.host
                            .events
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|(topic, _)| topic == crate::manifest::TOPIC_SESSION_CLOSED)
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
                        .push(request.session_id.clone());
                    if self.fail_session == Some(request.session_id.as_str()) {
                        return Err(HostError::new("delete_failed", "backend refused deletion"));
                    }
                    Ok(Value::Null)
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

async fn cleanup_notices(host: &FakeHost, room_id: &str) -> Vec<String> {
    store::read_feed(host, room_id, 0, None)
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.post.text)
        .filter(|text| text.contains("could not release their sandboxes"))
        .collect()
}

#[tokio::test]
async fn close_clears_compute_after_committing_the_subtree_and_reports_failures() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let parent = start_child(&state, &host, room_id, "parent", &created.root_session.id)
        .await
        .session
        .id;
    let child = start_child(&state, &host, room_id, "child", &parent)
        .await
        .session
        .id;
    set_active_turn(&state, &host, room_id, &parent, "pending").await;
    set_active_turn(&state, &host, room_id, &child, "pending").await;
    let subtree = [parent.as_str(), child.as_str()];
    let close_host = ComputeCloseHost {
        host: &host,
        room_id,
        subtree: &subtree,
        fail_session: Some(child.as_str()),
        compute_missing: false,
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
        vec![child.clone(), parent.clone()]
    );
    let notices = cleanup_notices(&host, room_id).await;
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains(&child));
    assert!(!notices[0].contains(&parent));
    assert!(!notices[0].contains("backend refused deletion"));
}

#[tokio::test]
async fn close_reports_missing_compute_service_in_cleanup_notice() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let child = start_child(&state, &host, room_id, "child", &created.root_session.id)
        .await
        .session
        .id;
    let close_host = ComputeCloseHost {
        host: &host,
        room_id,
        subtree: &[child.as_str()],
        fail_session: None,
        compute_missing: true,
        clear_calls: Mutex::default(),
    };
    let req = CloseSessionReq {
        room_id: room_id.clone(),
        session_id: child.clone(),
    };
    let result = ops::close_session(&state, &close_host, Principal::Owner, req)
        .await
        .unwrap();
    assert_eq!(result.closed.as_slice(), std::slice::from_ref(&child));
    let notices = cleanup_notices(&host, room_id).await;
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains(&child));
}
