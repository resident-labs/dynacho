use dyna_accounts_contracts::{ACCOUNT_SET_PREFERRED, SESSION_BINDING, SessionBindingRes};
use dyna_acp_providers::agy::PROVIDER_ID;
use nacho_contracts::providers::DEFAULT_ACCOUNT_ID;

use super::*;
#[path = "acp/forced_cancel.rs"]
mod forced_cancel;
#[path = "acp/vibe_toggle.rs"]
mod vibe_toggle;

const CLI: &str = include_str!("acp/fake-acp.sh");
const ACCOUNT: &str = "acp-codemode-fixture";
const ALTERNATE: &str = "acp-codemode-alternate";
const QUOTA: &str = "Request marked ACP-Quota-41.";
const HISTORY: &str = "Remember the fixture marker Blue-28.";
const NARROW: &str = "Now run only through the admitted CLI tool.";
const ORDINARY: &str = "Now bring back the ordinary CLI tools.";

async fn configure_cli(mounted: &Mounted, enabled: Option<bool>) -> TestResult {
    configure_cli_profile(mounted, (PROVIDER_ID, "gemini-3-pro"), enabled).await
}

async fn configure_cli_profile(
    mounted: &Mounted,
    (provider, model): (&str, &str),
    enabled: Option<bool>,
) -> TestResult {
    let mut profile = json!({"name":"boxed", "provider":provider, "model":model});
    if let Some(enabled) = enabled {
        profile["codemode_only"] = json!(enabled);
    }
    let _: Value = call(
        &mounted.host.kernel,
        dyna_profiles::SERVICE,
        "execute_approved",
        json!({
            "kind":"profiles.edit", "requested_by":"dyna.profiles",
            "args":{"action":"update", "profile":profile}
        }),
    )
    .await?;
    Ok(())
}

async fn mount_cli(
    bridge: bool,
    has_box: bool,
) -> TestResult<(Mounted, mpsc::UnboundedReceiver<Value>)> {
    let (mounted, rx) = mount_case(Case::Normal, bridge, has_box, Some(CLI)).await?;
    add_account(&mounted, ACCOUNT).await?;
    Ok((mounted, rx))
}

async fn add_account(mounted: &Mounted, id: &str) -> TestResult {
    write_account(mounted, UPSERT_ACCOUNT, json!({
        "id":id, "provider_id":PROVIDER_ID, "label":"ACP fixture", "identity":format!("{id}@local.test"), "state":"active"
    })).await
}

async fn write_account(mounted: &Mounted, method: &str, body: Value) -> TestResult {
    mounted
        .host
        .kernel
        .call_service(ACCOUNTS_SERVICE, method, Payload::json(&body)?)
        .await?;
    Ok(())
}

async fn owner(
    mounted: &Mounted,
    sid: &str,
) -> TestResult<dyna_accounts_contracts::NativeSessionOwner> {
    Ok(binding(mounted, sid)
        .await?
        .owner
        .ok_or("missing CLI owner")?)
}

async fn binding(mounted: &Mounted, sid: &str) -> TestResult<SessionBindingRes> {
    Ok(call(
        &mounted.host.kernel,
        dyna_acp_providers::SERVICE,
        SESSION_BINDING,
        json!({"session_id":sid}),
    )
    .await?)
}

fn wire(mounted: &Mounted, method: &str) -> TestResult<Vec<Value>> {
    let data = std::fs::read_to_string(mounted._data.path().join("acp-wire.jsonl"))?;
    let frames = data
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(frames
        .into_iter()
        .filter(|frame| frame["method"] == method)
        .collect())
}

struct Launch {
    native_id: String,
    descriptor: Value,
}

fn launches(mounted: &Mounted, sid: &str) -> TestResult<Vec<Launch>> {
    let path = format!("mcp/{sid}/sandbox");
    let mut launches = Vec::new();
    for frame in wire(mounted, "session/new")? {
        let servers = frame["params"]["mcpServers"]
            .as_array()
            .ok_or("missing CLI descriptors")?;
        let Some(local) = servers.iter().find(|server| {
            server["url"]
                .as_str()
                .and_then(|url| url.strip_prefix("http://127.0.0.1:"))
                .and_then(|origin| origin.split_once('/'))
                .is_some_and(|(_, target)| target == path)
        }) else {
            continue;
        };
        assert_eq!(servers.len(), 1, "unexpected descriptor count for {sid}");
        assert_eq!(local["name"], "sandbox");
        launches.push(Launch {
            native_id: frame["fixture_native"]
                .as_str()
                .ok_or("missing fixture native ID")?
                .to_owned(),
            descriptor: local.clone(),
        });
    }
    Ok(launches)
}

fn prompt_sequence(
    mounted: &Mounted,
    launches: &[Launch],
    expected: &[usize],
) -> TestResult<Vec<Value>> {
    let prompts: Vec<_> = wire(mounted, "session/prompt")?
        .into_iter()
        .filter(|frame| {
            launches
                .iter()
                .any(|launch| frame["fixture_native"] == launch.native_id)
        })
        .collect();
    assert_eq!(prompts.len(), expected.len());
    for (prompt, &index) in prompts.iter().zip(expected) {
        assert_eq!(prompt["params"]["sessionId"], launches[index].native_id);
    }
    Ok(prompts)
}

async fn rpc(descriptor: &Value, method: &str, params: Value) -> TestResult<(u16, Value)> {
    let url = descriptor["url"].as_str().ok_or("missing CLI URL")?;
    let auth = descriptor["headers"][0]["value"]
        .as_str()
        .ok_or("missing CLI authorization")?;
    let response = wreq::Client::new()
        .post(url)
        .header("content-type", "application/json")
        .header("authorization", auth)
        .body(json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params}).to_string())
        .send();
    let response = timeout(LIMIT, response).await??;
    let status = response.status().as_u16();
    Ok((status, serde_json::from_str(&response.text().await?)?))
}

async fn say(
    mounted: &Mounted,
    rx: &mut mpsc::UnboundedReceiver<Value>,
    sid: &str,
    input: &str,
) -> TestResult {
    post(mounted, sid, input).await?;
    let event = settle(rx, sid).await?;
    assert_eq!(event["outcome"], "completed", "{event}");
    assert_eq!(event["final_text"], "Fixture answered.");
    assert_eq!(owner(mounted, sid).await?.account_id, ACCOUNT);
    Ok(())
}

async fn list(descriptor: &Value) -> TestResult<Vec<Value>> {
    let (status, reply) = rpc(descriptor, "tools/list", Value::Null).await?;
    assert_eq!(status, 200);
    Ok(reply["result"]["tools"]
        .as_array()
        .ok_or("missing MCP tools")?
        .clone())
}

fn assert_ordinary(tools: &[Value]) {
    let names: Vec<_> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for name in ["code_exec", "history", "post"] {
        assert!(
            names.contains(&name),
            "missing {name} in ordinary catalogue: {names:?}"
        );
    }
    let code = tools
        .iter()
        .find(|tool| tool["name"] == "code_exec")
        .unwrap();
    assert_linux_languages(&code["inputSchema"]);
}

#[tokio::test]
async fn mounted_cli_profile_defaults_to_ordinary_without_real_box_or_bridge() -> TestResult {
    for (requested, bridge, has_box) in [
        (None, true, true),
        (Some(true), true, false),
        (Some(true), false, true),
    ] {
        let (mounted, mut rx) = mount_cli(bridge, has_box).await?;
        configure_cli(&mounted, requested).await?;
        say(&mounted, &mut rx, &mounted.session_id, HISTORY).await?;
        let launches = launches(&mounted, &mounted.session_id)?;
        assert_eq!(launches.len(), 1);
        assert_ordinary(&list(&launches[0].descriptor).await?);
        mounted.host.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn mounted_ordinary_cli_profile_accepts_the_registered_default_account() -> TestResult {
    let (mounted, mut rx) = mount_case(Case::Normal, true, true, Some(CLI)).await?;
    let accounts = mounted
        ._data
        .path()
        .join("agent-cli")
        .join(PROVIDER_ID)
        .join("accounts");
    std::fs::create_dir_all(accounts.join("different-account"))?;
    let default_dir = accounts.join(DEFAULT_ACCOUNT_ID);
    assert!(!default_dir.exists());
    add_account(&mounted, DEFAULT_ACCOUNT_ID).await?;
    configure_cli(&mounted, None).await?;
    let sid = &mounted.session_id;
    post(&mounted, sid, HISTORY).await?;
    let event = settle(&mut rx, sid).await?;
    assert_eq!(event["outcome"], "completed", "{event}");
    assert_eq!(event["final_text"], "Fixture answered.");
    assert_eq!(owner(&mounted, sid).await?.account_id, DEFAULT_ACCOUNT_ID);
    assert!(default_dir.is_dir());
    let launches = launches(&mounted, sid)?;
    assert_eq!(launches.len(), 1);
    assert_ordinary(&list(&launches[0].descriptor).await?);
    mounted.host.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn mounted_cli_profile_reopens_both_ways_and_reuses_unchanged_mode() -> TestResult {
    let (mounted, mut rx) = mount_cli(true, true).await?;
    configure_cli(&mounted, None).await?;
    let sid = mounted
        .start_child("acp-worker", &mounted.session_id)
        .await?;
    say(&mounted, &mut rx, &sid, HISTORY).await?;
    let original = &launches(&mounted, &sid)?[0].descriptor;
    assert_ordinary(&list(original).await?);
    let _: Value = call(
        &mounted.host.kernel,
        services::STORAGE,
        "kv_delete",
        json!({
            "namespace":"dyna_rooms_sess", "key":format!("last_binding/{sid}")
        }),
    )
    .await?;
    configure_cli(&mounted, Some(true)).await?;
    say(&mounted, &mut rx, &sid, NARROW).await?;
    let narrow = &launches(&mounted, &sid)?[1].descriptor;
    assert_eq!(rpc(original, "ping", Value::Null).await?.0, 401);
    assert_narrow_and_boxed(&mounted, narrow).await?;
    say(&mounted, &mut rx, &sid, "Keep the current tool selection.").await?;
    configure_cli(&mounted, Some(false)).await?;
    say(&mounted, &mut rx, &sid, ORDINARY).await?;
    assert_eq!(rpc(narrow, "ping", Value::Null).await?.0, 401);
    let launches = launches(&mounted, &sid)?;
    assert_eq!(launches.len(), 3);
    assert_ordinary(&list(&launches[2].descriptor).await?);
    assert_handoff_prompts(&prompt_sequence(&mounted, &launches, &[0, 1, 1, 2])?)?;
    mounted.host.shutdown().await;
    Ok(())
}

fn assert_handoff_prompts(prompts: &[Value]) -> TestResult {
    for (index, input) in [(1, NARROW), (3, ORDINARY)] {
        let text = prompts[index]["params"]["prompt"][0]["text"]
            .as_str()
            .ok_or("missing prompt")?;
        let (context, current) = text
            .rsplit_once("\n\nUser message:\n")
            .ok_or("missing handoff")?;
        assert!(context.contains("Provider context handoff."));
        assert!(context.contains(HISTORY));
        let (source, body) = current.split_once("\n\n").ok_or("missing DM source")?;
        assert_eq!(
            source,
            "[Dyna] From the owner, in your DM. Your final response goes to the owner in your DM."
        );
        assert_eq!(body, input);
        assert_eq!(text.matches(input).count(), 1);
    }
    Ok(())
}

async fn assert_narrow_and_boxed(mounted: &Mounted, narrow: &Value) -> TestResult {
    assert_narrow(narrow).await?;
    let (_, denied) = rpc(
        narrow,
        "tools/call",
        json!({"name":"history", "arguments":{"action":"list"}}),
    )
    .await?;
    assert!(
        denied["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("not declared"))
    );
    let _: Value = call(
        &mounted.host.kernel,
        ROOMS,
        "update_room",
        json!({
            "room_id":mounted.room_id, "approval_required":true
        }),
    )
    .await?;
    let code = HISTORY_SCRIPT
        .replace(PROMPT, HISTORY)
        .replace(&format!("return '{NESTED}';"), RECEIPT_SCRIPT);
    let (_, reply) = rpc(
        narrow,
        "tools/call",
        json!({"name":"code_exec", "arguments":{
            "code": code, "description":"Read history and request a child", "language":"js"
        }}),
    )
    .await?;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let job = mounted.fixture.job_id.get().ok_or("missing boxed job")?;
    let receipt: Value = serde_json::from_slice(&std::fs::read(
        mounted.fixture.workspace.join(job).join("out"),
    )?)?;
    assert_eq!(receipt["state"], "pending");
    assert!(
        receipt["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("op_research.lab_"))
    );
    let rows = super::super::requests::read_requests(mounted).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], receipt["id"]);
    assert_eq!(rows[0]["args"]["name"], "boxed-request-child");
    Ok(())
}

const RECEIPT_SCRIPT: &str = r#"
const response = await tools.session({action: 'start', name: 'boxed-request-child', profile: 'boxed'});
return JSON.parse(response.output);
"#;

async fn assert_narrow(narrow: &Value) -> TestResult {
    let tools = list(narrow).await?;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "code_exec");
    assert_linux_languages(&tools[0]["inputSchema"]);
    let description = tools[0]["description"]
        .as_str()
        .ok_or("missing declaration")?;
    assert!(description.contains("tools.describe"));
    assert!(description.contains("- history:"));
    Ok(())
}

#[tokio::test]
async fn mounted_cli_profile_admits_one_narrow_quota_continuation() -> TestResult {
    let (mounted, mut rx) = mount_cli(true, true).await?;
    add_account(&mounted, ALTERNATE).await?;
    write_account(
        &mounted,
        ACCOUNT_SET_PREFERRED,
        json!({
            "account_id":ACCOUNT, "preferred":true
        }),
    )
    .await?;
    configure_cli(&mounted, Some(true)).await?;
    let sid = &mounted.session_id;
    say(&mounted, &mut rx, sid, HISTORY).await?;
    post(&mounted, sid, QUOTA).await?;
    let refused = settle(&mut rx, sid).await?;
    assert_eq!(refused["outcome"], "failed", "{refused}");
    assert_eq!(refused["continuation_committed"], true, "{refused}");
    let completed = settle(&mut rx, sid).await?;
    assert_eq!(completed["outcome"], "completed", "{completed}");
    assert_ne!(refused["turn_id"], completed["turn_id"]);
    assert_eq!(owner(&mounted, sid).await?.account_id, ALTERNATE);
    let launches = launches(&mounted, sid)?;
    assert_eq!(launches.len(), 2);
    let prompts = prompt_sequence(&mounted, &launches, &[0, 0, 1])?;
    let continuation = prompts[2]["params"]["prompt"][0]["text"]
        .as_str()
        .ok_or("missing continuation prompt")?;
    assert_eq!(continuation.matches(QUOTA).count(), 1);
    assert!(continuation.ends_with("\n\nUser message:\nContinue where you left off."));
    assert_eq!(
        rpc(&launches[0].descriptor, "ping", Value::Null).await?.0,
        401
    );
    assert_narrow(&launches[1].descriptor).await?;
    mounted.host.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn mounted_cli_profile_refuses_host_fallback_after_narrow_admission() -> TestResult {
    let (mounted, mut rx) =
        mount_case(Case::BoxLostAtSecondDispatch, true, true, Some(CLI)).await?;
    add_account(&mounted, ACCOUNT).await?;
    configure_cli(&mounted, Some(true)).await?;
    let sid = &mounted.session_id;
    say(&mounted, &mut rx, sid, HISTORY).await?;
    let before = binding(&mounted, sid).await?;
    assert!(before.last_prompt.is_some());
    post(
        &mounted,
        sid,
        "Do not send this prompt to the CLI after box loss.",
    )
    .await?;
    let failed = settle(&mut rx, sid).await?;
    assert_eq!(failed["outcome"], "failed", "{failed}");
    assert!(
        failed["error"]
            .as_str()
            .is_some_and(|message| message.contains("require a ready Linux session box")),
        "{failed}"
    );
    let after = binding(&mounted, sid).await?;
    assert_eq!(after.last_prompt, before.last_prompt);
    assert_eq!(after.owner, before.owner);
    let launches = launches(&mounted, sid)?;
    assert_eq!(launches.len(), 1);
    let _ = prompt_sequence(&mounted, &launches, &[0])?;
    let control = mounted
        .fixture
        .profile
        .as_ref()
        .ok_or("missing profile control")?;
    assert_eq!(control.ensures.load(Ordering::SeqCst), 4);
    mounted.host.shutdown().await;
    Ok(())
}
