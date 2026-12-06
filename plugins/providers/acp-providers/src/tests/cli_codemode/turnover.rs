use dyna_accounts_contracts::NativeSessionOwner;

use super::*;

#[tokio::test]
async fn resets_retire_each_cli_bearer_across_narrow_and_ordinary_launches() {
    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeAcpLog {
        native_session_ids: Mutex::new(
            ["original", "narrow", "ordinary"].map(str::to_owned).into(),
        ),
        ..Default::default()
    });
    let mut state = state(&log);
    let _server = start_bridge(&mut state, &host).await;
    *host.mcp_exclusions.lock().unwrap() = vec!["post".into()];
    selection(&host, None);
    run(&state, &host, 1).await.unwrap();
    let old = descriptor(&log, 0);
    assert_eq!(state.supervisor.reap_idle(Duration::ZERO).await, [SID]);
    reset(&state, &host).await.unwrap();
    assert_eq!(rpc(&old, "ping", Value::Null).await.0, 401);
    host.mcp_exclusions.lock().unwrap().clear();
    selection(&host, Some("code_exec"));
    run(&state, &host, 2).await.unwrap();
    run(&state, &host, 3).await.unwrap();
    let narrow = descriptor(&log, 1);
    assert_eq!(rpc(&narrow, "ping", Value::Null).await.0, 200);
    reset(&state, &host).await.unwrap();
    selection(&host, None);
    run(&state, &host, 4).await.unwrap();
    assert_eq!(rpc(&narrow, "ping", Value::Null).await.0, 401);
    let prompts = log.params_for("session/prompt");
    for (index, native) in ["original", "narrow", "narrow", "ordinary"]
        .into_iter()
        .enumerate()
    {
        assert_eq!(prompts[index]["sessionId"], native);
        assert_eq!(
            prompts[index]["prompt"][0]["text"],
            format!("request {}", index + 1)
        );
    }
    assert_eq!(prompts.len(), 4);
}

#[tokio::test]
async fn busy_retirement_rejects_narrow_and_mismatched_owners_but_revokes_matching_ordinary() {
    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeAcpLog::default());
    let mut state = state(&log);
    let _server = start_bridge(&mut state, &host).await;
    let owner = NativeSessionOwner {
        provider_id: PROVIDER.to_owned(),
        account_id: "account-a".to_owned(),
        native_session_id: "original".to_owned(),
    };
    let wrong = NativeSessionOwner {
        native_session_id: "different".to_owned(),
        ..owner.clone()
    };
    for (direct_tool, expected, error) in [
        (Some("code_exec"), &owner, Some("provider_in_flight")),
        (None, &wrong, Some("conversation_owner_mismatch")),
        (None, &owner, None),
    ] {
        assert_busy_retirement(&state, &host, &owner, (direct_tool, expected, error)).await;
    }
}

async fn assert_busy_retirement(
    state: &AgentCliState,
    host: &FakeHost,
    owner: &NativeSessionOwner,
    (direct_tool, expected, error): (Option<&str>, &NativeSessionOwner, Option<&str>),
) {
    let registry = &state.mcp_registry;
    let (servers, pending) = crate::mcp_launch::prepare(
        state,
        host,
        &state.vendors[PROVIDER],
        (SID, direct_tool),
        "retirement-credential".into(),
    )
    .await
    .unwrap();
    let counter = Arc::clone(&pending.in_flight);
    pending.finish(owner.clone()).unwrap();
    counter.fetch_add(1, Ordering::SeqCst);
    assert_eq!(
        registry
            .retire_cli(SID, Some(expected))
            .err()
            .map(|e| e.code)
            .as_deref(),
        error,
    );
    if error.is_some() {
        assert_eq!(rpc(&servers[0], "ping", Value::Null).await.0, 200);
    } else {
        assert_eq!(rpc(&servers[0], "ping", Value::Null).await.0, 401);
        assert_narrow_turnover_waits(state, host).await;
    }
    counter.fetch_sub(1, Ordering::SeqCst);
    registry.retire_cli(SID, Some(owner)).unwrap();
    assert_eq!(rpc(&servers[0], "ping", Value::Null).await.0, 401);
}

async fn assert_narrow_turnover_waits(state: &AgentCliState, host: &FakeHost) {
    let Err(error) = crate::mcp_launch::prepare(
        state,
        host,
        &state.vendors[PROVIDER],
        (SID, Some("code_exec")),
        "narrow-credential".into(),
    )
    .await
    else {
        panic!("narrow turnover replaced an occupied registration")
    };
    assert_eq!(error.code, "provider_in_flight");
}

#[tokio::test]
async fn retiring_pending_ordinary_setup_cannot_attach_or_drop_its_held_counter() {
    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeAcpLog::default());
    let mut state = state(&log);
    let _server = start_bridge(&mut state, &host).await;
    let vendor = &state.vendors[PROVIDER];
    let (old, pending) = crate::mcp_launch::prepare(
        &state,
        &*host,
        vendor,
        (SID, None),
        "pending-credential".into(),
    )
    .await
    .unwrap();
    let counter = Arc::clone(&pending.in_flight);
    counter.fetch_add(1, Ordering::SeqCst);
    state.mcp_registry.retire_cli(SID, None).unwrap();
    assert_eq!(rpc(&old[0], "ping", Value::Null).await.0, 401);
    let owner = NativeSessionOwner {
        provider_id: PROVIDER.to_owned(),
        account_id: "account-a".to_owned(),
        native_session_id: "retired".to_owned(),
    };
    assert_eq!(
        pending.finish(owner).unwrap_err().code,
        "cli_bearer_retired"
    );
    assert_narrow_turnover_waits(&state, &host).await;
    counter.fetch_sub(1, Ordering::SeqCst);
    let (narrow, _pending) = crate::mcp_launch::prepare(
        &state,
        &*host,
        vendor,
        (SID, Some("code_exec")),
        "narrow-credential".into(),
    )
    .await
    .unwrap();
    assert_eq!(rpc(&narrow[0], "ping", Value::Null).await.0, 200);
}
