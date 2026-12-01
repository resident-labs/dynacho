use std::collections::HashSet;
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::sync::OnceCell;
use tokio::time::timeout;

use crate::host::HostFuture;
use crate::models::ReportedEndpoint;

const CLOUD_PROBE_ADDR: &str = "169.254.169.254:80";
const CLOUD_PROBE_TIMEOUT: Duration = Duration::from_millis(300);
const IP_CMD_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_BRIDGE_WALK_DEPTH: usize = 3;

const VIRTUAL_PREFIXES: [&str; 26] = [
    "lo", "docker", "podman", "veth", "virbr", "br-", "cni", "flannel", "wg", "utun", "tun",
    "tap", "cali", "weave", "kube", "vxlan", "lxc", "lxd", "incus", "vmnet", "vboxnet", "zt",
    "ham", "npcap", "isatap", "teredo",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetInterface {
    pub name: String,
    pub addrs: Vec<IpAddr>,
    pub is_loopback: bool,
}

pub trait InterfaceProvider: Send + Sync {
    fn list_interfaces(&self) -> HostFuture<'_, Vec<NetInterface>>;

    fn is_isolated_bridge(&self, name: &str) -> bool;
}

pub trait CloudMetadataProbe: Send + Sync {
    fn is_cloud_vm(&self) -> HostFuture<'_, bool>;
}

#[derive(Debug, Default)]
pub struct SystemInterfaceProvider;

impl InterfaceProvider for SystemInterfaceProvider {
    fn list_interfaces(&self) -> HostFuture<'_, Vec<NetInterface>> {
        Box::pin(list_system_interfaces())
    }

    fn is_isolated_bridge(&self, name: &str) -> bool {
        #[cfg(target_os = "linux")]
        {
            is_isolated_linux_bridge(Path::new("/sys/class/net"), name)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = name;
            false
        }
    }
}

#[derive(Debug, Default)]
pub struct SystemCloudMetadataProbe {
    cached: OnceCell<bool>,
}

impl CloudMetadataProbe for SystemCloudMetadataProbe {
    fn is_cloud_vm(&self) -> HostFuture<'_, bool> {
        Box::pin(async move {
            *self
                .cached
                .get_or_init(|| async {
                    timeout(CLOUD_PROBE_TIMEOUT, TcpStream::connect(CLOUD_PROBE_ADDR))
                        .await
                        .is_ok_and(|res| res.is_ok())
                })
                .await
        })
    }
}

enum BindMode {
    Loopback,
    Wildcard,
    Explicit(IpAddr),
}

pub async fn discover_direct_endpoints(
    bind_host: Option<&str>,
    connect_port: u16,
    interfaces: &dyn InterfaceProvider,
    cloud_probe: &dyn CloudMetadataProbe,
) -> Vec<ReportedEndpoint> {
    if connect_port == 0 {
        return Vec::new();
    }
    match parse_bind_mode(bind_host) {
        BindMode::Loopback => Vec::new(),
        BindMode::Wildcard => {
            let ifaces = interfaces.list_interfaces().await;
            let is_cloud = cloud_probe.is_cloud_vm().await;
            collect_wildcard_endpoints(&ifaces, interfaces, connect_port, is_cloud)
        }
        BindMode::Explicit(ip) => {
            let ifaces = interfaces.list_interfaces().await;
            collect_explicit_endpoint(ip, &ifaces, connect_port)
        }
    }
}

pub fn is_tailscale_interface(iface: &NetInterface) -> bool {
    let lower = iface.name.to_ascii_lowercase();
    lower.starts_with("tailscale") || iface.addrs.iter().any(|ip| is_tailscale_ipv6(*ip))
}

pub fn is_tailscale_ipv6(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            segs[0] == 0xfd7a && segs[1] == 0x115c && segs[2] == 0xa1e0
        }
        IpAddr::V4(_) => false,
    }
}

pub fn is_private_ipv4(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(_) => false,
    }
}

pub fn is_cgnat_ipv4(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            octets[0] == 100 && (64..=127).contains(&octets[1])
        }
        IpAddr::V6(_) => false,
    }
}

pub fn is_virtual_interface_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    VIRTUAL_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

pub fn is_isolated_linux_bridge(sys_net_root: &Path, name: &str) -> bool {
    let iface_dir = sys_net_root.join(name);
    if !iface_dir.join("bridge").exists() {
        return false;
    }
    !has_hardware_device(&iface_dir, 0)
}

fn has_hardware_device(dir: &Path, depth: usize) -> bool {
    if std::fs::symlink_metadata(dir.join("device")).is_ok() {
        return true;
    }
    if depth >= MAX_BRIDGE_WALK_DEPTH {
        return false;
    }
    if walk_brif(dir, depth) {
        return true;
    }
    walk_lower_links(dir, depth)
}

fn walk_brif(dir: &Path, depth: usize) -> bool {
    let Ok(entries) = std::fs::read_dir(dir.join("brif")) else {
        return false;
    };
    for entry in entries.flatten() {
        if has_hardware_device(&entry.path(), depth + 1) {
            return true;
        }
    }
    false
}

fn walk_lower_links(dir: &Path, depth: usize) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("lower_")
            && has_hardware_device(&entry.path(), depth + 1)
        {
            return true;
        }
    }
    false
}

fn parse_bind_mode(bind_host: Option<&str>) -> BindMode {
    let Some(raw) = bind_host.map(str::trim).filter(|s| !s.is_empty()) else {
        return BindMode::Loopback;
    };
    let stripped = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);
    if stripped.eq_ignore_ascii_case("localhost")
        || stripped.to_ascii_lowercase().ends_with(".localhost")
    {
        return BindMode::Loopback;
    }
    let Ok(ip) = stripped.parse::<IpAddr>() else {
        return BindMode::Loopback;
    };
    if ip.is_loopback() {
        BindMode::Loopback
    } else if ip.is_unspecified() {
        BindMode::Wildcard
    } else {
        BindMode::Explicit(ip)
    }
}

struct IfaceFilter {
    tailscale: bool,
    connect_port: u16,
    is_cloud_vm: bool,
}

fn collect_wildcard_endpoints(
    ifaces: &[NetInterface],
    provider: &dyn InterfaceProvider,
    connect_port: u16,
    is_cloud_vm: bool,
) -> Vec<ReportedEndpoint> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for iface in ifaces {
        if iface.is_loopback {
            continue;
        }
        let tailscale = is_tailscale_interface(iface);
        if !tailscale
            && (is_virtual_interface_name(&iface.name) || provider.is_isolated_bridge(&iface.name))
        {
            continue;
        }
        let filter = IfaceFilter {
            tailscale,
            connect_port,
            is_cloud_vm,
        };
        push_iface_endpoints(iface, &filter, &mut seen, &mut out);
    }
    out
}

fn push_iface_endpoints(
    iface: &NetInterface,
    filter: &IfaceFilter,
    seen: &mut HashSet<String>,
    out: &mut Vec<ReportedEndpoint>,
) {
    for &addr in &iface.addrs {
        if addr.is_loopback() || addr.is_unspecified() || addr.is_multicast() {
            continue;
        }
        let endpoint = if filter.tailscale {
            build_tailnet_endpoint(addr, filter.connect_port)
        } else if !filter.is_cloud_vm && is_private_ipv4(addr) {
            Some(ReportedEndpoint {
                kind: "lan".to_owned(),
                http_base_url: format_http_url(addr, filter.connect_port),
                network: None,
            })
        } else {
            None
        };
        if let Some(ep) = endpoint
            && seen.insert(ep.http_base_url.clone())
        {
            out.push(ep);
        }
    }
}

fn build_tailnet_endpoint(addr: IpAddr, connect_port: u16) -> Option<ReportedEndpoint> {
    if is_tailscale_ipv6(addr) || is_cgnat_ipv4(addr) || is_private_ipv4(addr) {
        Some(ReportedEndpoint {
            kind: "tailnet".to_owned(),
            http_base_url: format_http_url(addr, connect_port),
            network: Some("tailscale".to_owned()),
        })
    } else {
        None
    }
}

fn collect_explicit_endpoint(
    ip: IpAddr,
    ifaces: &[NetInterface],
    connect_port: u16,
) -> Vec<ReportedEndpoint> {
    if is_tailscale_ipv6(ip) {
        return vec![ReportedEndpoint {
            kind: "tailnet".to_owned(),
            http_base_url: format_http_url(ip, connect_port),
            network: Some("tailscale".to_owned()),
        }];
    }
    let on_tailscale = ifaces
        .iter()
        .any(|iface| is_tailscale_interface(iface) && iface.addrs.contains(&ip));
    if on_tailscale && (is_cgnat_ipv4(ip) || is_private_ipv4(ip)) {
        return vec![ReportedEndpoint {
            kind: "tailnet".to_owned(),
            http_base_url: format_http_url(ip, connect_port),
            network: Some("tailscale".to_owned()),
        }];
    }
    if is_private_ipv4(ip) {
        return vec![ReportedEndpoint {
            kind: "lan".to_owned(),
            http_base_url: format_http_url(ip, connect_port),
            network: None,
        }];
    }
    Vec::new()
}

fn format_http_url(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("http://{v4}:{port}"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}"),
    }
}

#[derive(Deserialize)]
struct IpAddrEntry {
    ifname: String,
    #[serde(default)]
    flags: Vec<String>,
    #[serde(default)]
    addr_info: Vec<IpAddrInfo>,
}

#[derive(Deserialize)]
struct IpAddrInfo {
    #[serde(default)]
    local: Option<String>,
}

async fn list_system_interfaces() -> Vec<NetInterface> {
    #[cfg(target_os = "linux")]
    {
        let Ok(child) = Command::new("ip")
            .args(["-j", "addr", "show"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
        else {
            return Vec::new();
        };
        let Ok(Ok(output)) = timeout(IP_CMD_TIMEOUT, child.wait_with_output()).await else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        parse_ip_json(&output.stdout)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

pub fn parse_ip_json(raw: &[u8]) -> Vec<NetInterface> {
    let Ok(entries) = serde_json::from_slice::<Vec<IpAddrEntry>>(raw) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .map(|entry| {
            let is_loopback = entry.flags.iter().any(|f| f == "LOOPBACK");
            let addrs = entry
                .addr_info
                .into_iter()
                .filter_map(|info| info.local)
                .filter_map(|s| s.parse::<IpAddr>().ok())
                .collect();
            NetInterface {
                name: entry.ifname,
                addrs,
                is_loopback,
            }
        })
        .collect()
}
