use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::agent::{PreModelPayload, RunTurnReq};
use serde_json::json;

use super::{FakeHost, call};
use crate::attachments::intercept_pre_model;

fn seed_sample_files(host: &FakeHost) {
    host.file_store_resolved.lock().unwrap().insert(
        "att_img".to_owned(),
        json!({
            "session_path": "/box/shared/attachments/att_img/shot.png",
            "host_path": "/srv/shared/attachments/att_img/shot.png",
            "name": "shot.png",
            "mime_type": "image/png",
            "size_bytes": 4
        }),
    );
    host.file_store_bytes.lock().unwrap().insert(
        "att_img".to_owned(),
        json!({
            "bytes_base64": STANDARD.encode(b"png!"),
            "size_bytes": 4
        }),
    );
    host.file_store_resolved.lock().unwrap().insert(
        "att_pdf".to_owned(),
        json!({
            "session_path": "/box/shared/attachments/att_pdf/report.pdf",
            "host_path": "/srv/shared/attachments/att_pdf/report.pdf",
            "name": "report.pdf",
            "mime_type": "application/pdf",
            "size_bytes": 2048
        }),
    );
}

#[test]
fn run_turn_resolves_attachments_on_host_and_clears_refs_before_box() {
    let host = FakeHost::default();
    seed_sample_files(&host);

    let input = json!({
        "session_id": "s-att",
        "prompt": "check these",
        "supports_vision": true,
        "attachments": [
            { "id": "att_img", "name": "shot.png", "mime_type": "image/png", "size_bytes": 4 },
            { "id": "att_pdf", "name": "report.pdf", "mime_type": "application/pdf", "size_bytes": 2048 }
        ],
        "model_config": { "provider": "openai", "model": "gpt-4o" }
    });
    call(&host, "run_turn", input).expect("run_turn");

    let streams = host.stream_calls.lock().unwrap();
    let body = streams
        .last()
        .and_then(|req| req.body.as_deref())
        .expect("stream body");
    let sent: RunTurnReq = serde_json::from_str(body).expect("RunTurnReq");
    assert!(sent.attachments.is_empty());
    assert_eq!(sent.images.len(), 1);
    assert_eq!(sent.images[0].id, "att_img");
    assert_eq!(sent.images[0].data_base64, STANDARD.encode(b"png!"));
    assert!(sent.prompt.contains("check these"));
    assert!(
        sent.prompt
            .contains("[Attachments: /box/shared/attachments/att_pdf/report.pdf (2 KB, application/pdf)]")
    );
}

#[tokio::test]
async fn pre_model_resolves_and_consumes_attachments_for_boxed_session() {
    let host = FakeHost::default();
    seed_sample_files(&host);

    let wake = json!({
        "session_id": "s-steer",
        "prompt": "start",
        "supports_vision": true,
        "model_config": { "provider": "openai", "model": "gpt-4o" }
    });
    call(&host, "run_turn", wake).expect("wake box");

    let payload = json!({
        "session_id": "s-steer",
        "turn_id": 1,
        "step": 2,
        "messages": [{
            "content": "mid-turn steer",
            "images": [],
            "attachments": [
                { "id": "att_img", "name": "shot.png", "mime_type": "image/png", "size_bytes": 4 },
                { "id": "att_pdf", "name": "report.pdf", "mime_type": "application/pdf", "size_bytes": 2048 }
            ],
            "visible": true
        }]
    });
    let out = intercept_pre_model(&host, payload)
        .await
        .expect("intercept_pre_model");
    let updated: PreModelPayload = serde_json::from_value(out).expect("PreModelPayload");
    let msg = &updated.messages[0];
    assert!(msg.attachments.is_empty());
    assert_eq!(msg.images.len(), 1);
    assert_eq!(msg.images[0].id, "att_img");
    assert_eq!(msg.images[0].data_base64, STANDARD.encode(b"png!"));
    assert!(msg.content.contains("mid-turn steer"));
    assert!(
        msg.content
            .contains("[Attachments: /box/shared/attachments/att_pdf/report.pdf (2 KB, application/pdf)]")
    );

    let unboxed = json!({
        "session_id": "s-local-only",
        "turn_id": 1,
        "step": 1,
        "messages": [{
            "content": "local steer",
            "images": [],
            "attachments": [
                { "id": "att_pdf", "name": "report.pdf", "mime_type": "application/pdf", "size_bytes": 2048 }
            ],
            "visible": true
        }]
    });
    let untouched = intercept_pre_model(&host, unboxed)
        .await
        .expect("unboxed passthrough");
    let local_res: PreModelPayload = serde_json::from_value(untouched).expect("PreModelPayload");
    assert_eq!(local_res.messages[0].attachments.len(), 1);
}
