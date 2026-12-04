use super::*;

use nacho_contracts::ui::{ScrollMode, UiNode, UiSurface};

pub(super) async fn feed_rows(host: &FakeHost) -> Vec<UiNode> {
    let value = owner_call(host, "render_ui", json!({ "slot": "dyna_rooms_main" }))
        .await
        .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    let UiNode::Box { children, .. } = surface.root else {
        panic!("main view root is not a box");
    };
    let UiNode::Box {
        children: stage, ..
    } = &children[1]
    else {
        panic!("second child is not the stage");
    };
    let UiNode::Scroll {
        mode,
        children: scrolled,
        ..
    } = &stage[0]
    else {
        panic!("the stage does not start with the feed scroll");
    };
    assert_eq!(*mode, ScrollMode::VirtualizedTail);
    let UiNode::Box { children: rows, .. } = &scrolled[0] else {
        panic!("the feed scroll does not hold a column");
    };
    rows.clone()
}

async fn notice(host: &FakeHost, room_id: &str, text: &str) {
    let _ = link_call(
        host,
        "post_notice",
        json!({"room_id": room_id, "text": text}),
    )
    .await
    .unwrap();
}

async fn head(host: &FakeHost, room_id: &str) -> u64 {
    rooms::read_feed(host, room_id, 0, None)
        .await
        .unwrap()
        .last()
        .unwrap()
        .seq
}

#[tokio::test]
async fn the_feed_scroll_holds_one_row_per_notice_and_no_sessions_tree() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    host.set_selection(Some(room_id.as_str()), None);
    notice(&host, room_id, "zero").await;
    let before = feed_rows(&host).await.len();
    for text in ["one", "two", "three"] {
        notice(&host, room_id, text).await;
    }
    let rows = feed_rows(&host).await;
    assert_eq!(rows.len(), before + 3);
    let info = "\"icon\":\"info\"";
    assert!(rows[before..].iter().all(|row| {
        let json = serde_json::to_string(row).unwrap();
        json.contains("\"type\":\"collapsible\"") && json.contains(info)
    }));
    assert!(
        !serde_json::to_string(&rows)
            .unwrap()
            .contains("ui.select_session")
    );
}

#[tokio::test]
async fn the_feed_window_moves_in_steps_and_a_post_only_appends() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    host.set_selection(Some(room_id.as_str()), None);
    for n in 0..120 {
        notice(&host, room_id, &format!("post-{n:03}")).await;
    }
    while head(&host, room_id).await.saturating_sub(49) % 50 == 0 {
        notice(&host, room_id, "filler").await;
    }
    let first_head = head(&host, room_id).await;
    let tail = first_head.saturating_sub(50) / 50 * 50;
    assert_eq!(tail % 50, 0);
    let rows = feed_rows(&host).await;
    assert_eq!(rows.len() as u64, first_head - tail);
    assert!(rows.len() >= 50 && rows.len() < 100);
    let entries = rooms::read_feed(&host, room_id, tail, Some(1))
        .await
        .unwrap();
    let first_text = entries[0].post.text.clone();
    assert!(
        serde_json::to_string(&rows[0])
            .unwrap()
            .contains(&first_text)
    );

    notice(&host, room_id, "one more").await;
    let next = feed_rows(&host).await;
    assert_eq!(next.len(), rows.len() + 1);
    assert_eq!(next[..rows.len()], rows[..]);
}

#[tokio::test]
async fn a_long_feed_without_a_stored_head_shows_the_newest_post() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    host.set_selection(Some(room_id.as_str()), None);
    for n in 1..=1001 {
        notice(&host, room_id, &format!("headless-post-{n:04}")).await;
    }
    let key = format!("feed_head:{room_id}");
    host.kernel_call(
        services::STORAGE,
        "kv_delete",
        json!({"namespace": "dyna_rooms_index", "key": key}),
    )
    .await
    .unwrap();
    assert!(host.rooms_kv_get("dyna_rooms_index", &key).await.is_none());

    let rows = feed_rows(&host).await;
    let last = serde_json::to_string(rows.last().unwrap()).unwrap();
    assert!(last.contains("headless-post-1001"), "last row: {last}");
    assert!(rows.len() <= 100);
    assert!(host.rooms_kv_get("dyna_rooms_index", &key).await.is_none());

    host.rooms_kv_put("dyna_rooms_index", &key, json!(50)).await;
    assert_eq!(feed_rows(&host).await, rows);
}

pub(super) struct RecordingStorage {
    pub(super) inner: SqliteStoragePlugin,
    pub(super) reads: Option<Arc<Mutex<Vec<u64>>>>,
}

impl PluginInstance for RecordingStorage {
    fn describe(&self) -> Manifest {
        self.inner.describe()
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        self.inner.mount(ctx, config)
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if method == "log_read"
                && let Some(reads) = &self.reads
            {
                let req: nacho_contracts::storage::LogReadReq = input.parse_json()?;
                if req.stream.ends_with(".feed") {
                    reads.lock().unwrap().push(req.after_seq);
                }
            }
            self.inner.invoke_service(service, method, input).await
        })
    }
}

#[tokio::test]
async fn enough_recent_notices_do_not_scan_the_old_dm_prefix() {
    let reads = Arc::new(Mutex::new(Vec::new()));
    let host = FakeHost {
        feed_reads: Some(Arc::clone(&reads)),
        ..FakeHost::default()
    };
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let session_id = &created.root_session.id;
    host.set_selection(Some(room_id), None);
    for n in 1..=10_000 {
        host.kernel_call(
            services::STORAGE,
            "log_append",
            json!({
                "stream": format!("dyna.room.{room_id}.feed"),
                "data": {
                    "id": format!("evt_dm_{n}"), "seq": 0, "from": {"kind": "owner"},
                    "surface": "dm", "created_at_ms": 0,
                    "post": {"text": "old dm", "home": {"kind": "dm", "session": session_id}}
                }
            }),
        )
        .await
        .unwrap();
    }
    for n in 1..=60 {
        notice(&host, room_id, &format!("public-notice-{n:02}")).await;
    }
    reads.lock().unwrap().clear();

    let rows = feed_rows(&host).await;
    assert_eq!(rows.len(), 60);
    for (i, row) in rows.iter().enumerate() {
        assert!(
            serde_json::to_string(row)
                .unwrap()
                .contains(&format!("public-notice-{:02}", i + 1))
        );
    }
    let reads = reads.lock().unwrap();
    assert!(!reads.is_empty());
    assert!(
        reads.iter().all(|&after| after >= 9960),
        "read into old DM prefix: {:?}",
        reads.iter().min()
    );
}
