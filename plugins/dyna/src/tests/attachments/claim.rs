use super::*;
use crate::claim::{ClaimedWake, claim_turn};
use crate::turn_handoff::WakeAction;

fn file(id: &str, mime: &str) -> AttachmentRef {
    AttachmentRef {
        id: id.to_owned(),
        name: format!("{id}.file"),
        mime_type: mime.to_owned(),
        size_bytes: 29,
    }
}

fn metadata(room: &str, file: &AttachmentRef) -> Value {
    let mut meta = json!(file);
    meta["scope_id"] = json!(room);
    meta["created_at_ms"] = json!(0);
    meta
}

async fn mixed_owner_upload(
    state: &RoomsState,
    host: &AttachmentHost,
    room: &str,
) -> AttachmentRef {
    let real = file("report", "text/plain");
    {
        let mut metas = host.metadata.lock().unwrap();
        metas.insert(real.id.clone(), metadata(room, &real));
        metas.insert(
            "foreign".into(),
            metadata("other", &file("foreign", "image/png")),
        );
        metas.insert("wrong".into(), metadata(room, &real));
        metas.insert("malformed".into(), json!({"id":"malformed"}));
        let mut invalid = metadata(room, &file("bad-name", "image/png"));
        invalid["name"] = json!("/not-a-filename");
        metas.insert("bad-name".into(), invalid);
    }
    let claimed = [
        "missing",
        "foreign",
        "wrong",
        "malformed",
        "bad-name",
        "report",
    ]
    .map(|id| AttachmentRef {
        id: id.to_owned(),
        name: "forged.png".into(),
        mime_type: "image/png".into(),
        size_bytes: 1,
    });
    owner_call(
        state,
        &host.inner,
        "owner_post",
        json!({
            "room_id":room, "text":"mixed feed files", "mentions":["worker"], "attachments":claimed,
        }),
    )
    .await
    .unwrap();
    real
}

async fn exported_and_legacy(
    state: &RoomsState,
    host: &AttachmentHost,
    room: &str,
    root: &str,
) -> AttachmentRef {
    let sent = invoke_post(
        state,
        host,
        room,
        root,
        json!({
            "text":"exported file", "mentions":["worker"], "paths":["work/file.png"],
        }),
    )
    .await;
    assert!(sent.ok, "{}", sent.output);
    let post: PostRes = serde_json::from_str(&sent.output).unwrap();
    let mut entry = store::read_feed(host, room, post.seq - 1, Some(1))
        .await
        .unwrap()
        .remove(0);
    assert!(entry.host_exported_paths);
    entry.host_exported_paths = false;
    entry.id.push_str("_legacy");
    entry.post.text = "legacy post with same file id".into();
    assert!(json!(entry).get("host_exported_paths").is_none());
    store::append_post(host, room, &entry).await.unwrap();
    post.attachments.into_iter().next().unwrap()
}

async fn quote_to_nonrecipient(state: &RoomsState, host: &AttachmentHost, room: &str, root: &str) {
    let private = file("private", "image/png");
    host.metadata
        .lock()
        .unwrap()
        .insert(private.id.clone(), metadata(room, &private));
    let dm: PostRes = decode(owner_call(state, &host.inner, "owner_dm", json!({
        "room_id":room, "session_id":root, "text":"quoted file private", "attachments":[private],
    })).await.unwrap()).unwrap();
    let quote = invoke_post(state, host, room, root, json!({
        "forward":dm.event_id, "mentions":["worker"], "attachments":[private], "host_exported_paths":true,
    })).await;
    assert!(quote.ok, "{}", quote.output);
}

async fn dm_and_notice(
    state: &RoomsState,
    host: &AttachmentHost,
    room: &str,
    sid: &str,
) -> [AttachmentRef; 2] {
    let image = file("snapshot", "image/jpeg");
    let notice = file("result", "application/octet-stream");
    for canonical in [&image, &notice] {
        host.metadata
            .lock()
            .unwrap()
            .insert(canonical.id.clone(), metadata(room, canonical));
    }
    owner_call(
        state,
        &host.inner,
        "owner_dm",
        json!({
            "room_id":room, "session_id":sid, "text":"owner snapshot",
            "attachments":[AttachmentRef { id: image.id.clone(), ..sample_file() }],
        }),
    )
    .await
    .unwrap();
    link_call(
        state,
        &host.inner,
        "post_notice",
        json!({
            "room_id":room, "target_session_id":sid, "text":"engine output", "attachments":[notice],
        }),
    )
    .await
    .unwrap();
    [image, notice]
}

struct Fixture {
    state: RoomsState,
    host: AttachmentHost,
    room: String,
    sid: String,
    expected: Vec<AttachmentRef>,
}

async fn fixture() -> Fixture {
    let (state, transfer) = state_with_export();
    let host = AttachmentHost::default();
    let created = setup_room(&state, &host.inner).await;
    let (room, root) = (created.room.id, created.root_session.id);
    let worker = start_child(&state, &host.inner, &room, "worker", &root).await;
    let sid = worker.session.id;
    let report = mixed_owner_upload(&state, &host, &room).await;
    quote_to_nonrecipient(&state, &host, &room, &root).await;
    transfer.queue_file(b"\x89PNG\r\n\x1a\n", "gen-1", "ws-1");
    let exported = exported_and_legacy(&state, &host, &room, &root).await;
    let [image, notice] = dm_and_notice(&state, &host, &room, &sid).await;
    host.compute_calls.store(0, Ordering::SeqCst);
    Fixture {
        state,
        host,
        room,
        sid,
        expected: vec![report, exported, image, notice],
    }
}

impl Fixture {
    fn assert_lookups(&self) {
        assert_eq!(
            self.host.lookups.lock().unwrap().as_slice(),
            [
                "missing",
                "foreign",
                "wrong",
                "malformed",
                "bad-name",
                "report",
                "att_1",
                "snapshot",
                "result"
            ]
        );
        assert_eq!(self.host.compute_calls.load(Ordering::SeqCst), 0);
    }

    async fn pre_model(&self, step: u32) -> Vec<PreModelMessage> {
        pre_model::on_pre_model_local(
            &self.state,
            &self.host,
            pre_model_payload(self.sid.clone(), 1, step, Vec::new()),
        )
        .await
        .unwrap()
        .messages
    }
}

#[tokio::test]
async fn fresh_claim_uses_only_recipient_files_and_store_metadata() {
    let f = fixture().await;
    let Some(ClaimedWake::Run(WakeAction::Start {
        prompt,
        attachments,
        ..
    })) = claim_turn(&f.state, &f.host, &f.room, &f.sid)
        .await
        .unwrap()
    else {
        panic!("expected fresh turn")
    };
    assert_eq!(attachments, f.expected);
    for body in [
        "mixed feed files",
        "> quoted file private",
        "exported file",
        "legacy post with same file id",
        "owner snapshot",
        "engine output",
    ] {
        assert!(prompt.contains(body), "missing {body}: {prompt}");
    }
    f.assert_lookups();
}

#[tokio::test]
async fn mid_turn_claim_preserves_text_without_forwarding_or_retrying_invalid_refs() {
    let f = fixture().await;
    set_active_turn(&f.state, &f.host.inner, &f.room, &f.sid, "turn_1").await;
    let messages = f.pre_model(1).await;
    for (body, expected) in [
        ("mixed feed files", &f.expected[0..1]),
        ("> quoted file private", &[][..]),
        ("exported file", &f.expected[1..2]),
        ("legacy post with same file id", &[][..]),
        ("owner snapshot", &f.expected[2..3]),
        ("engine output", &f.expected[3..4]),
    ] {
        let msg = messages
            .iter()
            .find(|msg| msg.content.contains(body))
            .unwrap();
        assert_eq!(msg.attachments, expected, "{body}");
    }
    assert_eq!(f.pre_model(1).await, messages);
    assert!(f.pre_model(2).await.is_empty());
    f.assert_lookups();
}
