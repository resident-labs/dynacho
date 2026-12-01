use serde_json::{Value, json};

use crate::format::{
    DataDelivery, RunReplyInput, SecretMasker, check_step_result_size, decide_data_delivery,
    extract_json_value, format_run_reply, mask_status_lines, mask_step_output, mask_step_summary,
    normalize_lane, normalize_status_line, step_display_name, truncate_raw_text,
    truncate_step_detail, unwrap_structured_output_result,
};
use crate::models::{
    MAX_INLINE_DATA_BYTES, MAX_LANE_RUNES, MAX_STATUS_LINE_RUNES, MAX_STEP_DETAIL_BYTES,
    MAX_STEP_RESULT_BYTES, StatusLine, StepKind, StepState, StepUsage, WorkflowState,
    WorkflowStepRecord,
};

struct RedactSecret;

impl SecretMasker for RedactSecret {
    fn mask(&self, text: &str) -> String {
        text.replace("SECRET", "[REDACTED]")
    }
}

fn require_count_number(value: &Value) -> Result<(), String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "expected object".to_owned())?;
    let count = obj
        .get("count")
        .ok_or_else(|| "missing property count".to_owned())?;
    if !count.is_number() {
        return Err("want number".to_owned());
    }
    Ok(())
}

#[test]
fn normalizes_status_line_lane_and_step_name() {
    assert_eq!(normalize_status_line("  hello \n\t world  "), "hello world");
    let exact = "a".repeat(MAX_STATUS_LINE_RUNES);
    assert_eq!(normalize_status_line(&exact), exact);
    let over = "a".repeat(MAX_STATUS_LINE_RUNES + 5);
    let clipped = normalize_status_line(&over);
    assert_eq!(clipped.chars().count(), MAX_STATUS_LINE_RUNES);
    assert!(clipped.ends_with('…'));

    let long_lane = format!("  {}  ", "x".repeat(MAX_LANE_RUNES + 10));
    assert_eq!(normalize_lane(&long_lane).chars().count(), MAX_LANE_RUNES);

    assert_eq!(
        step_display_name(StepKind::Agent, "my-step", "ignored"),
        "my-step"
    );
    assert_eq!(
        step_display_name(StepKind::Command, "", "  echo hi\necho bye"),
        "run: echo hi"
    );
}

#[test]
fn truncates_utf8_without_splitting_multibyte_rune() {
    let raw = format!("{}érest", "x".repeat(MAX_STEP_RESULT_BYTES - 1));
    let truncated = truncate_raw_text(&raw);
    assert_eq!(truncated.len(), MAX_STEP_RESULT_BYTES - 1);

    let detail = format!("{}érest", "d".repeat(MAX_STEP_DETAIL_BYTES - 1));
    assert_eq!(truncate_step_detail(&detail).len(), MAX_STEP_DETAIL_BYTES - 1);

    assert!(check_step_result_size(MAX_STEP_RESULT_BYTES).is_ok());
    assert!(check_step_result_size(MAX_STEP_RESULT_BYTES + 1).is_err());
}

#[test]
fn inline_vs_attachment_threshold_and_subscription_suppression() {
    let at_limit = "a".repeat(MAX_INLINE_DATA_BYTES);
    assert!(matches!(
        decide_data_delivery(&at_limit, "result.json"),
        DataDelivery::Inline(_)
    ));
    let over_limit = "a".repeat(MAX_INLINE_DATA_BYTES + 1);
    assert!(matches!(
        decide_data_delivery(&over_limit, "result.json"),
        DataDelivery::Attachment { .. }
    ));

    let suppressed = format_run_reply(&RunReplyInput {
        run_name: "svc",
        state: WorkflowState::Done,
        is_subscription: true,
        final_text: "",
        data_json: Some("null"),
        error: "",
        failed_count: 0,
        failed_steps: &[],
    });
    assert!(suppressed.suppressed);
}

#[test]
fn formats_done_failed_and_stopped_run_replies() {
    let manual_done = format_run_reply(&RunReplyInput {
        run_name: "sweep",
        state: WorkflowState::Done,
        is_subscription: false,
        final_text: "",
        data_json: Some(r#"{"ok":true}"#),
        error: "",
        failed_count: 2,
        failed_steps: &["s1".to_owned(), "s2".to_owned()],
    });
    assert!(!manual_done.suppressed);
    assert_eq!(
        manual_done.text,
        "Workflow sweep finished.\n\nFailed steps (2): s1, s2"
    );
    assert!(matches!(manual_done.data, Some(DataDelivery::Inline(_))));

    let failed = format_run_reply(&RunReplyInput {
        run_name: "sweep",
        state: WorkflowState::Failed,
        is_subscription: false,
        final_text: "",
        data_json: Some(r#"{"ignored":true}"#),
        error: "boom",
        failed_count: 1,
        failed_steps: &["a".to_owned()],
    });
    assert_eq!(failed.error, "workflow sweep: boom\n\nFailed steps (1): a");
    assert!(failed.data.is_none());

    let stopped = format_run_reply(&RunReplyInput {
        run_name: "sweep",
        state: WorkflowState::Stopped,
        is_subscription: false,
        final_text: "",
        data_json: None,
        error: "",
        failed_count: 0,
        failed_steps: &[],
    });
    assert_eq!(stopped.text, "Workflow sweep stopped.");
}

#[test]
fn secret_masker_redacts_step_and_status_fields() {
    let masker = RedactSecret;
    let mut step = WorkflowStepRecord {
        key: "k1".to_owned(),
        parent: String::new(),
        kind: StepKind::Command,
        name: "run: echo SECRET".to_owned(),
        phase: String::new(),
        lane: String::new(),
        profile: String::new(),
        detail: String::new(),
        version: 1,
        state: StepState::Failed,
        worker_session_id: String::new(),
        result: String::new(),
        reason: "failed with SECRET".to_owned(),
        raw_text: String::new(),
        tool_calls: 0,
        usage: StepUsage::default(),
        started_at_ms: 0,
        ended_at_ms: None,
        last_activity_ms: None,
    };
    mask_step_summary(&mut step, &masker);
    assert_eq!(step.name, "run: echo [REDACTED]");
    assert_eq!(step.reason, "failed with [REDACTED]");

    let (d, r, raw) = mask_step_output("SECRET", "res SECRET", "raw SECRET", &masker);
    assert_eq!(d, "[REDACTED]");
    assert_eq!(r, "res [REDACTED]");
    assert_eq!(raw, "raw [REDACTED]");

    let masked = mask_status_lines(
        &[StatusLine {
            text: "token=SECRET".to_owned(),
            at_ms: 10,
        }],
        &masker,
    );
    assert_eq!(masked[0].text, "token=[REDACTED]");
}

#[test]
fn extracts_json_from_bare_fenced_and_prose_outputs() {
    let cases = [
        (r#"{"count": 3}"#, 3),
        ("\n {\"count\": 4}\n", 4),
        ("Summary:\n```json\n{\"count\": 5}\n```\nDone.", 5),
        ("```\n{\"count\": 1}\n```\n```\n{\"count\": 6}\n```", 6),
        ("```sh\ngo test ./...\n```\n{\"count\": 7}", 7),
        ("```json\n{\"count\": 8}\n```\n```sh\ngo test ./...\n```", 8),
        (r#"Fixed 24" monitor bug: {"count": 9}"#, 9),
        (r#"Result: {"count": 10} on 24" monitor."#, 10),
        ("Result: {\"count\": 11}\nSee [docs](https://x) and {p}.", 11),
        ("Done.\r\n```json\r\n{\"count\": 12}\r\n```\r\n", 12),
    ];
    for (text, want) in cases {
        let got = extract_json_value(text, require_count_number).expect("extract");
        assert_eq!(got["count"], json!(want), "case: {text}");
    }
}

#[test]
fn rejects_invalid_adversarial_and_oversized_json_outputs() {
    let bad_cases = [
        ("Done.", "not JSON"),
        ("Here: {count: 3}", "not JSON"),
        (r#"Here: {"count": "many"}"#, "want number"),
        (r#"Result: {"outer": {"count": 1}}"#, "missing property"),
    ];
    for (text, expected_err) in bad_cases {
        let err = extract_json_value(text, require_count_number).unwrap_err();
        assert!(err.contains(expected_err), "got {err} for {text}");
    }

    let adversarial = format!(r#"{{"{}"#, "}".repeat(100_000));
    let err = extract_json_value(&adversarial, require_count_number).unwrap_err();
    assert!(err.contains("not JSON"));

    let head = r#"{"count":1,"pad":""#;
    let tail = r#""}"#;
    let over = format!(
        "{head}{}{tail}",
        "x".repeat(MAX_STEP_RESULT_BYTES + 1 - head.len() - tail.len())
    );
    let err = extract_json_value(&over, require_count_number).unwrap_err();
    assert!(err.contains("over the limit"));
}

#[test]
fn unwraps_string_encoded_json_but_preserves_string_schemas() {
    let encoded_obj = json!(r#"{"count": 42}"#);
    let unwrapped = unwrap_structured_output_result(&encoded_obj, require_count_number)
        .expect("unwrap string-encoded object");
    assert_eq!(unwrapped, json!({"count": 42}));

    let string_schema = |v: &Value| {
        if v.is_string() {
            Ok(())
        } else {
            Err("want string".to_owned())
        }
    };
    let kept = unwrap_structured_output_result(&encoded_obj, string_schema).expect("keep string");
    assert_eq!(kept, encoded_obj);
}
