use std::collections::HashSet;
use std::net::IpAddr;
use std::process::Stdio;
use std::time::Duration;

use ed25519_dalek::{Signature as EdSignature, Verifier as _, VerifyingKey};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::time::timeout;
use url::Url;
use wreq::Client;
use wreq::redirect::Policy;

use crate::crypto::{b64url_decode, hello_message, random_b64url};
use crate::host::HostFuture;
use crate::models::{HelloRes, ReportedEndpoint};

pub const STATUS_TIMEOUT: Duration = Duration::from_millis(3_500);
pub const SERVE_TIMEOUT: Duration = Duration::from_secs(10);
pub const PROBE_REQUEST_TIMEOUT: Duration = Duration::from_millis(2_500);
pub const PROBE_TOTAL_TIMEOUT: Duration = Duration::from_secs(3);
const LIVENESS_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

pub trait TailscaleRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        args: &'a [&'a str],
        limit: Duration,
    ) -> HostFuture<'a, Result<CmdOutput, String>>;
}

pub trait HelloProber: Send + Sync {
    fn fetch_hello<'a>(
        &'a self,
        origin: &'a str,
        nonce: &'a str,
    ) -> HostFuture<'a, Result<HelloRes, String>>;

    fn is_local_port_alive(&self, port: u16) -> HostFuture<'_, bool>;
}

#[derive(Debug, Default)]
pub struct SystemTailscaleRunner;

impl TailscaleRunner for SystemTailscaleRunner {
    fn run<'a>(
        &'a self,
        args: &'a [&'a str],
        limit: Duration,
    ) -> HostFuture<'a, Result<CmdOutput, String>> {
        let owned_args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        Box::pin(async move {
            let child = Command::new("tailscale")
                .args(&owned_args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(|err| format!("failed to spawn tailscale: {err}"))?;
            let output = timeout(limit, child.wait_with_output())
                .await
                .map_err(|_| "tailscale command timed out".to_owned())?
                .map_err(|err| format!("tailscale wait error: {err}"))?;
            Ok(CmdOutput {
                success: output.status.success(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        })
    }
}

#[derive(Debug, Default)]
pub struct SystemHelloProber;

impl HelloProber for SystemHelloProber {
    fn fetch_hello<'a>(
        &'a self,
        origin: &'a str,
        nonce: &'a str,
    ) -> HostFuture<'a, Result<HelloRes, String>> {
        let url = format!("{}/connect/v1/hello?nonce={nonce}", origin.trim_end_matches('/'));
        Box::pin(async move {
            let client = Client::builder()
                .redirect(Policy::none())
                .timeout(PROBE_REQUEST_TIMEOUT)
                .build()
                .map_err(|err| err.to_string())?;
            let resp = client
                .get(&url)
                .send()
                .await
                .map_err(|err| err.to_string())?;
            if resp.status().as_u16() != 200 {
                return Err(format!("hello returned HTTP {}", resp.status().as_u16()));
            }
            let bytes = resp.bytes().await.map_err(|err| err.to_string())?;
            serde_json::from_slice(&bytes).map_err(|err| err.to_string())
        })
    }

    fn is_local_port_alive(&self, port: u16) -> HostFuture<'_, bool> {
        Box::pin(async move {
            timeout(LIVENESS_TIMEOUT, TcpStream::connect(("127.0.0.1", port)))
                .await
                .is_ok_and(|res| res.is_ok())
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleStatus {
    pub running: bool,
    pub dns_name: Option<String>,
    pub tailscale_ips: Vec<String>,
    pub https_serve_enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeRootHolder {
    pub host_port: String,
    pub proxy: String,
    pub local_port: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnsureServeOutcome {
    AlreadyConfigured,
    Configured,
    Reclaimed,
}

#[derive(Debug, Clone, Copy)]
pub struct SelfHelloExpect<'a> {
    pub machine: &'a str,
    pub origin: &'a str,
    pub nonce: &'a str,
    pub key: &'a VerifyingKey,
}

#[derive(Debug, Clone, Copy)]
pub struct MachineIdentity<'a> {
    pub id: &'a str,
    pub key: &'a VerifyingKey,
}

pub async fn read_tailscale_status(runner: &dyn TailscaleRunner) -> Result<TailscaleStatus, String> {
    let out = runner.run(&["status", "--json"], STATUS_TIMEOUT).await?;
    if !out.success {
        return Err(format!("tailscale status failed: {}", out.stderr.trim()));
    }
    let json: Value = serde_json::from_str(&out.stdout)
        .map_err(|err| format!("invalid tailscale status json: {err}"))?;
    Ok(parse_tailscale_status(&json))
}

pub fn parse_tailscale_status(json: &Value) -> TailscaleStatus {
    let running = json
        .get("BackendState")
        .and_then(Value::as_str)
        .is_some_and(|s| s == "Running");
    let self_node = json.get("Self");
    let dns_name = self_node
        .and_then(|n| n.get("DNSName"))
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_end_matches('.'))
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let tailscale_ips = self_node
        .and_then(|n| n.get("TailscaleIPs"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let https_serve_enabled = parse_https_capability(json, self_node);
    TailscaleStatus {
        running,
        dns_name,
        tailscale_ips,
        https_serve_enabled,
    }
}

fn parse_https_capability(root: &Value, self_node: Option<&Value>) -> Option<bool> {
    if let Some(cap_map) = self_node
        .and_then(|n| n.get("CapMap"))
        .and_then(Value::as_object)
    {
        if let Some(https) = cap_map.get("https") {
            return Some(match https {
                Value::Bool(b) => *b,
                Value::Array(arr) => !arr.is_empty(),
                Value::Null => false,
                _ => true,
            });
        }
        return Some(has_cert_domains(root));
    }
    if has_cert_domains(root) {
        return Some(true);
    }
    None
}

fn has_cert_domains(root: &Value) -> bool {
    root.get("CertDomains")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty())
}

pub fn parse_tailscale_serve_routes_to(json: &Value, target_port: u16) -> Vec<String> {
    if target_port == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    collect_serve_scope(json, target_port, &mut seen, &mut out);
    out
}

fn collect_serve_scope(
    scope: &Value,
    target_port: u16,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
) {
    let tcp_map = scope.get("TCP").and_then(Value::as_object);
    if let Some(web) = scope.get("Web").and_then(Value::as_object) {
        for (host_port, cfg) in web {
            let Some(proxy) = root_handler_proxy(cfg) else {
                continue;
            };
            if !proxy_targets_local_port(proxy, target_port) {
                continue;
            }
            if let Some(origin) = https_origin_for_host_port(host_port, tcp_map)
                && seen.insert(origin.clone())
            {
                out.push(origin);
            }
        }
    }
    if let Some(services) = scope.get("Services").and_then(Value::as_object) {
        for svc in services.values() {
            collect_serve_scope(svc, target_port, seen, out);
        }
    }
    if let Some(foreground) = scope.get("Foreground").and_then(Value::as_object) {
        for fg in foreground.values() {
            collect_serve_scope(fg, target_port, seen, out);
        }
    }
}

pub fn read_tailscale_serve_root_holder(json: &Value, serve_port: u16) -> Option<ServeRootHolder> {
    if serve_port == 0 {
        return None;
    }
    find_root_holder_in_scope(json, serve_port)
}

fn find_root_holder_in_scope(scope: &Value, serve_port: u16) -> Option<ServeRootHolder> {
    if let Some(web) = scope.get("Web").and_then(Value::as_object) {
        for (host_port, cfg) in web {
            let Some((_, port)) = split_host_port(host_port) else {
                continue;
            };
            if port != serve_port {
                continue;
            }
            if let Some(root_handler) = cfg
                .get("Handlers")
                .and_then(Value::as_object)
                .and_then(|h| h.get("/"))
            {
                let proxy = root_handler
                    .get("Proxy")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let local_port = parse_local_proxy_port(&proxy);
                return Some(ServeRootHolder {
                    host_port: host_port.clone(),
                    proxy,
                    local_port,
                });
            }
        }
    }
    if let Some(services) = scope.get("Services").and_then(Value::as_object) {
        for svc in services.values() {
            if let Some(found) = find_root_holder_in_scope(svc, serve_port) {
                return Some(found);
            }
        }
    }
    if let Some(foreground) = scope.get("Foreground").and_then(Value::as_object) {
        for fg in foreground.values() {
            if let Some(found) = find_root_holder_in_scope(fg, serve_port) {
                return Some(found);
            }
        }
    }
    None
}

pub async fn ensure_tailscale_serve(
    runner: &dyn TailscaleRunner,
    prober: &dyn HelloProber,
    connect_port: u16,
    serve_port: u16,
) -> Result<EnsureServeOutcome, String> {
    if connect_port == 0 || serve_port == 0 {
        return Err("connect_port and serve_port must be non-zero".to_owned());
    }
    let status = read_tailscale_status(runner).await?;
    if !status.running {
        return Err("tailscale is not running".to_owned());
    }
    if status.https_serve_enabled == Some(false) {
        return Err("tailscale HTTPS certificates are not enabled on this tailnet".to_owned());
    }
    let mut reclaimed = false;
    if let Ok(serve_json) = read_serve_status_json(runner).await
        && let Some(holder) = read_tailscale_serve_root_holder(&serve_json, serve_port)
    {
        if holder.local_port == Some(connect_port) {
            return Ok(EnsureServeOutcome::AlreadyConfigured);
        }
        match holder.local_port {
            Some(other_port) if prober.is_local_port_alive(other_port).await => {
                return Err(format!(
                    "tailscale serve port {serve_port} is already held by active local port {other_port}"
                ));
            }
            Some(_) => reclaimed = true,
            None => {
                return Err(format!(
                    "tailscale serve port {serve_port} is already held by another handler"
                ));
            }
        }
    }
    let https_arg = format!("--https={serve_port}");
    let target = format!("http://127.0.0.1:{connect_port}");
    let out = runner
        .run(&["serve", "--bg", &https_arg, &target], SERVE_TIMEOUT)
        .await?;
    if !out.success {
        return Err(format!("tailscale serve failed: {}", out.stderr.trim()));
    }
    Ok(if reclaimed {
        EnsureServeOutcome::Reclaimed
    } else {
        EnsureServeOutcome::Configured
    })
}

pub async fn disable_tailscale_serve(
    runner: &dyn TailscaleRunner,
    serve_port: u16,
) -> Result<(), String> {
    if serve_port == 0 {
        return Ok(());
    }
    let https_arg = format!("--https={serve_port}");
    let out = runner
        .run(&["serve", &https_arg, "--set-path=/", "off"], SERVE_TIMEOUT)
        .await?;
    if !out.success {
        return Err(format!("tailscale serve off failed: {}", out.stderr.trim()));
    }
    Ok(())
}

pub fn verify_self_hello(res: &HelloRes, expect: SelfHelloExpect<'_>) -> bool {
    if res.machine != expect.machine
        || res.nonce != expect.nonce
        || res.origin.trim_end_matches('/') != expect.origin.trim_end_matches('/')
    {
        return false;
    }
    let Ok(sig_bytes) = b64url_decode(&res.sig) else {
        return false;
    };
    let Ok(sig) = EdSignature::from_slice(&sig_bytes) else {
        return false;
    };
    let msg = hello_message(&res.machine, &res.origin, &res.nonce);
    expect.key.verify(msg.as_bytes(), &sig).is_ok()
}

pub async fn probe_tailscale_origins(
    prober: &dyn HelloProber,
    origins: &[String],
    identity: MachineIdentity<'_>,
) -> Vec<ReportedEndpoint> {
    if origins.is_empty() {
        return Vec::new();
    }
    let work = async {
        let mut verified = Vec::new();
        for origin in origins {
            let Ok(nonce) = random_b64url(16) else {
                continue;
            };
            let fetched = timeout(PROBE_REQUEST_TIMEOUT, prober.fetch_hello(origin, &nonce)).await;
            if let Ok(Ok(hello)) = fetched
                && verify_self_hello(
                    &hello,
                    SelfHelloExpect {
                        machine: identity.id,
                        origin,
                        nonce: &nonce,
                        key: identity.key,
                    },
                )
            {
                verified.push(ReportedEndpoint {
                    kind: "tailnet".to_owned(),
                    http_base_url: origin.clone(),
                    network: Some("tailscale".to_owned()),
                });
            }
        }
        verified
    };
    timeout(PROBE_TOTAL_TIMEOUT, work).await.unwrap_or_default()
}

pub async fn discover_tailscale_endpoints(
    runner: &dyn TailscaleRunner,
    prober: &dyn HelloProber,
    target_port: u16,
    identity: MachineIdentity<'_>,
) -> Vec<ReportedEndpoint> {
    if target_port == 0 {
        return Vec::new();
    }
    let Ok(status) = read_tailscale_status(runner).await else {
        return Vec::new();
    };
    if !status.running {
        return Vec::new();
    }
    let Ok(serve_json) = read_serve_status_json(runner).await else {
        return Vec::new();
    };
    let origins = parse_tailscale_serve_routes_to(&serve_json, target_port);
    probe_tailscale_origins(prober, &origins, identity).await
}

async fn read_serve_status_json(runner: &dyn TailscaleRunner) -> Result<Value, String> {
    let out = runner
        .run(&["serve", "status", "--json"], STATUS_TIMEOUT)
        .await?;
    if !out.success {
        return Err(format!("tailscale serve status failed: {}", out.stderr.trim()));
    }
    serde_json::from_str(&out.stdout)
        .map_err(|err| format!("invalid tailscale serve status json: {err}"))
}

fn root_handler_proxy(cfg: &Value) -> Option<&str> {
    cfg.get("Handlers")
        .and_then(Value::as_object)
        .and_then(|h| h.get("/"))
        .and_then(|root| root.get("Proxy"))
        .and_then(Value::as_str)
}

fn https_origin_for_host_port(
    host_port: &str,
    tcp_map: Option<&serde_json::Map<String, Value>>,
) -> Option<String> {
    let (host, port) = split_host_port(host_port)?;
    if is_http_only_port(tcp_map, port) {
        return None;
    }
    let clean_host = host.trim_end_matches('.');
    if clean_host.is_empty() {
        return None;
    }
    if port == 443 {
        Some(format!("https://{clean_host}"))
    } else {
        Some(format!("https://{clean_host}:{port}"))
    }
}

fn is_http_only_port(tcp_map: Option<&serde_json::Map<String, Value>>, port: u16) -> bool {
    let Some(entry) = tcp_map.and_then(|map| map.get(&port.to_string())) else {
        return false;
    };
    let http = entry.get("HTTP").and_then(Value::as_bool).unwrap_or(false);
    let https = entry.get("HTTPS").and_then(Value::as_bool).unwrap_or(false);
    http && !https
}

fn split_host_port(raw: &str) -> Option<(&str, u16)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse::<u16>().ok()?,
            None if after.is_empty() => 443,
            None => return None,
        };
        return Some((host, port));
    }
    if let Some((host, port_str)) = trimmed.rsplit_once(':')
        && let Ok(port) = port_str.parse::<u16>()
    {
        return Some((host, port));
    }
    Some((trimmed, 443))
}

pub fn proxy_targets_local_port(proxy: &str, target_port: u16) -> bool {
    parse_local_proxy_port(proxy) == Some(target_port)
}

pub fn parse_local_proxy_port(proxy: &str) -> Option<u16> {
    let trimmed = proxy.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(port) = trimmed.parse::<u16>() {
        return (port > 0).then_some(port);
    }
    if let Some(rest) = trimmed.strip_prefix(':')
        && let Ok(port) = rest.parse::<u16>()
    {
        return (port > 0).then_some(port);
    }
    let normalized = if let Some(rest) = trimmed.strip_prefix("https+insecure://") {
        format!("https://{rest}")
    } else if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = Url::parse(&normalized).ok()?;
    let host = parsed.host_str()?;
    if !is_local_bind_host(host) {
        return None;
    }
    parsed.port_or_known_default().filter(|&p| p > 0)
}

fn is_local_bind_host(host: &str) -> bool {
    let stripped = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if stripped.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let Ok(ip) = stripped.parse::<IpAddr>() else {
        return false;
    };
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_unspecified(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
        }
    }
}
