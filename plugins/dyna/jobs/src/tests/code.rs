use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;

use crate::host::Host;
use crate::state::JobsState;
use crate::tests::mock_host::{MockHost, rig, tool};

mod declaration;

fn decoded_source(script: &str) -> String {
    let encoded = script
        .split("printf %s ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    String::from_utf8(STANDARD.decode(encoded).unwrap()).unwrap()
}

#[tokio::test]
async fn sandbox_codemode_launches_node_with_workspace_helpers_and_backgrounds_as_a_job() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    let code = "return run_command('sleep 90; echo done').stdout;";
    let start = host.now_ms();
    let res = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": code, "description": "wait for work" }),
    )
    .await;
    assert!(res.ok);
    assert_eq!(host.now_ms() - start, 30_000);
    let id = &host.started()[0];
    assert_eq!(host.row(id)["background"], true);
    assert_eq!(host.row(id)["command"], code);
    let shell = decoded_source(&host.shells()[0]);
    assert!(shell.contains("exec node \"$d/code.cjs\""));
    assert_eq!(decoded_source(&shell), sandbox_codemode::node_source(code));
}

#[tokio::test]
async fn boxed_tools_issue_only_a_digest_and_revoke_after_background_completion() {
    const BEARER: &str = "fixture-box-owned-bearer-not-on-host";
    const DIGEST: &str = "88819dbdd5e43328613dc2a761b24d3c944b63e67b83f3d6240475fd551bdd71";
    let (state, host) = rig();
    host.set_sandbox("box-a");
    host.set_boxed_tools_digest(DIGEST);
    let code = "return (await tools.history({ action: 'list' })).output;";
    let response = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": code, "description": "read history" }),
    )
    .await;
    let id = &host.started()[0];
    let row = host.row(id);
    assert_eq!(row["command"], code);
    assert_eq!(row["background"], true);
    assert_eq!(row["kind"], "boxed_script");
    assert_eq!(host.boxed_tools_calls()[0].0, "issue_boxed_run");
    assert_eq!(host.boxed_tools_calls()[0].1["bearer_sha256"], DIGEST);
    assert_eq!(host.boxed_tools_calls()[0].1["session_id"], "s1");
    assert_eq!(&host.boxed_tools_calls()[0].1["run_id"], id.as_str());
    assert_eq!(
        host.boxed_tools_calls()[0].1["excluded_tools"],
        json!(["code_exec", "run_command"])
    );
    let shells = host.shells();
    let script = decoded_source(&shells[1]);
    assert!(script.starts_with("export DYNA_BOXED_TOOLS_URL="));
    assert!(script.contains(" DYNA_BOXED_TOOLS_SOCKET='tools-aaaaaaaaaaaa.sock';"));
    assert_eq!(
        decoded_source(&script),
        sandbox_codemode::node_source_with_tools(code)
    );

    host.finish_job(id, 0, "history result");
    crate::poll::poll(host.as_ref(), id).await.unwrap();
    assert_eq!(
        host.boxed_tools_calls()[1],
        (
            "revoke_boxed_run".into(),
            json!({ "session_id": "s1", "run_id": id })
        )
    );
    assert_eq!(host.notices().len(), 1);
    let evidence = json!({
        "row": host.row(id), "shells": shells, "script": script, "reply": response,
        "activity": host.activity_calls(), "notices": host.notices(),
    })
    .to_string();
    assert!(!evidence.contains(BEARER));
    assert!(!evidence.contains(DIGEST));
}

#[tokio::test]
async fn malformed_credential_bootstrap_output_is_never_reflected() {
    const RAW: &str = "fixture-response-that-must-not-be-logged";
    let (state, host) = rig();
    host.set_sandbox("box-a");
    host.set_boxed_tools_digest(RAW);
    let error = crate::code::invoke(&state, host.as_ref(), "s1", json!({ "code": "return 1" }))
        .await
        .unwrap_err();
    assert_eq!(error.code, "boxed_tools_bootstrap");
    assert!(!error.message.contains(RAW));
    assert!(host.started().is_empty());
    assert!(
        host.boxed_tools_calls()
            .iter()
            .all(|(method, _)| method != "issue_boxed_run")
    );
}

async fn interrupt_boxed_launch(
    state: &JobsState,
    host: &std::sync::Arc<MockHost>,
    step: &'static str,
) -> String {
    let pause = host.pause_next(step);
    let run = tool(
        (state, host),
        "s1",
        "code_exec",
        json!({"code": "return 1"}),
    );
    let message = async {
        pause.entered.notified().await;
        host.set_interrupt("Your parent root");
    };
    let (result, ()) = tokio::join!(run, message);
    assert!(
        result
            .output
            .contains("Your parent root sent you a message")
    );
    let jobs = crate::store::session_jobs(host.as_ref(), "s1")
        .await
        .unwrap();
    let id = jobs[0].id.clone();
    assert!(host.row(&id)["dir"].is_null());
    assert!(host.row(&id)["launch"].is_object());
    assert!(host.started().is_empty());
    id
}

#[tokio::test(start_paused = true)]
async fn an_interrupted_boxed_launch_resumes_once_with_fresh_credentials_and_admitted_policy() {
    for (step, policy, expected) in [
        (
            "server.listen(",
            &["post", "github_*"][..],
            json!(["code_exec", "run_command", "post", "github_*"]),
        ),
        (
            "issue_boxed_run",
            &[][..],
            json!(["code_exec", "run_command"]),
        ),
    ] {
        let (state, host) = rig();
        host.set_sandbox("box-a");
        host.set_boxed_tools_digest(&"0".repeat(64));
        host.set_boxed_tool_exclusions(policy);
        let id = interrupt_boxed_launch(&state, &host, step).await;
        let before = host.boxed_tools_calls();
        assert_eq!(before.last().unwrap().0, "revoke_boxed_run");
        assert_eq!(before.len(), if step == "issue_boxed_run" { 2 } else { 1 });
        assert_eq!(
            host.row(&id)["launch"]["boxed_tool_exclusions"],
            json!(policy)
        );
        host.set_boxed_tool_exclusions(&["history"]);
        host.set_boxed_tools_digest(&"1".repeat(64));
        crate::poll::poll(host.as_ref(), &id).await.unwrap();
        assert_eq!(host.started(), std::slice::from_ref(&id));
        assert!(host.row(&id)["launch"].is_null());
        let calls = host.boxed_tools_calls();
        let issued = &calls[before.len()];
        assert_eq!(issued.0, "issue_boxed_run");
        assert_eq!(issued.1["bearer_sha256"], "1".repeat(64));
        assert_eq!(issued.1["excluded_tools"], expected);
        assert!(host.kills().is_empty());
        host.finish_job(&id, 0, "finished");
        crate::poll::poll(host.as_ref(), &id).await.unwrap();
        crate::poll::poll(host.as_ref(), &id).await.unwrap();
        assert_eq!(host.notices().len(), 1);
        assert_eq!(host.started(), std::slice::from_ref(&id));
    }
}

#[tokio::test(start_paused = true)]
async fn pending_message_during_boxed_policy_lookup_still_interrupts_launch() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    host.set_boxed_tools_digest(&"0".repeat(64));
    let started = host.now_ms();
    let lookup = host.pause_next("boxed_tool_exclusions");
    let (result, ()) = tokio::join!(
        tool(
            (&state, &host),
            "s1",
            "code_exec",
            json!({"code": "return 1"})
        ),
        async {
            lookup.entered.notified().await;
            assert_eq!(host.row_count(), 0);
            host.set_interrupt("Your parent root");
            host.advance(1);
            lookup.resume.notify_one();
        },
    );
    assert!(
        result
            .output
            .contains("Your parent root sent you a message")
    );
    assert_eq!(host.interrupt_calls()[0]["since_ms"], started);
    assert!(host.shells().is_empty());
}

#[tokio::test(start_paused = true)]
async fn legacy_boxed_launch_without_saved_policy_fails_without_issuing() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    host.set_boxed_tools_digest(&"0".repeat(64));
    let id = interrupt_boxed_launch(&state, &host, "server.listen(").await;
    let mut row = host.row(&id);
    assert_eq!(
        row["launch"]
            .as_object_mut()
            .unwrap()
            .remove("boxed_tool_exclusions"),
        Some(json!([]))
    );
    host.put_row(&id, row);
    let shells = host.shells();
    for _ in 0..2 {
        crate::poll::poll(host.as_ref(), &id).await.unwrap();
    }
    assert_eq!(host.row(&id)["state"], "failed");
    assert!(host.started().is_empty());
    assert_eq!(host.shells(), shells);
    assert!(
        host.boxed_tools_calls()
            .iter()
            .all(|(method, _)| method != "issue_boxed_run")
    );
    assert!(
        host.notices()[0]["text"]
            .as_str()
            .unwrap()
            .contains("without its original tool restrictions")
    );
}

#[tokio::test(start_paused = true)]
async fn a_losing_resumed_boxed_attempt_cannot_revoke_or_fail_the_winner() {
    for invalid_loser in [false, true] {
        let (state, host) = rig();
        host.set_sandbox("box-a");
        host.set_boxed_tools_digest(&"0".repeat(64));
        let pause = host.pause_next("server.listen(");
        let (result, ()) = tokio::join!(
            tool(
                (&state, &host),
                "s1",
                "code_exec",
                json!({"code": "return 1"})
            ),
            async {
                pause.entered.notified().await;
                host.set_interrupt("Your parent root");
            }
        );
        assert!(result.ok);
        let jobs = crate::store::session_jobs(host.as_ref(), "s1")
            .await
            .unwrap();
        let id = &jobs[0].id;
        let loser = host.pause_next("server.listen(");
        let (slow, ()) = tokio::join!(crate::poll::poll(host.as_ref(), id), async {
            loser.entered.notified().await;
            crate::poll::poll(host.as_ref(), id).await.unwrap();
            if invalid_loser {
                host.set_boxed_tools_digest("malformed");
            }
            loser.resume.notify_one();
        });
        slow.unwrap();
        assert_eq!(host.started(), std::slice::from_ref(id));
        assert_eq!(host.row(id)["state"], "running");
        assert!(host.row(id)["error"].is_null());
        let calls = host.boxed_tools_calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "revoke_boxed_run");
        assert_eq!(calls[1].0, "issue_boxed_run");
        assert!(host.kills().is_empty());
    }
}

#[tokio::test]
async fn ambiguous_boxed_launch_is_not_retried_or_revoked_before_completion() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    host.set_boxed_tools_digest(&"0".repeat(64));
    host.lose_sandbox_launch_reply();
    let result = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({"code": "return 1"}),
    )
    .await;
    assert!(result.output.contains("launching in the background"));
    let ids = host.started();
    assert_eq!(ids.len(), 1);
    let id = &ids[0];
    assert!(host.row(id)["dir"].is_string());
    assert_eq!(host.boxed_tools_calls().len(), 1);
    host.finish_job(id, 0, "finished");
    crate::poll::poll(host.as_ref(), id).await.unwrap();
    assert_eq!(host.started(), ids);
    assert_eq!(host.boxed_tools_calls()[1].0, "revoke_boxed_run");
}

#[tokio::test]
async fn failed_boxed_script_revokes_its_grant() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    host.set_boxed_tools_digest(&"0".repeat(64));
    host.finish_on_start(1, "SyntaxError");
    let result = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({"code": "return ("}),
    )
    .await;
    assert_eq!(result.exit_code, Some(1));
    assert_eq!(result.output, "SyntaxError");
    assert_eq!(host.sandbox_calls().len(), 2);
    let id = &host.started()[0];
    assert_eq!(host.row(id)["state"], "failed");
    assert_eq!(host.boxed_tools_calls()[1].0, "revoke_boxed_run");
}

#[tokio::test]
async fn host_fallback_never_receives_a_boxed_tools_grant() {
    let (state, host) = rig();
    host.set_sandbox("host");
    host.set_boxed_tools_digest(&"0".repeat(64));
    let error = crate::code::invoke(&state, host.as_ref(), "s1", json!({ "code": "return 1" }))
        .await
        .unwrap_err();
    assert_eq!(error.code, "boxed_tools_need_box");
    assert!(host.shells().is_empty());
    assert!(
        host.boxed_tools_calls()
            .iter()
            .all(|(method, _)| method != "issue_boxed_run")
    );
}

#[tokio::test]
async fn sandbox_invocation_accepts_explicit_languages_and_legacy_aliases() {
    for (language, code) in [
        ("js", "return 1;"),
        ("javascript", "return 1;"),
        ("sh", "echo ok"),
        ("shell", "echo ok"),
        ("bash", "echo ok"),
    ] {
        let (state, host) = rig();
        host.set_sandbox("box-a");
        host.finish_on_start(0, "ok");
        let res = tool(
            (&state, &host),
            "s1",
            "code_exec",
            json!({"code": code, "language": language}),
        )
        .await;
        assert!(res.ok, "{language}: {}", res.output);
        let script = decoded_source(&host.shells()[0]);
        if matches!(language, "js" | "javascript") {
            assert_eq!(decoded_source(&script), sandbox_codemode::node_source(code));
        } else {
            assert_eq!(script, code);
        }
    }
}

#[tokio::test]
async fn unbound_and_local_code_exec_fail_closed_without_host_codemode() {
    for binding in [None, Some(""), Some("local")] {
        let (state, host) = rig();
        match binding {
            Some(id) => host.set_sandbox(id),
            None => host.clear_sandbox(),
        }
        let res = tool(
            (&state, &host),
            "s1",
            "code_exec",
            json!({ "code": "return 1;", "description": "no sandbox", "language": "js" }),
        )
        .await;
        assert!(!res.ok, "{binding:?}");
        assert_eq!(res.summary, "error [sandbox_required]");
        assert_eq!(res.backend_used, None);
        assert!(host.started().is_empty());
        assert!(host.sandbox_calls().is_empty());
        assert!(host.forbidden_local_calls().is_empty());
        let jobs = crate::store::session_jobs(host.as_ref(), "s1")
            .await
            .unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].state, crate::store::JobState::Failed);
        assert_eq!(jobs[0].cause.as_deref(), Some("launch"));
        assert!(jobs[0].dir.is_none());
    }
}

#[tokio::test]
async fn code_exec_definition_requires_language_omits_unsupported_backends_and_keeps_js_default() {
    let def = crate::code::definition();
    assert_eq!(
        def.parameters["required"],
        json!(["code", "description", "language"])
    );
    assert_eq!(
        def.parameters["properties"]["language"]["enum"],
        json!(["js", "sh"])
    );
    assert_eq!(
        def.parameters["properties"]["backend"]["enum"],
        json!(["auto", "container"])
    );
    assert!(!def.description.contains("bounded code interpreter"));

    let (state, host) = rig();
    host.finish_on_start(0, "42");
    let res = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "return 42;", "description": "default js" }),
    )
    .await;
    assert!(res.ok);
    let script = decoded_source(&host.shells()[0]);
    assert!(script.contains("exec node \"$d/code.cjs\""));

    for backend in ["isolate", "local_wasm"] {
        let rejected = tool(
            (&state, &host),
            "s1",
            "code_exec",
            json!({ "code": "return 1;", "description": "bad backend", "language": "js", "backend": backend }),
        )
        .await;
        assert!(!rejected.ok, "{backend}");
        assert_eq!(rejected.summary, "error [sandbox_jobs_unavailable]");
    }
}
