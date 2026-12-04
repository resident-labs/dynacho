use std::path::{Path, PathBuf};

use super::*;
use crate::exec_output::{Capture, SCRATCH, decode as decode_capture};

#[test]
fn decodes_complete_range_with_nonzero_exit_and_separate_streams() {
    let body = capture_body(7, b"one\xff\n", b"two\n");
    let mut resp = HttpResponse {
        status: 206,
        headers: BTreeMap::from([(
            "Content-Range".to_owned(),
            format!("bytes 0-{}/{}", body.len() - 1, body.len()),
        )]),
        body,
    };
    let res = decode_capture(&resp).unwrap();
    assert_eq!(res.exit_code, 7);
    assert_eq!(res.stdout, "one\u{fffd}\n");
    assert_eq!(res.stderr, "two\n");
    resp.headers.insert(
        "Content-Range".to_owned(),
        format!("bytes 0-{}/{}", resp.body.len() - 1, resp.body.len() + 1),
    );
    assert_eq!(
        decode_capture(&resp).err().unwrap().code,
        "incus_exec_invalid_result"
    );
}

#[test]
fn rejects_truncated_and_oversized_frames_and_invalid_status() {
    for body in [
        "0 5 0\nYQ==",
        "0 0 9999999\n",
        "-1 0 0\n",
        "256 0 0\n",
        "0 0 0\ninvalid=",
    ] {
        let resp = HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: body.to_owned(),
        };
        assert_eq!(
            decode_capture(&resp).err().unwrap().code,
            "incus_exec_invalid_result"
        );
    }
}

#[test]
fn guest_wrapper_preserves_results_and_reports_overflow() {
    let first =
        Capture::new("printf '%s' \"one's output\"; printf '%s' stderr >&2; exit 7").unwrap();
    let second = Capture::new("head -c 262144 /dev/zero; head -c 400000 /dev/zero >&2").unwrap();
    assert_ne!(first.result_path, second.result_path);
    let scratch = test_scratch(&first);
    let active = scratch.join("exec-active");
    let expired = scratch.join("exec-expired");
    std::fs::create_dir_all(&active).unwrap();
    std::fs::create_dir_all(&expired).unwrap();
    std::fs::write(active.join("out"), "still running").unwrap();
    std::fs::write(expired.join("result"), "0 0 0\n").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    for path in [&active, &expired.join("result")] {
        std::fs::File::open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
    }
    let result = run_guest_capture(&first, &scratch);
    let overflow = run_guest_capture(&second, &scratch);
    assert!(!expired.exists());
    assert_eq!(
        std::fs::read_to_string(active.join("out")).unwrap(),
        "still running"
    );
    let res = decode_capture(&result).unwrap();
    assert_eq!(res.exit_code, 7);
    assert_eq!(res.stdout, "one's output");
    assert_eq!(res.stderr, "stderr");
    assert!(overflow.body.starts_with("0 262144 262145\n"));
    assert_eq!(
        decode_capture(&overflow).err().unwrap().code,
        "incus_exec_output_too_large",
    );
    std::fs::remove_dir_all(scratch).unwrap();
}

#[test]
fn guest_wrapper_publishes_reserved_child_exits_successfully() {
    for (command, code) in [
        ("exit 125", 125),
        ("exit 126", 126),
        ("/nonexistent-nacho-incus-test-command", 127),
    ] {
        let capture = Capture::new(command).unwrap();
        let scratch = test_scratch(&capture);
        let response = run_guest_capture(&capture, &scratch);
        std::fs::remove_dir_all(scratch).unwrap();
        let res = decode_capture(&response).unwrap();
        assert_eq!(res.exit_code, code);
        if code == 127 {
            assert!(res.stderr.contains(command));
        }
    }
}

fn test_scratch(capture: &Capture) -> PathBuf {
    std::env::temp_dir().join(capture.result_path.split('/').nth_back(1).unwrap())
}

fn run_guest_capture(capture: &Capture, scratch: &Path) -> HttpResponse {
    let scratch = scratch.to_str().unwrap();
    let command = capture.command.replace(SCRATCH, scratch);
    let status = std::process::Command::new("sh")
        .args(["-c", &command])
        .status()
        .unwrap();
    assert!(status.success());
    HttpResponse {
        status: 200,
        headers: BTreeMap::new(),
        body: std::fs::read_to_string(capture.result_path.replace(SCRATCH, scratch)).unwrap(),
    }
}

fn mock_exec_operation(host: &FakeHost, name: &str, wrapper_status: i32) {
    host.set_http_json(
        "POST",
        &format!("/1.0/instances/{name}/exec"),
        202,
        json!({ "type": "async", "operation": "/1.0/operations/op-capture" }),
    );
    host.set_http_json(
        "GET",
        "/1.0/operations/op-capture/wait",
        200,
        json!({
            "type": "sync",
            "metadata": { "err": "", "metadata": { "return": wrapper_status } },
        }),
    );
}

#[tokio::test]
async fn first_workspace_setup_survives_boot_tmp_cleanup() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-boot-tmp-cleanup";
    let name = instance_name_for_session(sid);
    dispatch_ok(&host, &gate, "configure", configure_payload()).await;
    host.mock_new_instance(&name);
    host.set_http_json("POST", "/1.0/instances", 200, json!({ "type": "sync" }));
    mock_exec_operation(&host, &name, 0);
    host.mock_capture(0, "");
    host.set_http_text("GET", "/files?path=/tmp/", 404, "not found");

    let ensured: SandboxEnsureRes = decode(
        dispatch_ok(
            &host,
            &gate,
            METHOD_SANDBOX_ENSURE,
            json!({ "session_id": sid }),
        )
        .await,
    )
    .unwrap();
    assert!(ensured.ready);
    let calls = host.http_calls.lock().unwrap();
    let [lookup, create, identity, exec, wait, result] = calls.as_slice() else {
        panic!("expected one workspace exec and result fetch during first ensure");
    };
    assert_eq!(lookup.url, identity.url);
    assert!(create.url.ends_with("/1.0/instances"));
    assert_eq!(exec.method, "POST");
    assert!(exec.url.ends_with("/exec"));
    assert!(wait.url.contains("/op-capture/wait?"));
    let body: Value = serde_json::from_str(exec.body.as_deref().unwrap()).unwrap();
    let script = body["command"][2].as_str().unwrap();
    let dir = script
        .lines()
        .find_map(|line| line.strip_prefix("dir="))
        .unwrap();
    assert!(dir.starts_with("/var/lib/nacho/incus-exec/exec-"));
    assert_eq!(result.method, "GET");
    assert!(
        result
            .url
            .ends_with(&format!("/1.0/instances/{name}/files?path={dir}/result"))
    );
}

async fn invoke_capture(host: &FakeHost, gate: &Gate, sid: &str) -> Result<Value, HostError> {
    host.http_calls.lock().unwrap().clear();
    api::dispatch(
        host,
        gate,
        SERVICE,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({
            "session_id": sid,
            "tool_name": "run_command",
            "arguments": { "command": "echo once" },
        }),
    )
    .await
}

#[tokio::test]
async fn completed_capture_reports_the_child_status_not_the_wrapper_status() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-child-status";
    let name = setup_running_instance(&host, &gate, sid).await;
    mock_exec_operation(&host, &name, 0);
    for (status, stderr) in [(125, ""), (126, "Permission denied"), (127, "not found")] {
        host.set_http_text(
            "GET",
            CAPTURE_URL,
            200,
            &capture_body(status, b"", stderr.as_bytes()),
        );
        let result: InvokeToolRes =
            decode(invoke_capture(&host, &gate, sid).await.unwrap()).unwrap();
        assert!(!result.ok);
        assert_eq!(result.exit_code, Some(status));
        assert_eq!(result.summary, format!("exit {status}"));
        assert_eq!(result.output, stderr);
    }
}

#[tokio::test]
async fn failed_wrapper_never_reads_a_result_or_replays_exec() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-wrapper-failed";
    let name = setup_running_instance(&host, &gate, sid).await;
    for (status, code) in [
        (125, "incus_exec_capture_failed"),
        (137, "incus_exec_wrapper_failed"),
    ] {
        mock_exec_operation(&host, &name, status);
        let err = invoke_capture(&host, &gate, sid).await.unwrap_err();
        assert_eq!(err.code, code);
        assert!(err.message.contains(&format!("exit {status}")));
        let calls = host.http_calls.lock().unwrap();
        let [post, wait] = calls.as_slice() else {
            panic!("expected only POST exec and GET wait");
        };
        assert_eq!(post.method, "POST");
        assert!(post.url.ends_with("/exec"));
        assert_eq!(wait.method, "GET");
        assert!(wait.url.contains("/op-capture/wait?"));
    }
}

#[tokio::test]
async fn missing_result_after_operation_never_replays_exec() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-vanished-after-exec";
    let name = setup_running_instance(&host, &gate, sid).await;
    mock_exec_operation(&host, &name, 0);
    for (body, known_reason) in [
        (r#"{"type":"error","error":"Instance not found"}"#, true),
        (
            r#"{"type":"error","error":"unexpected internal detail"}"#,
            false,
        ),
    ] {
        host.set_http_text("GET", CAPTURE_URL, 404, body);
        let err = invoke_capture(&host, &gate, sid).await.unwrap_err();
        assert_eq!(err.code, "incus_exec_missing_result");
        assert!(err.message.contains("wrapper reported success"));
        assert!(err.message.contains("HTTP 404"));
        assert_eq!(err.message.contains("Instance not found"), known_reason);
        assert!(!err.message.contains("unexpected internal detail"));
        let calls = host.http_calls.lock().unwrap();
        let [post, wait, result] = calls.as_slice() else {
            panic!("expected only POST exec, GET wait and GET result");
        };
        assert_eq!(post.method, "POST");
        assert!(post.url.ends_with("/exec"));
        assert_eq!(wait.method, "GET");
        assert!(wait.url.contains("/op-capture/wait?"));
        assert_eq!(result.method, "GET");
        assert!(result.url.contains(CAPTURE_URL));
    }
}
