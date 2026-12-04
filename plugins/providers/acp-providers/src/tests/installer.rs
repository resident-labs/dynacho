use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dyna_accounts_contracts::{
    PendingSignIn, SIGNIN_CANCEL, SIGNIN_PENDING, SIGNIN_START, SignInPendingRes, SignInStep,
};
use serde_json::{Value, json};

use super::*;
use crate::agy::AgyVendor;
use crate::api;
use crate::installer::{InstallSpec, agy_install_spec, clean_progress_line, vibe_install_spec};
use crate::manifest::TOPIC_UI_UPDATED;
use crate::vibe::VibeVendor;

fn attach_notifier(state: &AgentCliState, host: &Arc<FakeHost>) {
    let emit_host = Arc::clone(host);
    state.set_ui_notifier(Arc::new(move |reason| {
        let emit_host = Arc::clone(&emit_host);
        Box::pin(async move {
            let _ = emit_host
                .emit(TOPIC_UI_UPDATED, json!({ "reason": reason }))
                .await;
        })
    }));
}

fn write_executable(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn fake_agy_install_spec(target: &Path) -> InstallSpec {
    let script = format!(
        "echo '\x1b[32m⠋ Downloading Antigravity CLI…\x1b[0m'\n\
         cat <<'EOF' > '{target}'\n\
         #!/bin/sh\n\
         if [ \"$1\" = \"acp\" ] && [ \"$2\" = \"--help\" ]; then exit 0; fi\n\
         echo 'https://accounts.google.com/o/oauth2/auth?response_type=code&state=st_inst&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback'\n\
         read line\n\
         exit 0\n\
         EOF\n\
         chmod +x '{target}'\n\
         echo '✓ Installed Antigravity CLI'\n",
        target = target.display()
    );
    InstallSpec {
        program: "sh".to_owned(),
        args: vec!["-c".to_owned(), script],
        env: Vec::new(),
        remove_existing: true,
    }
}

fn fake_vibe_install_spec(target: &Path) -> InstallSpec {
    let script = format!(
        "echo '⠙ Installing mistral-vibe…'\n\
         cat <<'EOF' > '{target}'\n\
         #!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo 'vibe-acp 3.1.5'; exit 0; fi\n\
         read line1\n\
         echo '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"protocolVersion\":1}}}}'\n\
         read line2\n\
         echo '{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"_meta\":{{\"browser-auth-delegated\":{{\"attemptId\":\"att_inst\",\"signInUrl\":\"https://console.mistral.ai/vibe/login?id=2\"}}}}}}}}'\n\
         read line3\n\
         echo '{{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{{\"status\":\"completed\"}}}}'\n\
         EOF\n\
         chmod +x '{target}'\n",
        target = target.display()
    );
    InstallSpec {
        program: "sh".to_owned(),
        args: vec!["-c".to_owned(), script],
        env: Vec::new(),
        remove_existing: false,
    }
}

async fn wait_for_step(
    state: &AgentCliState,
    host: &FakeHost,
    predicate: impl Fn(&SignInStep) -> bool,
) -> Option<PendingSignIn> {
    for _ in 0..200 {
        let snap: SignInPendingRes = decode(
            api::dispatch(state, host, SIGNIN_PENDING, Value::Null)
                .await
                .unwrap(),
        )
        .unwrap();
        if let Some(pending) = snap.pending
            && predicate(&pending.step)
        {
            return Some(pending);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    None
}

fn ui_event_reasons(host: &FakeHost) -> Vec<String> {
    host.events
        .lock()
        .unwrap()
        .iter()
        .filter(|(topic, _)| topic == TOPIC_UI_UPDATED)
        .filter_map(|(_, data)| data["reason"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn missing_agy_runs_installer_and_transitions_into_oauth_signin() {
    let dir = temp_data_dir("agy-auto-install");
    let target = dir.join("cli/bin/agy");
    let vendor: Arc<dyn AcpVendor> = Arc::new(
        AgyVendor::new(target.clone(), "dyna-agy-hook")
            .with_install_spec(fake_agy_install_spec(&target)),
    );
    let state = AgentCliState::new(dir, vec![vendor], crate::tests::test_process_runtime());
    let host = Arc::new(FakeHost::new());
    attach_notifier(&state, &host);

    let started: PendingSignIn = decode(
        api::dispatch(
            &state,
            &*host,
            SIGNIN_START,
            json!({ "provider_id": "antigravity" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        started.step,
        SignInStep::Installing { ref title, error: None, .. } if title == "Installing Antigravity CLI…"
    ));

    let transitioned = wait_for_step(&state, &host, |step| {
        matches!(step, SignInStep::OAuthLink { .. })
    })
    .await
    .expect("install should transition into OAuthLink");
    assert_eq!(transitioned.provider_id, "antigravity");
    let reasons = ui_event_reasons(&host);
    assert!(
        reasons.iter().any(|r| r == "cli_install_progress"),
        "{reasons:?}"
    );
    assert!(
        reasons.iter().any(|r| r == "cli_install_finished"),
        "{reasons:?}"
    );
}

#[tokio::test]
async fn outdated_agy_without_acp_is_replaced_and_transitions_into_signin() {
    let dir = temp_data_dir("agy-upgrade");
    let target = dir.join("cli/bin/agy");
    write_executable(
        &target,
        "#!/bin/sh\necho 'unknown subcommand acp' >&2\nexit 1\n",
    );
    let vendor: Arc<dyn AcpVendor> = Arc::new(
        AgyVendor::new(target.clone(), "dyna-agy-hook")
            .with_install_spec(fake_agy_install_spec(&target)),
    );
    let state = AgentCliState::new(dir, vec![vendor], crate::tests::test_process_runtime());
    let host = Arc::new(FakeHost::new());
    attach_notifier(&state, &host);

    let started: PendingSignIn = decode(
        api::dispatch(
            &state,
            &*host,
            SIGNIN_START,
            json!({ "provider_id": "antigravity" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(started.step, SignInStep::Installing { .. }));

    let transitioned = wait_for_step(&state, &host, |step| {
        matches!(step, SignInStep::OAuthLink { .. })
    })
    .await
    .expect("outdated agy should be replaced and transition into OAuthLink");
    assert_eq!(transitioned.provider_id, "antigravity");
}

#[tokio::test]
async fn missing_vibe_runs_installer_and_transitions_into_browser_poll() {
    let dir = temp_data_dir("vibe-auto-install");
    let target = dir.join("cli/bin/vibe-acp");
    let vendor: Arc<dyn AcpVendor> = Arc::new(
        VibeVendor::new(target.clone()).with_install_spec(fake_vibe_install_spec(&target)),
    );
    let state = AgentCliState::new(dir, vec![vendor], crate::tests::test_process_runtime());
    let host = Arc::new(FakeHost::new());
    attach_notifier(&state, &host);

    let started: PendingSignIn = decode(
        api::dispatch(
            &state,
            &*host,
            SIGNIN_START,
            json!({ "provider_id": "mistral-vibe" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        started.step,
        SignInStep::Installing { ref title, error: None, .. } if title == "Installing Mistral Vibe CLI…"
    ));

    let transitioned = wait_for_step(&state, &host, |step| {
        matches!(step, SignInStep::BrowserPoll { .. })
    })
    .await
    .expect("install should transition into BrowserPoll");
    assert_eq!(transitioned.attempt_id, "att_inst");
    assert!(
        ui_event_reasons(&host)
            .iter()
            .any(|r| r == "cli_install_finished")
    );
}

#[tokio::test]
async fn failed_installer_sets_clear_error_and_emits_ui_updated() {
    let dir = temp_data_dir("agy-install-fail");
    let target = dir.join("cli/bin/agy");
    let spec = InstallSpec {
        program: "sh".to_owned(),
        args: vec![
            "-c".to_owned(),
            "echo '\x1b[31mNetwork unreachable while downloading CLI\x1b[0m' >&2; exit 22"
                .to_owned(),
        ],
        env: Vec::new(),
        remove_existing: true,
    };
    let vendor: Arc<dyn AcpVendor> =
        Arc::new(AgyVendor::new(target, "dyna-agy-hook").with_install_spec(spec));
    let state = AgentCliState::new(dir, vec![vendor], crate::tests::test_process_runtime());
    let host = Arc::new(FakeHost::new());
    attach_notifier(&state, &host);

    let _ = api::dispatch(
        &state,
        &*host,
        SIGNIN_START,
        json!({ "provider_id": "antigravity" }),
    )
    .await
    .unwrap();

    let failed = wait_for_step(&state, &host, |step| {
        matches!(step, SignInStep::Installing { error: Some(_), .. })
    })
    .await
    .expect("failed installer should report error");
    let SignInStep::Installing { title, error, .. } = failed.step else {
        panic!("expected Installing step");
    };
    assert_eq!(title, "Couldn't install Antigravity CLI");
    assert_eq!(
        error.as_deref(),
        Some("Network unreachable while downloading CLI")
    );
    assert!(
        ui_event_reasons(&host)
            .iter()
            .any(|r| r == "cli_install_failed")
    );
}

#[tokio::test]
async fn signin_cancel_aborts_in_progress_install_and_clears_pending() {
    let dir = temp_data_dir("agy-install-cancel");
    let target = dir.join("cli/bin/agy");
    let spec = InstallSpec {
        program: "sh".to_owned(),
        args: vec!["-c".to_owned(), "echo 'Downloading…'; sleep 30".to_owned()],
        env: Vec::new(),
        remove_existing: true,
    };
    let vendor: Arc<dyn AcpVendor> =
        Arc::new(AgyVendor::new(target, "dyna-agy-hook").with_install_spec(spec));
    let state = AgentCliState::new(dir, vec![vendor], crate::tests::test_process_runtime());
    let host = Arc::new(FakeHost::new());
    attach_notifier(&state, &host);

    let started: PendingSignIn = decode(
        api::dispatch(
            &state,
            &*host,
            SIGNIN_START,
            json!({ "provider_id": "antigravity" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let _ = api::dispatch(
        &state,
        &*host,
        SIGNIN_CANCEL,
        json!({ "attempt_id": started.attempt_id }),
    )
    .await
    .unwrap();

    let snap: SignInPendingRes = decode(
        api::dispatch(&state, &*host, SIGNIN_PENDING, Value::Null)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(snap.pending.is_none());
}

#[test]
fn official_agy_install_spec_uses_documented_script_and_isolated_env() {
    let data = PathBuf::from("/var/lib/dynacho/agent-cli");
    let bin_dir = "/var/lib/dynacho/agent-cli/cli/bin";
    let home_dir = "/var/lib/dynacho/agent-cli/cli/home";

    let agy = agy_install_spec(&data, &data.join("cli/bin/agy"));
    assert_eq!(agy.program, "bash");
    assert_eq!(&agy.args[..3], ["-o", "pipefail", "-c"]);
    assert!(
        agy.args
            .iter()
            .any(|a| a.contains("https://antigravity.google/cli/install.sh"))
    );
    assert!(agy.args.iter().any(|a| a.contains("--dir")));
    assert!(agy.args.iter().any(|a| a == bin_dir));
    assert!(agy.remove_existing);
    assert!(agy.env.iter().any(|(k, v)| k == "HOME" && v == home_dir));
    assert!(
        agy.env
            .iter()
            .any(|(k, v)| k == "PATH" && v.starts_with(bin_dir))
    );
}

#[test]
fn official_vibe_install_spec_uses_documented_script_and_isolated_env() {
    let data = PathBuf::from("/var/lib/dynacho/agent-cli");
    let bin_dir = "/var/lib/dynacho/agent-cli/cli/bin";
    let home_dir = "/var/lib/dynacho/agent-cli/cli/home";

    let vibe = vibe_install_spec(&data, &data.join("cli/bin/vibe-acp"));
    assert_eq!(vibe.program, "bash");
    assert_eq!(&vibe.args[..3], ["-o", "pipefail", "-c"]);
    assert!(
        vibe.args
            .iter()
            .any(|a| a.contains("https://mistral.ai/vibe/install.sh"))
    );
    assert!(vibe.env.iter().any(|(k, v)| k == "HOME" && v == home_dir));
    assert!(
        vibe.env
            .iter()
            .any(|(k, v)| k == "UV_TOOL_BIN_DIR" && v == bin_dir)
    );
    assert!(
        vibe.env
            .iter()
            .any(|(k, v)| k == "UV_INSTALL_DIR" && v == bin_dir)
    );
    assert!(
        vibe.env
            .iter()
            .any(|(k, v)| k == "PATH" && v.starts_with(bin_dir))
    );
}

#[test]
fn clean_progress_line_strips_ansi_carriage_returns_and_spinners() {
    assert_eq!(
        clean_progress_line("\x1b[36m⠋ Downloading 50%\x1b[0m"),
        Some("Downloading 50%".to_owned())
    );
    assert_eq!(
        clean_progress_line("old\r\x1b[2K✓ Done installing"),
        Some("Done installing".to_owned())
    );
    assert_eq!(clean_progress_line("   \x1b[0m⠋  "), None);
}

struct FakeProbeGuard {
    done_rx: tokio::sync::watch::Receiver<Option<bool>>,
}

impl runtime_process::ProcessGuard for FakeProbeGuard {
    fn kill(&self) -> runtime_process::ProcessFuture<'_, std::io::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn wait(&self) -> runtime_process::ProcessFuture<'_, std::io::Result<bool>> {
        let mut rx = self.done_rx.clone();
        Box::pin(async move {
            let _ = rx.wait_for(Option::is_some).await;
            Ok(rx.borrow().unwrap_or(false))
        })
    }
}

struct FakeProbeRuntime {
    write_bytes: usize,
    keep_stdout_open: bool,
    held_writer: std::sync::Mutex<Option<tokio::io::DuplexStream>>,
}

impl runtime_process::ProcessRuntime for FakeProbeRuntime {
    fn spawn(
        &self,
        _spec: runtime_process::ProcessSpawnSpec,
    ) -> runtime_process::ProcessFuture<
        '_,
        Result<runtime_process::AgentProcess, runtime_process::ProcessError>,
    > {
        let (stdin_w, _stdin_r) = tokio::io::duplex(64);
        let (mut stdout_w, stdout_r) = tokio::io::duplex(4096);
        let (done_tx, done_rx) = tokio::sync::watch::channel(None);
        if self.keep_stdout_open {
            let _ = done_tx.send(Some(true));
            *self.held_writer.lock().unwrap() = Some(stdout_w);
        } else {
            let write_bytes = self.write_bytes;
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let payload = vec![b'x'; write_bytes];
                let _ = stdout_w.write_all(&payload).await;
                let _ = done_tx.send(Some(true));
                drop(stdout_w);
            });
        }
        let guard = Arc::new(FakeProbeGuard { done_rx });
        Box::pin(async move {
            Ok(runtime_process::AgentProcess {
                stdin: Box::new(stdin_w),
                stdout: Box::new(stdout_r),
                stderr: None,
                guard,
            })
        })
    }
}

fn write_dummy_executable(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

#[tokio::test]
async fn version_check_succeeds_when_stdout_stays_open() {
    let dir = temp_data_dir("installer-probe-open-stdout");
    let bin = write_dummy_executable(&dir, "cli");
    let runtime = FakeProbeRuntime {
        write_bytes: 0,
        keep_stdout_open: true,
        held_writer: std::sync::Mutex::new(None),
    };
    let ok = tokio::time::timeout(
        Duration::from_secs(2),
        crate::installer::is_binary_supported(&runtime, &bin, &["--version"], &dir),
    )
    .await
    .expect("probe must not wait for inherited stdout EOF");
    assert!(ok);
}

#[tokio::test]
async fn version_check_drains_large_stdout_before_exit() {
    let dir = temp_data_dir("installer-probe-large-stdout");
    let bin = write_dummy_executable(&dir, "cli");
    let runtime = FakeProbeRuntime {
        write_bytes: 256 * 1024,
        keep_stdout_open: false,
        held_writer: std::sync::Mutex::new(None),
    };
    let ok = tokio::time::timeout(
        Duration::from_secs(2),
        crate::installer::is_binary_supported(&runtime, &bin, &["--version"], &dir),
    )
    .await
    .expect("probe must drain large stdout without blocking");
    assert!(ok);
}
