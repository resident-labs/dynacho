use axum::body::to_bytes;
use sha2::{Digest, Sha256};

use super::super::post;
use super::{Duration, Mounted, Value, build_box_router, call, json, mount};

const OPS: &str = "service.dyna_ops";
const ROOMS: &str = "service.dyna_rooms";
const SCRIPT: &str = r#"
const names = ['allowed-child', 'denied-child', 'withdrawn-child', 'expired-child'];
const receipts = [];
for (const name of names) {
  const response = await tools.session({action: 'start', name, profile: 'boxed'});
  receipts.push(JSON.parse(response.output));
}
const asked = await tools.op({action: 'ask', text: 'What should I write?', meanwhile: 'Running the fixture'});
const { question } = JSON.parse(asked.output);
const outcome = await Promise.all([...receipts, question].map(({id}) => tools.waitForRequest(id)));
return {receipts, question: question.id, outcome};
"#;

pub(super) async fn read_requests(
    mounted: &Mounted,
) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let response: Value = call(
        &mounted.host.kernel,
        OPS,
        "op_list",
        json!({
            "room_id": mounted.room_id, "all": true
        }),
    )
    .await?;
    Ok(response["operations"]
        .as_array()
        .ok_or("missing operations")?
        .clone())
}

async fn decide_requests(mounted: &Mounted, child: &str) -> Result<(), Box<dyn std::error::Error>> {
    let rows = loop {
        let rows = read_requests(mounted).await?;
        if rows.len() == 4 {
            break rows;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(rows.iter().all(|row| row["state"] == "pending"));
    let kernel = &mounted.host.kernel;
    for (name, actor, action) in [
        (
            "allowed-child",
            mounted.session_id.as_str(),
            json!({"action":"decide", "decision":"allow"}),
        ),
        (
            "denied-child",
            mounted.session_id.as_str(),
            json!({"action":"decide", "decision":"deny", "reason":"fixture declined"}),
        ),
        ("withdrawn-child", child, json!({"action":"withdraw"})),
    ] {
        let row = rows
            .iter()
            .find(|row| row["args"]["name"] == name)
            .ok_or("missing request")?;
        let mut payload = action;
        payload["id"] = row["id"].clone();
        let _: Value = call(
            kernel,
            OPS,
            "link_op",
            json!({
                "session_id": actor, "room_id": mounted.room_id, "payload": payload
            }),
        )
        .await?;
    }
    let _: Value = call(kernel, OPS, "op_expire", json!({"now_ms":i64::MAX})).await?;
    answer_question(mounted).await
}

async fn answer_question(mounted: &Mounted) -> Result<(), Box<dyn std::error::Error>> {
    let kernel = &mounted.host.kernel;
    let id = loop {
        let listed: Value = call(
            kernel,
            OPS,
            "link_op",
            json!({
                "session_id": mounted.session_id, "room_id": mounted.room_id,
                "payload": {"action":"list"}
            }),
        )
        .await?;
        if let Some(id) = listed["questions"][0]["id"].as_str() {
            break id.to_owned();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let _: Value = call(
        kernel,
        OPS,
        "link_op",
        json!({
            "session_id": mounted.session_id, "room_id": mounted.room_id,
            "payload": {"action":"answer", "id": id, "text":"a private answer"}
        }),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn boxed_script_waits_for_original_approval_receipts_without_reissuing()
-> Result<(), Box<dyn std::error::Error>> {
    let mounted = mount(SCRIPT, None).await?;
    let kernel = &mounted.host.kernel;
    let child = mounted
        .start_child("requester", &mounted.session_id)
        .await?;
    let outsider = mounted
        .start_child("other-caller", &mounted.session_id)
        .await?;
    let _: Value = call(
        kernel,
        ROOMS,
        "owner_set_paused",
        json!({
            "room_id": mounted.room_id, "paused": true
        }),
    )
    .await?;
    let _: Value = call(
        kernel,
        ROOMS,
        "update_room",
        json!({
            "room_id": mounted.room_id, "approval_required": true
        }),
    )
    .await?;
    let (turn, decisions) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            mounted.run_turn_for(&child, "Run gated operations"),
            decide_requests(&mounted, &child)
        )
    })
    .await?;
    decisions?;
    assert!(matches!(turn?.phase, super::LoopPhase::Completed { .. }));
    let id = mounted.fixture.job_id.get().ok_or("missing boxed job")?;
    let result: Value = serde_json::from_slice(&std::fs::read(
        mounted.fixture.workspace.join(id).join("out"),
    )?)?;
    assert_outcomes(&result["outcome"]);
    let rows = read_requests(&mounted).await?;
    assert_eq!(rows.len(), 4);
    assert_receipts(&result, &rows)?;
    assert_other_caller_cannot_read(&mounted, &outsider, &result).await?;
    mounted.host.shutdown().await;
    Ok(())
}

fn assert_outcomes(outcomes: &Value) {
    assert_eq!(outcomes[0]["state"], "allowed");
    assert_eq!(outcomes[0]["result"]["ok"], true);
    assert_eq!(
        outcomes[0]["result"]["output"]["session"]["name"],
        "allowed-child"
    );
    assert_eq!(
        outcomes[1],
        json!({"state":"denied", "reason":"fixture declined"})
    );
    assert_eq!(outcomes[2], json!({"state":"withdrawn"}));
    assert_eq!(outcomes[3], json!({"state":"expired"}));
    assert_eq!(
        outcomes[4],
        json!({"state":"answered", "answer":"a private answer"})
    );
}

fn assert_receipts(result: &Value, rows: &[Value]) -> Result<(), Box<dyn std::error::Error>> {
    for receipt in result["receipts"]
        .as_array()
        .ok_or("missing script receipts")?
    {
        assert_eq!(receipt["state"], "pending");
        assert!(
            receipt["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("op_research.lab_"))
        );
        assert!(rows.iter().any(|row| row["id"] == receipt["id"]));
    }
    assert!(
        result["question"]
            .as_str()
            .is_some_and(|id| id.starts_with("q_research.lab_"))
    );
    Ok(())
}

async fn assert_other_caller_cannot_read(
    mounted: &Mounted,
    outsider: &str,
    result: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    const BEARER: &str = "test-only-other-session";
    let _: Value = call(
        &mounted.host.kernel,
        dyna_acp_providers::SERVICE,
        "issue_boxed_run",
        json!({
            "session_id": outsider, "run_id": "other-run", "ttl_ms": 10_000,
            "bearer_sha256": format!("{:x}", Sha256::digest(BEARER)), "excluded_tools": ["code_exec", "run_command"]
        }),
    )
    .await?;
    let router = build_box_router(&mounted.host);
    let path = format!("/mcp/boxed/{outsider}/other-run");
    for id in [&result["receipts"][0]["id"], &result["question"]] {
        let response = post(
            &router,
            &path,
            BEARER,
            json!({
                "jsonrpc": "2.0", "id": 1, "method":"requests/status", "params": {"id": id}
            }),
        )
        .await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 2048).await?;
        let reply: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(reply["error"]["data"]["code"], "not_found");
        assert!(reply.get("result").is_none());
    }
    Ok(())
}
