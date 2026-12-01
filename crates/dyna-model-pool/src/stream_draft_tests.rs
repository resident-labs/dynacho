use std::sync::Arc;
use std::time::Duration;

use nacho_contracts::topics;
use serde_json::json;

use crate::context_cell::ContextCell;
use crate::stream_draft::{STREAM_NS, StreamDraft};
use crate::test_support::{KernelLog, capture_context, mount_kernel, stream_puts, stream_updates};

#[tokio::test]
async fn draft_writes_the_first_delta_at_once_then_throttles_until_finish() {
    let log = Arc::new(KernelLog::default());
    let kernel = mount_kernel(&log).await;
    let cell = capture_context(&kernel).await;
    let mut draft = StreamDraft::new(&cell, Some("sess-1")).with_interval(Duration::from_secs(600));

    draft.push("Hel");
    draft.tick().await;
    draft.push("lo ");
    draft.tick().await;
    draft.push("world");
    draft.tick().await;
    assert_eq!(draft.text(), "Hello world");
    assert_eq!(stream_puts(&log).len(), 1);
    draft.finish().await;
    draft.finish().await;

    let puts = stream_puts(&log);
    assert_eq!(puts.len(), 2);
    assert_eq!(puts[0].0, STREAM_NS);
    assert_eq!(puts[0].1, "sess-1");
    assert_eq!(puts[0].2, json!("Hel"));
    assert_eq!(puts[1].2, json!("Hello world"));

    let deltas = log.events_on(topics::AGENT_DELTA);
    assert_eq!(deltas.len(), 2);
    assert_eq!(
        deltas[0],
        json!({ "session_id": "sess-1", "delta": "Hel", "text": "Hel" })
    );
    assert_eq!(
        deltas[1],
        json!({ "session_id": "sess-1", "delta": "lo world", "text": "Hello world" })
    );
    let updates = stream_updates(&log);
    assert_eq!(updates.len(), 2);
    assert_eq!(
        updates[0],
        json!({ "kind": "stream", "session_id": "sess-1" })
    );
}

#[tokio::test]
async fn draft_without_interval_writes_every_non_empty_tick() {
    let log = Arc::new(KernelLog::default());
    let kernel = mount_kernel(&log).await;
    let cell = capture_context(&kernel).await;
    let mut draft = StreamDraft::new(&cell, Some("sess-2")).with_interval(Duration::ZERO);

    draft.tick().await;
    draft.push("a");
    draft.tick().await;
    draft.tick().await;
    draft.push("");
    draft.tick().await;
    draft.push("b");
    draft.tick().await;
    draft.finish().await;

    let puts = stream_puts(&log);
    let texts: Vec<&serde_json::Value> = puts.iter().map(|(_, _, value)| value).collect();
    assert_eq!(texts, [&json!("a"), &json!("ab")]);
}

#[tokio::test]
async fn draft_without_session_or_mounted_context_writes_nothing() {
    let log = Arc::new(KernelLog::default());
    let kernel = mount_kernel(&log).await;
    let cell = capture_context(&kernel).await;

    let mut anonymous = StreamDraft::new(&cell, Some("  ")).with_interval(Duration::ZERO);
    anonymous.push("x");
    anonymous.tick().await;
    anonymous.finish().await;
    assert_eq!(anonymous.text(), "");

    let mut orphan =
        StreamDraft::new(&ContextCell::new(), Some("sess-3")).with_interval(Duration::ZERO);
    orphan.push("y");
    orphan.tick().await;
    orphan.finish().await;
    assert_eq!(orphan.text(), "y");
    assert!(log.is_empty());
}
