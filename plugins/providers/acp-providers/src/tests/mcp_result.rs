use std::path::PathBuf;

use super::{InvokeToolRes, mcp_tool_result};
use crate::{AcpVendor, AgyVendor, ClaudeVendor, VibeVendor};

fn result(output: String) -> InvokeToolRes {
    InvokeToolRes {
        ok: true,
        summary: "summary".to_owned(),
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        run_id: None,
        images: Vec::new(),
        exit_code: None,
    }
}

#[test]
fn agy_preserves_small_and_exactly_at_limit_text() {
    let cap = AgyVendor::new(PathBuf::new(), "hook").max_tool_result_bytes();
    assert_eq!(cap, Some(9_000));
    for output in ["small\n🦊".to_owned(), "a".repeat(9_000)] {
        let res = result(output);
        let (reply, _) = mcp_tool_result(&res, cap, None);
        assert_eq!(reply["content"][0]["type"], "text");
        assert_eq!(reply["content"][0]["text"], res.output);
        assert_eq!(reply["isError"], false);
    }
}

#[test]
fn agy_bounds_large_text_and_counts_omitted_bytes() {
    let cap = AgyVendor::new(PathBuf::new(), "hook").max_tool_result_bytes();
    for size in [9_001, 20_000] {
        let res = result(format!("begin{}end", "x".repeat(size - 8)));
        let (reply, _) = mcp_tool_result(&res, cap, None);
        let shown = reply["content"][0]["text"].as_str().unwrap();
        assert!(shown.len() <= 9_000);
        if size == 20_000 {
            assert_eq!(shown.len(), 9_000);
        }
        let (head, rest) = shown.split_once('\n').unwrap();
        let (notice, tail) = rest.split_once('\n').unwrap();
        assert!(head.starts_with("begin") && tail.ends_with("end"));
        let omitted = size - head.len() - tail.len();
        assert!(notice.contains(&format!("{size} bytes total; {omitted} bytes omitted")));
        assert!(notice.contains("Ask for a narrower range or page."));
    }
}

#[test]
fn agy_keeps_utf8_and_prefers_nearby_newlines() {
    let cap = AgyVendor::new(PathBuf::new(), "hook").max_tool_result_bytes();
    let res = result("🦊".repeat(5_000));
    let (reply, _) = mcp_tool_result(&res, cap, None);
    let shown = reply["content"][0]["text"].as_str().unwrap();
    assert!(shown.len() <= 9_000);
    let mut lines = shown.lines();
    let head = lines.next().unwrap();
    assert!(head.starts_with('🦊') && head.chars().all(|c| c == '🦊'));
    assert!(lines.next().unwrap().contains("bytes omitted"));
    let tail = lines.next().unwrap();
    assert!(tail.ends_with('🦊') && tail.chars().all(|c| c == '🦊'));

    let head = format!("start\n{}", "🦊".repeat(1_100));
    let tail = format!("{}\nend", "🐈".repeat(1_100));
    let res = result(format!("{head}\n{}\n{tail}", "x".repeat(10_000)));
    let (reply, _) = mcp_tool_result(&res, cap, None);
    let shown = reply["content"][0]["text"].as_str().unwrap();
    assert!(shown.len() <= 9_000);
    let notice = shown
        .strip_prefix(&head)
        .unwrap()
        .strip_suffix(&tail)
        .unwrap();
    assert!(notice.starts_with("\n[Tool output shortened:"));
    assert!(notice.contains("10002 bytes omitted"));
    assert!(notice.ends_with("]\n"));
}

#[test]
fn agy_caps_fallback_summary_without_changing_error_flag() {
    let cap = AgyVendor::new(PathBuf::new(), "hook").max_tool_result_bytes();
    let mut res = result(String::new());
    res.ok = false;
    res.summary = "message".repeat(2_000);
    let (reply, _) = mcp_tool_result(&res, cap, None);
    assert_eq!(reply["isError"], true);
    let shown = reply["content"][0]["text"].as_str().unwrap();
    assert!(shown.len() <= 9_000 && shown.starts_with("message"));
}

#[test]
fn vibe_and_claude_keep_large_results_unchanged() {
    let res = result("large 🦊\n".repeat(2_000));
    for cap in [
        VibeVendor::new(PathBuf::new()).max_tool_result_bytes(),
        ClaudeVendor::new(PathBuf::new()).max_tool_result_bytes(),
    ] {
        assert_eq!(cap, None);
        let (reply, _) = mcp_tool_result(&res, cap, None);
        assert_eq!(reply["content"][0]["text"], res.output);
        assert_eq!(reply["isError"], false);
    }
}

#[test]
fn agy_preserves_mid_turn_note_beyond_tool_output_cap() {
    let cap = AgyVendor::new(PathBuf::new(), "hook").max_tool_result_bytes();
    let res = result("x".repeat(20_000));
    let note = "\n\n---\n[New Dyna messages received while this tool ran]\n\n[Dyna] From the owner.\n\npivot now";
    let (reply, telemetry_text) = mcp_tool_result(&res, cap, Some(note));
    let shown = reply["content"][0]["text"].as_str().unwrap();
    assert!(shown.ends_with(note));
    assert_eq!(telemetry_text.len(), 9_000);
    assert!(!telemetry_text.contains("pivot now"));
}
