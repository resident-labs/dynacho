use std::io::{self, ErrorKind, Write};

use dyna_acp_providers::vibe::PROVIDER_ID as VIBE;
use nacho_contracts::tools::ListToolsRes;

use super::*;

const MODEL: &str = "mistral-large-4-0";
const TOGGLE_OFF: &str = "List the direct sessions, marker Vibe-Toggle-Off-19.";

#[tokio::test]
async fn mounted_vibe_lists_and_calls_direct_tools_after_disabling_codemode() -> TestResult {
    if !jq_available().await? {
        // Write past libtest's capture so the skip is visible even in a passing suite.
        writeln!(
            io::stderr().lock(),
            "Skipping mounted_vibe_lists_and_calls_direct_tools_after_disabling_codemode: jq not found on PATH"
        )?;
        return Ok(());
    }
    let script = include_str!("vibe_toggle.sh");
    let (mounted, mut rx) = mount_case(Case::Normal, true, true, Some(script)).await?;
    register_vibe_account(&mounted).await?;
    let sid = &mounted.session_id;
    configure_cli_profile(&mounted, (VIBE, MODEL), Some(true)).await?;
    say(&mounted, &mut rx, sid, NARROW).await?;
    let narrow = owner(&mounted, sid).await?;
    assert_eq!(narrow.provider_id, VIBE);
    assert_admitted_mode(&mounted, Some("code_exec")).await?;

    configure_cli_profile(&mounted, (VIBE, MODEL), Some(false)).await?;
    say(&mounted, &mut rx, sid, TOGGLE_OFF).await?;
    let ordinary = owner(&mounted, sid).await?;
    assert_eq!(ordinary.provider_id, VIBE);
    assert_ne!(narrow.native_session_id, ordinary.native_session_id);
    assert_admitted_mode(&mounted, None).await?;

    let expected = ordinary_catalog(&mounted).await?;
    let probes = read_probes(&mounted)?;
    let [
        first,
        first_agent,
        first_prompt,
        second,
        second_agent,
        second_prompt,
    ] = probes.as_slice()
    else {
        panic!(
            "unexpected sanitized Vibe event sequence ({} events)",
            probes.len()
        );
    };
    assert_launches(sid, [first, second], [first_agent, second_agent]);
    assert_catalog([first, first_prompt], &["code_exec".to_owned()]);
    assert_catalog([second, second_prompt], &expected);
    assert_eq!(first_prompt["session_id"], narrow.native_session_id);
    assert_eq!(second_prompt["session_id"], ordinary.native_session_id);
    assert_eq!(
        first_prompt["direct_call"],
        json!({"status": 200, "denied": true, "is_error": null})
    );
    assert_eq!(
        second_prompt["direct_call"],
        json!({"status": 200, "denied": false, "is_error": false})
    );
    assert_eq!(second_prompt["reason"], true);
    assert_eq!(second_prompt["ordinary_current"], 1);
    mounted.host.shutdown().await;
    Ok(())
}

async fn jq_available() -> TestResult<bool> {
    match Command::new("jq").arg("--version").output().await {
        Ok(output) if output.status.success() => Ok(true),
        Ok(output) => Err(format!("jq --version failed: {}", output.status).into()),
        Err(err) => {
            // A missing interpreter can also cause NotFound. Only skip if no PATH entry
            // exists, including broken symlinks (which symlink_metadata still sees).
            let missing = err.kind() == ErrorKind::NotFound
                && std::env::var_os("PATH").is_some_and(|path| {
                    std::env::split_paths(&path).all(|dir| {
                        std::fs::symlink_metadata(dir.join("jq")).is_err_and(|err| {
                            matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                        })
                    })
                });
            if missing {
                Ok(false)
            } else {
                Err(format!("could not run jq --version: {err}").into())
            }
        }
    }
}

async fn register_vibe_account(mounted: &Mounted) -> TestResult {
    let dir = mounted
        ._data
        .path()
        .join("agent-cli")
        .join(VIBE)
        .join("accounts")
        .join(ACCOUNT);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(".env"), "")?;
    write_account(mounted, UPSERT_ACCOUNT, json!({
        "id":ACCOUNT, "provider_id":VIBE, "label":"Vibe fixture", "identity":"vibe@local.test", "state":"active"
    })).await
}

async fn assert_admitted_mode(mounted: &Mounted, expected: Option<&str>) -> TestResult {
    let room_turn: KvGetRes = call(
        &mounted.host.kernel,
        services::STORAGE,
        "kv_get",
        json!({
            "namespace":"dyna_rooms_sess", "key":format!("last_binding/{}", mounted.session_id)
        }),
    )
    .await?;
    let turn = room_turn.value.ok_or("missing Rooms admission")?;
    assert_eq!(turn["route_provider"], VIBE);
    assert_eq!(turn["route_model"], MODEL);
    assert_eq!(turn["binding"]["account"], ACCOUNT);
    assert_eq!(turn["acp_direct_tool"].as_str(), expected);
    Ok(())
}

async fn ordinary_catalog(mounted: &Mounted) -> TestResult<Vec<String>> {
    let definitions: ListToolsRes = call(
        &mounted.host.kernel,
        services::TOOLS,
        "list_defs",
        json!({"session_id":mounted.session_id, "host_only":false}),
    )
    .await?;
    let mut names: Vec<_> = definitions
        .tools
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    names.sort_unstable();
    for required in ["session", "code_exec"] {
        assert!(
            names.iter().any(|name| name == required),
            "Dyna session does not register {required}"
        );
    }
    Ok(names)
}

fn read_probes(mounted: &Mounted) -> TestResult<Vec<Value>> {
    let data = std::fs::read_to_string(mounted._data.path().join("vibe-probe.jsonl"))?;
    Ok(data
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?)
}

fn assert_launches(sid: &str, [first, second]: [&Value; 2], agents: [&Value; 2]) {
    for launch in [first, second] {
        assert_eq!(launch["method"], "session/new");
        assert_eq!(launch["transport"], "http");
        assert_eq!(launch["server"], "sandbox");
        assert_eq!(launch["account"], ACCOUNT);
    }
    let endpoint = first["endpoint"].as_str().unwrap();
    assert!(endpoint.starts_with("http://127.0.0.1:"));
    assert!(endpoint.ends_with(&format!("/mcp/{sid}/sandbox")));
    assert_eq!(first["endpoint"], second["endpoint"]);
    assert_ne!(first["native"], second["native"]);
    assert!(
        first["fingerprint"] != second["fingerprint"],
        "CLI bearer did not rotate"
    );
    for (agent, launch) in agents.into_iter().zip([first, second]) {
        assert_eq!(agent["method"], "session/set_config_option");
        assert_eq!(agent["native"], launch["native"]);
        assert_eq!(agent["agent"], format!("dyna-{sid}"));
    }
}

fn assert_catalog(probes: [&Value; 2], names: &[String]) {
    assert_eq!(probes[1]["method"], "session/prompt");
    assert_eq!(probes[0]["native"], probes[1]["native"]);
    for probe in probes {
        assert_eq!(
            probe["catalog"]["status"], 200,
            "catalogue phase: {}",
            probe["method"]
        );
        assert_eq!(
            probe["catalog"]["names"],
            json!(names),
            "catalogue phase: {}",
            probe["method"]
        );
    }
}
