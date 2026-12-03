#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use dynacho_host::{OwnerBridgePlugin, build_git_router_with_upstream};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::task::JoinHandle;

const GITHUB_SERVICE: &str = "service.dyna_github";
const REPO: &str = "acme/widget";

struct GitAuthorization;

impl PluginInstance for GitAuthorization {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.git-authorization".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![GITHUB_SERVICE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(GITHUB_SERVICE)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            assert_eq!(service, GITHUB_SERVICE);
            assert_eq!(method, "authorize_git_http");
            let request: Value = input.parse_json()?;
            assert_eq!(request["repo"], REPO);
            assert_eq!(request["token"], "fixture-session-token");
            if request["op"] == "push" {
                assert_eq!(request["refs"], json!(["refs/heads/fixture-session"]));
            } else {
                assert_eq!(request["op"], "read");
                assert_eq!(request["refs"], json!([]));
            }
            Payload::json(&json!({ "status": "allow", "github_token": "fixture-upstream-token" }))
        })
    }
}

#[derive(Debug)]
struct PackRequest {
    path: String,
    encoding: Option<String>,
    length: usize,
}

struct Backend {
    root: PathBuf,
    requests: Mutex<Vec<PackRequest>>,
}

impl Backend {
    fn assert_clone_and_push_requests(&self) {
        let requests = self.requests.lock().unwrap();
        assert!(
            requests.iter().any(|req| {
                req.path.ends_with("/git-upload-pack") && req.encoding.as_deref() == Some("gzip")
            }),
            "{requests:?}"
        );
        let pushes: Vec<_> = requests
            .iter()
            .filter(|req| req.path.ends_with("/git-receive-pack"))
            .collect();
        assert_eq!(pushes.len(), 1, "{requests:?}");
        assert!(pushes[0].length > 1024, "{pushes:?}");
        assert!(
            matches!(pushes[0].encoding.as_deref(), None | Some("identity")),
            "{pushes:?}"
        );
        eprintln!("Git upstream POST requests: {requests:?}");
    }
}

async fn http_backend(State(backend): State<Arc<Backend>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, 1024 * 1024).await.unwrap();
    let encoding = parts.headers.get(header::CONTENT_ENCODING);
    if parts.method == axum::http::Method::POST {
        backend.requests.lock().unwrap().push(PackRequest {
            path: parts.uri.path().to_owned(),
            encoding: encoding.map(|value| value.to_str().unwrap().to_owned()),
            length: bytes.len(),
        });
    }
    let mut cmd = git_command(&backend.root);
    cmd.arg("http-backend")
        .env("GIT_PROJECT_ROOT", &backend.root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("PATH_INFO", parts.uri.path())
        .env("QUERY_STRING", parts.uri.query().unwrap_or_default())
        .env("REQUEST_METHOD", parts.method.as_str())
        .env("CONTENT_LENGTH", bytes.len().to_string())
        .env("REMOTE_USER", "fixture")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, var) in [
        ("content-type", "CONTENT_TYPE"),
        ("content-encoding", "HTTP_CONTENT_ENCODING"),
        ("git-protocol", "HTTP_GIT_PROTOCOL"),
    ] {
        if let Some(value) = parts.headers.get(name) {
            cmd.env(var, value.to_str().unwrap());
        }
    }
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let ((), output) = tokio::join!(
        async move { stdin.write_all(&bytes).await.unwrap() },
        child.wait_with_output()
    );
    let output = output.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    parse_cgi_response(&output.stdout)
}

fn parse_cgi_response(bytes: &[u8]) -> Response {
    let split = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    let mut builder = Response::builder();
    for line in std::str::from_utf8(&bytes[..split]).unwrap().lines() {
        let (name, value) = line.split_once(':').unwrap();
        let value = value.trim();
        if name.eq_ignore_ascii_case("status") {
            builder = builder.status(StatusCode::from_bytes(&value.as_bytes()[..3]).unwrap());
        } else {
            builder = builder.header(name, value);
        }
    }
    builder
        .body(Body::from(bytes[split + 4..].to_vec()))
        .unwrap()
}

fn git_command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .kill_on_drop(true);
    cmd
}

async fn git(dir: &Path, args: &[&str]) -> String {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        git_command(dir).args(args).output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

async fn seed(root: &Path) -> PathBuf {
    let bare = root.join("acme/widget.git");
    std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
    git(
        root,
        &[
            "init",
            "--bare",
            "--initial-branch=main",
            bare.to_str().unwrap(),
        ],
    )
    .await;
    let seed = root.join("seed");
    std::fs::create_dir(&seed).unwrap();
    git(&seed, &["init", "--initial-branch=main"]).await;
    std::fs::write(seed.join("README"), "initial contents\n").unwrap();
    git(&seed, &["add", "README"]).await;
    git(&seed, &["commit", "-m", "Initial"]).await;
    for i in 0..48 {
        let oid = git(
            &seed,
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                "HEAD",
                "-m",
                &format!("Branch {i}"),
            ],
        )
        .await;
        git(
            &seed,
            &["update-ref", &format!("refs/heads/branch-{i}"), &oid],
        )
        .await;
    }
    git(&seed, &["push", "--all", bare.to_str().unwrap()]).await;
    bare
}

async fn serve(app: Router) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, task)
}

#[tokio::test]
async fn clone_and_push_through_the_git_listener() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let bare = seed(root).await;
    let backend = Arc::new(Backend {
        root: root.to_owned(),
        requests: Mutex::new(Vec::new()),
    });
    let (upstream, backend_task) = serve(
        Router::new()
            .fallback(http_backend)
            .with_state(Arc::clone(&backend)),
    )
    .await;
    let kernel = Kernel::new();
    let owner = Arc::new(OwnerBridgePlugin::new());
    kernel
        .register_plugin(Arc::new(GitAuthorization), Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(owner.clone(), Payload::empty())
        .await
        .unwrap();
    let (listener, listener_task) = serve(build_git_router_with_upstream(
        owner,
        Some(format!("http://{upstream}")),
    ))
    .await;
    let url = format!("http://fixture:fixture-session-token@{listener}/git/{REPO}.git");
    git(root, &["-c", "protocol.version=2", "clone", &url, "clone"]).await;
    let clone = root.join("clone");
    assert_eq!(
        std::fs::read_to_string(clone.join("README")).unwrap(),
        "initial contents\n"
    );
    let blob: Vec<u8> = (0_u32..128)
        .flat_map(|i| Sha256::digest(i.to_le_bytes()))
        .collect();
    std::fs::write(clone.join("payload.bin"), blob).unwrap();
    git(&clone, &["add", "payload.bin"]).await;
    git(&clone, &["commit", "-m", "Pushed through the listener"]).await;
    git(
        &clone,
        &["push", "origin", "HEAD:refs/heads/fixture-session"],
    )
    .await;
    assert_eq!(
        git(&clone, &["rev-parse", "HEAD"]).await,
        git(&bare, &["rev-parse", "refs/heads/fixture-session"]).await
    );
    backend.assert_clone_and_push_requests();
    listener_task.abort();
    backend_task.abort();
}
