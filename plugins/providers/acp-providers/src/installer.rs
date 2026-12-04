use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_accounts_contracts::{PendingSignIn, SignInStep};
use runtime_process::{AgentProcess, ProcessRuntime, ProcessSpawnSpec};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

use crate::host::{HostError, HostFuture, random_hex};

pub const AGY_CHECK_ARGS: &[&str] = &["acp", "--help"];
pub const VIBE_CHECK_ARGS: &[&str] = &["--version"];
pub const CLAUDE_CHECK_ARGS: &[&str] = &["--version"];
const VERSION_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const STARTING_STATUS: &str = "Starting installer…";
const CHECK_DROPPED_ENV: [&str; 7] = [
    "HOME",
    "GEMINI_HOME",
    "VIBE_HOME",
    "CLAUDE_CONFIG_DIR",
    "TMPDIR",
    "AGY_CLI_DISABLE_AUTO_UPDATE",
    "DISABLE_AUTOUPDATER",
];

pub type UiNotifier = Arc<dyn Fn(String) -> HostFuture<'static, ()> + Send + Sync>;
pub type OnInstalled = Box<dyn FnOnce() -> HostFuture<'static, Result<(), HostError>> + Send>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallSpec {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub remove_existing: bool,
}

pub struct InstallRequest {
    pub provider_id: String,
    pub cli_name: String,
    pub binary_path: PathBuf,
    pub check_args: &'static [&'static str],
    pub data_dir: PathBuf,
    pub reconnect_account_id: Option<String>,
    pub spec: InstallSpec,
    pub runtime: Arc<dyn ProcessRuntime>,
    pub notifier: Option<UiNotifier>,
    pub on_installed: OnInstalled,
}

#[derive(Default)]
struct SharedState {
    snapshot: Mutex<Option<PendingSignIn>>,
}

#[derive(Default)]
pub struct InstallManager {
    shared: Arc<SharedState>,
    task: AsyncMutex<Option<(String, JoinHandle<()>)>>,
}

impl InstallManager {
    pub fn pending(&self) -> Option<PendingSignIn> {
        self.shared
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub async fn start(&self, req: InstallRequest) -> Result<PendingSignIn, HostError> {
        let attempt_id = format!("install_{}_{}", req.provider_id, random_hex(6)?);
        let mut guard = self.task.lock().await;
        if let Some((_, handle)) = guard.take() {
            handle.abort();
        }
        let pending = PendingSignIn {
            attempt_id: attempt_id.clone(),
            provider_id: req.provider_id.clone(),
            reconnect_account_id: req.reconnect_account_id.clone(),
            step: SignInStep::Installing {
                title: format!("Installing {}…", req.cli_name),
                status: STARTING_STATUS.to_owned(),
                error: None,
            },
        };
        *self
            .shared
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(pending.clone());
        let shared = Arc::clone(&self.shared);
        let task_id = attempt_id.clone();
        let handle = tokio::spawn(async move {
            run_install_task(shared, task_id, req).await;
        });
        *guard = Some((attempt_id, handle));
        Ok(pending)
    }

    pub async fn cancel(&self, attempt_id: &str) -> bool {
        let mut guard = self.task.lock().await;
        if guard.as_ref().is_some_and(|(id, _)| id == attempt_id)
            && let Some((_, handle)) = guard.take()
        {
            handle.abort();
        }
        clear_if_matches(&self.shared, attempt_id)
    }

    pub async fn cancel_all(&self) {
        let mut guard = self.task.lock().await;
        if let Some((_, handle)) = guard.take() {
            handle.abort();
        }
        *self
            .shared
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
}

pub fn is_binary_installed(path: &Path) -> bool {
    if path.components().count() > 1 {
        return is_executable_file(path);
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| is_executable_file(&dir.join(path)))
}

pub(crate) fn version_check_env(
    base_env: &[(String, String)],
    data_dir: &Path,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    for (key, value) in base_env {
        let upper = key.to_ascii_uppercase();
        if CHECK_DROPPED_ENV.contains(&upper.as_str()) {
            continue;
        }
        env.push((key.clone(), value.clone()));
    }
    let home = data_dir.join("cli").join("home").to_string_lossy().into_owned();
    let tmp = data_dir.join("cli").join("tmp").to_string_lossy().into_owned();
    env.push(("HOME".to_owned(), home.clone()));
    env.push(("GEMINI_HOME".to_owned(), home.clone()));
    env.push(("VIBE_HOME".to_owned(), home.clone()));
    env.push(("CLAUDE_CONFIG_DIR".to_owned(), home));
    env.push(("TMPDIR".to_owned(), tmp));
    env.push(("AGY_CLI_DISABLE_AUTO_UPDATE".to_owned(), "true".to_owned()));
    env.push(("DISABLE_AUTOUPDATER".to_owned(), "1".to_owned()));
    env
}

pub async fn is_binary_supported(
    runtime: &dyn ProcessRuntime,
    path: &Path,
    check_args: &[&str],
    data_dir: &Path,
) -> bool {
    if !is_binary_installed(path) {
        return false;
    }
    let Some(proc) = spawn_version_check(runtime, path, check_args, data_dir).await else {
        return false;
    };
    drop(proc.stdin);
    let mut stdout = proc.stdout;
    let drain = async {
        let _ = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await;
    };
    let waited = tokio::time::timeout(VERSION_CHECK_TIMEOUT, async {
        let (res, ()) = tokio::join!(proc.guard.wait(), drain);
        res
    })
    .await;
    match waited {
        Ok(Ok(true)) => true,
        _ => {
            let _ = proc.guard.kill().await;
            false
        }
    }
}

async fn spawn_version_check(
    runtime: &dyn ProcessRuntime,
    path: &Path,
    check_args: &[&str],
    data_dir: &Path,
) -> Option<AgentProcess> {
    let _ = create_private_dir(&data_dir.join("cli").join("home"));
    let _ = create_private_dir(&data_dir.join("cli").join("tmp"));
    let base_env: Vec<(String, String)> = std::env::vars().collect();
    let env = version_check_env(&base_env, data_dir);
    let args: Vec<String> = check_args.iter().map(|s| (*s).to_owned()).collect();
    for attempt in 0..5 {
        let spec = ProcessSpawnSpec {
            program: path.to_path_buf(),
            args: args.clone(),
            env: env.clone(),
            clear_env: true,
            cwd: None,
            capture_stderr: false,
        };
        match runtime.spawn(spec).await {
            Ok(proc) => return Some(proc),
            Err(err) if err.code == "process_busy" && attempt < 4 => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(_) => return None,
        }
    }
    None
}

pub fn agy_install_spec(data_dir: &Path, binary_path: &Path) -> InstallSpec {
    let cli_root = data_dir.join("cli");
    let bin_dir = target_bin_dir(data_dir, binary_path);
    let home_dir = cli_root.join("home");
    InstallSpec {
        program: "bash".to_owned(),
        args: vec![
            "-o".to_owned(),
            "pipefail".to_owned(),
            "-c".to_owned(),
            "curl -fsSL https://antigravity.google/cli/install.sh | bash -s -- --dir \"$1\""
                .to_owned(),
            "_".to_owned(),
            bin_dir.to_string_lossy().into_owned(),
        ],
        env: vec![
            ("HOME".to_owned(), home_dir.to_string_lossy().into_owned()),
            ("PATH".to_owned(), prepend_path(&bin_dir)),
        ],
        remove_existing: true,
    }
}

pub fn vibe_install_spec(data_dir: &Path, binary_path: &Path) -> InstallSpec {
    let cli_root = data_dir.join("cli");
    let bin_dir = target_bin_dir(data_dir, binary_path);
    let home_dir = cli_root.join("home");
    let bin_str = bin_dir.to_string_lossy().into_owned();
    InstallSpec {
        program: "bash".to_owned(),
        args: vec![
            "-o".to_owned(),
            "pipefail".to_owned(),
            "-c".to_owned(),
            "curl -LsSf https://mistral.ai/vibe/install.sh | bash".to_owned(),
        ],
        env: vec![
            ("HOME".to_owned(), home_dir.to_string_lossy().into_owned()),
            ("UV_TOOL_BIN_DIR".to_owned(), bin_str.clone()),
            (
                "UV_TOOL_DIR".to_owned(),
                cli_root.join("uv-tools").to_string_lossy().into_owned(),
            ),
            (
                "UV_PYTHON_INSTALL_DIR".to_owned(),
                cli_root.join("uv-python").to_string_lossy().into_owned(),
            ),
            (
                "UV_CACHE_DIR".to_owned(),
                cli_root.join("uv-cache").to_string_lossy().into_owned(),
            ),
            ("UV_INSTALL_DIR".to_owned(), bin_str),
            ("PATH".to_owned(), prepend_path(&bin_dir)),
        ],
        remove_existing: false,
    }
}

pub fn claude_install_spec(data_dir: &Path, binary_path: &Path) -> InstallSpec {
    let cli_root = data_dir.join("cli");
    let bin_dir = target_bin_dir(data_dir, binary_path);
    let home_dir = cli_root.join("home");
    let target = binary_path.to_string_lossy().into_owned();
    InstallSpec {
        program: "bash".to_owned(),
        args: vec![
            "-o".to_owned(),
            "pipefail".to_owned(),
            "-c".to_owned(),
            "curl -fsSL https://claude.ai/install.sh | bash && if [ ! -x \"$1\" ] && [ -x \"$HOME/.local/bin/claude\" ]; then cp \"$HOME/.local/bin/claude\" \"$1\" && chmod 755 \"$1\"; fi"
                .to_owned(),
            "_".to_owned(),
            target,
        ],
        env: vec![
            ("HOME".to_owned(), home_dir.to_string_lossy().into_owned()),
            ("PATH".to_owned(), prepend_path(&bin_dir)),
        ],
        remove_existing: false,
    }
}

pub fn clean_progress_line(raw: &str) -> Option<String> {
    let stripped = strip_ansi(raw);
    let segment = stripped
        .rsplit('\r')
        .map(str::trim)
        .find(|s| !s.is_empty())?;
    let cleaned = segment
        .trim_start_matches(|c: char| is_spinner_glyph(c) || c.is_whitespace())
        .trim();
    if cleaned.is_empty() {
        return None;
    }
    let single_line: String = cleaned
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    let trimmed = single_line.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

async fn run_install_task(shared: Arc<SharedState>, attempt_id: String, req: InstallRequest) {
    if let Err(msg) =
        prepare_install_dirs(&req.data_dir, &req.binary_path, req.spec.remove_existing)
    {
        fail_install(&shared, &attempt_id, &req.cli_name, &req.notifier, msg).await;
        return;
    }
    let proc = match spawn_installer(&*req.runtime, &req.spec).await {
        Ok(spawned) => spawned,
        Err(msg) => {
            fail_install(&shared, &attempt_id, &req.cli_name, &req.notifier, msg).await;
            return;
        }
    };
    drop(proc.stdin);
    let stderr = match proc.stderr {
        Some(err) => err,
        None => {
            let _ = proc.guard.kill().await;
            fail_install(
                &shared,
                &attempt_id,
                &req.cli_name,
                &req.notifier,
                "Installer stderr unavailable.".to_owned(),
            )
            .await;
            return;
        }
    };
    let (last_line, last_stderr) =
        stream_install_output(&shared, &attempt_id, &req.notifier, proc.stdout, stderr).await;
    match proc.guard.wait().await {
        Ok(true) => finish_install(&shared, &attempt_id, req).await,
        Ok(false) => {
            let msg = last_stderr
                .or(last_line)
                .unwrap_or_else(|| "Installer exited with a non-zero status.".to_owned());
            fail_install(&shared, &attempt_id, &req.cli_name, &req.notifier, msg).await;
        }
        Err(err) => {
            fail_install(
                &shared,
                &attempt_id,
                &req.cli_name,
                &req.notifier,
                format!("Installer process failed: {err}"),
            )
            .await;
        }
    }
}

async fn finish_install(shared: &SharedState, attempt_id: &str, req: InstallRequest) {
    if !is_binary_supported(&*req.runtime, &req.binary_path, req.check_args, &req.data_dir).await {
        let msg = format!(
            "Installer finished, but the CLI at {} is missing or unsupported.",
            req.binary_path.display()
        );
        fail_install(shared, attempt_id, &req.cli_name, &req.notifier, msg).await;
        return;
    }
    if update_status(shared, attempt_id, "Starting sign-in…") {
        notify(&req.notifier, "cli_install_progress").await;
    }
    match (req.on_installed)().await {
        Ok(()) => {
            clear_if_matches(shared, attempt_id);
            notify(&req.notifier, "cli_install_finished").await;
        }
        Err(err) => {
            fail_install(
                shared,
                attempt_id,
                &req.cli_name,
                &req.notifier,
                err.message,
            )
            .await;
        }
    }
}

async fn stream_install_output<R1: AsyncRead + Unpin, R2: AsyncRead + Unpin>(
    shared: &SharedState,
    attempt_id: &str,
    notifier: &Option<UiNotifier>,
    stdout: R1,
    stderr: R2,
) -> (Option<String>, Option<String>) {
    let mut out_lines = BufReader::new(stdout).lines();
    let mut err_lines = BufReader::new(stderr).lines();
    let mut out_open = true;
    let mut err_open = true;
    let mut last_line = None;
    let mut last_stderr = None;
    while out_open || err_open {
        let next = tokio::select! {
            res = out_lines.next_line(), if out_open => (false, res),
            res = err_lines.next_line(), if err_open => (true, res),
        };
        let (is_err, line) = match next {
            (is_err, Ok(Some(line))) => (is_err, line),
            (false, _) => {
                out_open = false;
                continue;
            }
            (true, _) => {
                err_open = false;
                continue;
            }
        };
        if let Some(cleaned) = clean_progress_line(&line) {
            if is_err {
                last_stderr = Some(cleaned.clone());
            }
            last_line = Some(cleaned.clone());
            if update_status(shared, attempt_id, &cleaned) {
                notify(notifier, "cli_install_progress").await;
            }
        }
    }
    (last_line, last_stderr)
}

fn prepare_install_dirs(
    data_dir: &Path,
    binary_path: &Path,
    remove_existing: bool,
) -> Result<(), String> {
    let bin_dir = target_bin_dir(data_dir, binary_path);
    let home_dir = data_dir.join("cli").join("home");
    if bin_dir.starts_with(data_dir) {
        create_private_dir(&bin_dir)?;
    } else {
        fs::create_dir_all(&bin_dir)
            .map_err(|err| format!("Could not create {}: {err}", bin_dir.display()))?;
    }
    create_private_dir(&home_dir)?;
    if remove_existing {
        let _ = fs::remove_file(binary_path);
    }
    Ok(())
}

async fn spawn_installer(
    runtime: &dyn ProcessRuntime,
    spec: &InstallSpec,
) -> Result<AgentProcess, String> {
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| {
            !matches!(k.as_str(), "GEMINI_HOME" | "VIBE_HOME" | "CLAUDE_CONFIG_DIR")
                && !spec.env.iter().any(|(sk, _)| sk == k)
        })
        .collect();
    env.extend(spec.env.iter().cloned());
    runtime
        .spawn(ProcessSpawnSpec {
            program: PathBuf::from(&spec.program),
            args: spec.args.clone(),
            env,
            clear_env: true,
            cwd: None,
            capture_stderr: true,
        })
        .await
        .map_err(|err| format!("Could not start installer: {err}"))
}

fn target_bin_dir(data_dir: &Path, binary_path: &Path) -> PathBuf {
    binary_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| data_dir.join("cli").join("bin"))
}

fn prepend_path(bin_dir: &Path) -> String {
    let bin = bin_dir.to_string_lossy();
    match std::env::var("PATH") {
        Ok(existing) if !existing.is_empty() => format!("{bin}:{existing}"),
        _ => bin.into_owned(),
    }
}

fn create_private_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path)
        .map_err(|err| format!("Could not create {}: {err}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn update_status(shared: &SharedState, attempt_id: &str, new_status: &str) -> bool {
    let mut guard = shared.snapshot.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pending) = guard.as_mut() else {
        return false;
    };
    if pending.attempt_id != attempt_id {
        return false;
    }
    if let SignInStep::Installing { status, .. } = &mut pending.step
        && status != new_status
    {
        *status = new_status.to_owned();
        return true;
    }
    false
}

async fn fail_install(
    shared: &SharedState,
    attempt_id: &str,
    cli_name: &str,
    notifier: &Option<UiNotifier>,
    message: String,
) {
    let failed_title = format!("Couldn't install {cli_name}");
    let updated = {
        let mut guard = shared.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pending) = guard.as_mut() else {
            return;
        };
        if pending.attempt_id != attempt_id {
            return;
        }
        if let SignInStep::Installing { title, error, .. } = &mut pending.step {
            *title = failed_title;
            *error = Some(message);
            true
        } else {
            false
        }
    };
    if updated {
        notify(notifier, "cli_install_failed").await;
    }
}

fn clear_if_matches(shared: &SharedState, attempt_id: &str) -> bool {
    let mut guard = shared.snapshot.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|p| p.attempt_id == attempt_id) {
        *guard = None;
        return true;
    }
    false
}

async fn notify(notifier: &Option<UiNotifier>, reason: &str) {
    if let Some(cb) = notifier {
        cb(reason.to_owned()).await;
    }
}

fn strip_ansi(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        skip_escape(&mut chars);
    }
    out
}

fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek().copied() {
        Some('[') => {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
        Some(']') => {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '\x07' || (c == '\x1b' && chars.peek() == Some(&'\\')) {
                    if c == '\x1b' {
                        chars.next();
                    }
                    break;
                }
            }
        }
        Some(_) => {
            chars.next();
        }
        None => {}
    }
}

fn is_spinner_glyph(c: char) -> bool {
    matches!(
        c,
        '⠋' | '⠙'
            | '⠹'
            | '⠸'
            | '⠼'
            | '⠴'
            | '⠦'
            | '⠧'
            | '⠇'
            | '⠏'
            | '✓'
            | '✔'
            | '✗'
            | '✘'
    )
}
