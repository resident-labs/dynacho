use super::*;
use crate::exec_output::{Capture, decode as decode_capture};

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
    let res = decode_capture(&resp, 7).unwrap();
    assert_eq!(res.exit_code, 7);
    assert_eq!(res.stdout, "one\u{fffd}\n");
    assert_eq!(res.stderr, "two\n");
    resp.headers.insert(
        "Content-Range".to_owned(),
        format!("bytes 0-{}/{}", resp.body.len() - 1, resp.body.len() + 1),
    );
    assert_eq!(
        decode_capture(&resp, 7).err().unwrap().code,
        "incus_exec_invalid_result"
    );
}

#[test]
fn rejects_truncated_and_oversized_frames_and_mismatched_status() {
    for body in ["0 5 0\nYQ==", "0 0 9999999\n", "7 0 0\n", "0 0 0\ninvalid="] {
        let resp = HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: body.to_owned(),
        };
        assert_eq!(
            decode_capture(&resp, 0).err().unwrap().code,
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
    let scratch = std::env::temp_dir().join(first.result_path.split('/').nth_back(1).unwrap());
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
    let run = |capture: &Capture| {
        let command = capture
            .command
            .replace("/tmp/.nacho-incus-exec", scratch.to_str().unwrap());
        std::process::Command::new("sh")
            .args(["-c", &command])
            .status()
            .unwrap()
    };
    assert_eq!(run(&first).code(), Some(7));
    assert!(run(&second).success());
    assert!(!expired.exists());
    assert_eq!(
        std::fs::read_to_string(active.join("out")).unwrap(),
        "still running"
    );
    let read = |capture: &Capture| HttpResponse {
        status: 200,
        headers: BTreeMap::new(),
        body: std::fs::read_to_string(
            capture
                .result_path
                .replace("/tmp/.nacho-incus-exec", scratch.to_str().unwrap()),
        )
        .unwrap(),
    };
    let res = decode_capture(&read(&first), 7).unwrap();
    assert_eq!(res.stdout, "one's output");
    assert_eq!(res.stderr, "stderr");
    let overflow = read(&second);
    assert!(overflow.body.starts_with("0 262144 262145\n"));
    assert_eq!(
        decode_capture(&overflow, 0).err().unwrap().code,
        "incus_exec_output_too_large",
    );
    std::fs::remove_dir_all(scratch).unwrap();
}

#[tokio::test]
async fn missing_result_after_operation_never_replays_exec() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-vanished-after-exec";
    let name = setup_running_instance(&host, &gate, sid).await;
    dispatch_ok(
        &host,
        &gate,
        METHOD_SANDBOX_ENSURE,
        json!({ "session_id": sid }),
    )
    .await;
    host.set_http_json(
        "POST",
        &format!("/1.0/instances/{name}/exec"),
        200,
        json!({ "type": "sync", "metadata": { "return": 0 } }),
    );
    host.set_http_text("GET", CAPTURE_URL, 404, r#"{"error":"Instance not found"}"#);
    host.http_calls.lock().unwrap().clear();

    let err = api::dispatch(
        &host,
        &gate,
        SERVICE,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({
            "session_id": sid,
            "tool_name": "run_command",
            "arguments": { "command": "echo once" },
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "incus_exec_missing_result");
    let calls = host.http_calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].url.ends_with("/exec"));
    assert!(calls[1].url.contains(CAPTURE_URL));
}
