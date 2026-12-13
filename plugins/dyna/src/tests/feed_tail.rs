use dyna_room::api::{MAX_FEED_TAIL_LIMIT, ReadFeedTailRes};
use dyna_room::types::{Conversation, PostCreated};

use super::*;

async fn tail_call<H: Host>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    limit: usize,
    feed_only: bool,
) -> Result<ReadFeedTailRes, HostError> {
    let meta = CallMeta {
        service: SERVICE,
        method: "read_feed_tail",
    };
    let input = json!({
        "room_id": room_id,
        "limit": limit,
        "feed_only": feed_only,
    });
    decode(api::dispatch(state, host, meta, input).await?)
}

fn raw_entry(id: &str, text: &str, surface: Surface, home: Conversation) -> FeedEntry {
    FeedEntry {
        id: id.to_owned(),
        seq: 0,
        from: Principal::Owner,
        surface,
        post: PostCreated {
            text: text.to_owned(),
            home,
            mentions: Vec::new(),
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: Vec::new(),
        },
        created_at_ms: 1_700_000_000_000,
        deliveries: Vec::new(),
        end_turn: false,
        notice_kind: None,
        host_exported_paths: false,
        attachments: Vec::new(),
    }
}

async fn append_visible<H: Host>(host: &H, room_id: &str, count: usize, prefix: &str) {
    for i in 1..=count {
        let entry = raw_entry(
            &format!("evt_{prefix}_{i}"),
            &format!("{prefix}-{i}"),
            Surface::Feed,
            Conversation::Feed,
        );
        store::append_post(host, room_id, &entry).await.unwrap();
    }
}

async fn append_dms<H: Host>(host: &H, room_id: &str, session_id: &str, count: usize) {
    for i in 1..=count {
        let surface = if i % 2 == 0 {
            Surface::Session
        } else {
            Surface::Dm
        };
        let home = Conversation::Dm {
            session: session_id.to_owned(),
        };
        let entry = raw_entry(&format!("evt_dm_{i}"), &format!("dm-{i}"), surface, home);
        store::append_post(host, room_id, &entry).await.unwrap();
    }
}

#[derive(Default)]
pub(super) struct SpyHost {
    pub(super) inner: FakeHost,
    storage_calls: Mutex<usize>,
    pub(super) log_reads: Mutex<Vec<u64>>,
    max_page: Mutex<Option<usize>>,
    stalled_cursor: Mutex<bool>,
}

impl SpyHost {
    pub(super) fn short_pages() -> Self {
        Self {
            max_page: Mutex::new(Some(1)),
            ..Self::default()
        }
    }
}

impl Host for SpyHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        if service == services::STORAGE {
            *self.storage_calls.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        }
        if service == services::STORAGE && method == "log_read" {
            let after_seq = input["after_seq"].as_u64().unwrap_or(0);
            self.log_reads
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(after_seq);
            if *self.stalled_cursor.lock().unwrap_or_else(|e| e.into_inner()) {
                let entry = raw_entry("evt_stuck", "stuck", Surface::Feed, Conversation::Feed);
                let res = LogReadRes {
                    entries: vec![LogEntry {
                        seq: after_seq,
                        data: encode(&entry).unwrap(),
                    }],
                };
                return Box::pin(async move { encode(&res) });
            }
            let cap = *self.max_page.lock().unwrap_or_else(|e| e.into_inner());
            let mut input = input;
            if let Some(cap) = cap {
                let req_limit = input["limit"]
                    .as_u64()
                    .map_or(cap, |n| (n as usize).min(cap));
                input["limit"] = json!(req_limit);
            }
            return self.inner.call(service, method, input);
        }
        self.inner.call(service, method, input)
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.inner.emit(topic, data)
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.inner.emit_intercept(topic, data)
    }

    fn now_ms(&self) -> i64 {
        self.inner.now_ms()
    }

    fn spawn_wake(&self, room_id: String, session_id: String) {
        self.inner.spawn_wake(room_id, session_id);
    }
}

#[tokio::test]
async fn read_feed_tail_respects_limits_and_ascending_order() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;

    let empty = tail_call(&state, &host, room_id, 10, false).await.unwrap();
    assert_eq!(empty.head_seq, 0);
    assert!(empty.entries.is_empty());

    append_visible(&host, room_id, 6, "post").await;

    let zero = tail_call(&state, &host, room_id, 0, false).await.unwrap();
    assert_eq!(zero.head_seq, 6);
    assert!(zero.entries.is_empty());

    let bounded = tail_call(&state, &host, room_id, 3, false).await.unwrap();
    assert_eq!(bounded.head_seq, 6);
    let seqs: Vec<u64> = bounded.entries.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, vec![4, 5, 6]);
    assert_eq!(bounded.entries[0].post.text, "post-4");
    assert_eq!(bounded.entries[2].post.text, "post-6");

    let all = tail_call(&state, &host, room_id, 20, false).await.unwrap();
    assert_eq!(all.head_seq, 6);
    let all_seqs: Vec<u64> = all.entries.iter().map(|e| e.seq).collect();
    assert_eq!(all_seqs, vec![1, 2, 3, 4, 5, 6]);
}

#[tokio::test]
async fn read_feed_tail_reports_raw_end_past_hidden_entries_and_filters_feed_only() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;

    append_visible(&host, room_id, 10, "feed").await;
    append_dms(&host, room_id, root_id, 6).await;

    let raw = tail_call(&state, &host, room_id, 4, false).await.unwrap();
    assert_eq!(raw.head_seq, 16);
    let raw_seqs: Vec<u64> = raw.entries.iter().map(|e| e.seq).collect();
    assert_eq!(raw_seqs, vec![13, 14, 15, 16]);

    let visible = tail_call(&state, &host, room_id, 4, true).await.unwrap();
    assert_eq!(visible.head_seq, 16);
    let vis_seqs: Vec<u64> = visible.entries.iter().map(|e| e.seq).collect();
    assert_eq!(vis_seqs, vec![7, 8, 9, 10]);
    assert!(visible.entries.iter().all(FeedEntry::is_room_feed));
}

fn entry_seqs(entries: &[FeedEntry]) -> Vec<u64> {
    entries.iter().map(|entry| entry.seq).collect()
}

async fn set_feed_head<H: Host>(host: &H, room_id: &str, head: u64) {
    store::put_kv(host, store::NS_INDEX, &store::feed_head_key(room_id), &head)
        .await
        .unwrap();
}

#[tokio::test]
async fn read_feed_tail_handles_missing_and_stale_heads_without_repair_writes() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;

    append_visible(&host, room_id, 300, "msg").await;
    append_dms(&host, room_id, root_id, 10).await;

    store::del_kv(&host, store::NS_INDEX, &store::feed_head_key(room_id))
        .await
        .unwrap();
    let missing = tail_call(&state, &host, room_id, 3, true).await.unwrap();
    assert_eq!(missing.head_seq, 310);
    assert_eq!(entry_seqs(&missing.entries), vec![298, 299, 300]);
    assert_eq!(store::feed_head(&host, room_id).await.unwrap(), None);

    set_feed_head(&host, room_id, 20).await;
    let stale_low = tail_call(&state, &host, room_id, 3, false).await.unwrap();
    assert_eq!(stale_low.head_seq, 310);
    assert_eq!(entry_seqs(&stale_low.entries), vec![308, 309, 310]);
    assert_eq!(store::feed_head(&host, room_id).await.unwrap(), Some(20));

    set_feed_head(&host, room_id, 900).await;
    let stale_high = tail_call(&state, &host, room_id, 3, true).await.unwrap();
    assert_eq!(stale_high.head_seq, 310);
    assert_eq!(entry_seqs(&stale_high.entries), vec![298, 299, 300]);
    let stale_high_zero = tail_call(&state, &host, room_id, 0, false).await.unwrap();
    assert_eq!(stale_high_zero.head_seq, 310);
    assert!(stale_high_zero.entries.is_empty());
    assert_eq!(store::feed_head(&host, room_id).await.unwrap(), Some(900));

    owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": room_id, "text": "repairs"}),
    )
    .await
    .unwrap();
    assert_eq!(store::feed_head(&host, room_id).await.unwrap(), Some(311));
}

#[tokio::test]
async fn read_feed_tail_avoids_full_scan_with_healthy_hint_pages_short_reads_and_guards_cursor() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = SpyHost::default();
    let created = setup_room(&state, &host.inner).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;

    append_visible(&host.inner, room_id, 700, "msg").await;
    append_dms(&host.inner, room_id, root_id, 60).await;

    let tail = tail_call(&state, &host, room_id, 50, true).await.unwrap();
    assert_eq!(tail.head_seq, 760);
    assert_eq!(tail.entries.len(), 50);
    assert_eq!(tail.entries.first().unwrap().seq, 651);
    assert_eq!(tail.entries.last().unwrap().seq, 700);
    let reads = host.log_reads.lock().unwrap().clone();
    assert!(reads.iter().all(|&after| after > 400), "reads: {reads:?}");

    set_feed_head(&host.inner, room_id, 700).await;
    *host.max_page.lock().unwrap() = Some(15);
    let short_paged = tail_call(&state, &host, room_id, 20, false).await.unwrap();
    assert_eq!(short_paged.head_seq, 760);
    assert_eq!(short_paged.entries.len(), 20);
    assert_eq!(short_paged.entries.first().unwrap().seq, 741);
    assert_eq!(short_paged.entries.last().unwrap().seq, 760);

    *host.max_page.lock().unwrap() = None;
    *host.stalled_cursor.lock().unwrap() = true;
    let err = tail_call(&state, &host, room_id, 10, false)
        .await
        .unwrap_err();
    assert_eq!(err.code, "feed_cursor");
}

#[tokio::test]
async fn read_feed_tail_rejects_limit_above_max_before_scanning() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = SpyHost::default();
    let created = setup_room(&state, &host.inner).await;
    let room_id = &created.room.id;
    append_visible(&host.inner, room_id, 4, "post").await;

    let err = tail_call(&state, &host, room_id, MAX_FEED_TAIL_LIMIT + 1, false)
        .await
        .unwrap_err();
    assert_eq!(err.code, "invalid_args");
    assert_eq!(*host.storage_calls.lock().unwrap(), 0);
    assert!(host.log_reads.lock().unwrap().is_empty());

    let at_max = tail_call(&state, &host, room_id, MAX_FEED_TAIL_LIMIT, false)
        .await
        .unwrap();
    assert_eq!(at_max.head_seq, 4);
    assert_eq!(entry_seqs(&at_max.entries), vec![1, 2, 3, 4]);

    let zero = tail_call(&state, &host, room_id, 0, false).await.unwrap();
    assert_eq!(zero.head_seq, 4);
    assert!(zero.entries.is_empty());
}

#[tokio::test]
async fn bounded_feed_scan_stops_at_last_needed_seq_and_rejects_stalled_pages() {
    let host = SpyHost::short_pages();
    append_visible(&host.inner, "room", 5, "p").await;
    let mut found = Vec::new();
    store::scan_feed(&host, "room", 1, 3, |entry| found.push(entry.seq)).await.unwrap();
    assert_eq!(found, [2, 3]);
    assert_eq!(*host.log_reads.lock().unwrap(), [1, 2]);

    *host.stalled_cursor.lock().unwrap() = true;
    let error = store::scan_feed(&host, "room", 1, 3, |_| unreachable!()).await.unwrap_err();
    assert_eq!(error.code, "feed_cursor");
}

#[tokio::test]
async fn feed_any_does_not_read_past_a_match_on_a_short_page() {
    let host = SpyHost::short_pages();
    append_visible(&host.inner, "room", 5, "p").await;
    assert!(store::feed_any(&host, "room", 0, u64::MAX, |entry| entry.seq == 2).await.unwrap());
    assert_eq!(*host.log_reads.lock().unwrap(), [0, 1]);
}
