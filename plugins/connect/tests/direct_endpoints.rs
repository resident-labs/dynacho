#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};

use dyna_connect_plugin::direct_endpoints::{
    CloudMetadataProbe, InterfaceProvider, NetInterface, discover_direct_endpoints,
    is_isolated_linux_bridge, parse_ip_json,
};
use dyna_connect_plugin::{HostFuture, ReportedEndpoint};
use tempfile::TempDir;

struct MockInterfaces {
    ifaces: Vec<NetInterface>,
    isolated: HashSet<String>,
    calls: AtomicUsize,
}

impl MockInterfaces {
    fn new(ifaces: Vec<NetInterface>, isolated: &[&str]) -> Self {
        Self {
            ifaces,
            isolated: isolated.iter().map(|s| (*s).to_owned()).collect(),
            calls: AtomicUsize::new(0),
        }
    }
}

impl InterfaceProvider for MockInterfaces {
    fn list_interfaces(&self) -> HostFuture<'_, Vec<NetInterface>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let list = self.ifaces.clone();
        Box::pin(async move { list })
    }

    fn is_isolated_bridge(&self, name: &str) -> bool {
        self.isolated.contains(name)
    }
}

struct MockCloudProbe {
    cloud: bool,
    calls: AtomicUsize,
}

impl MockCloudProbe {
    fn new(cloud: bool) -> Self {
        Self {
            cloud,
            calls: AtomicUsize::new(0),
        }
    }
}

impl CloudMetadataProbe for MockCloudProbe {
    fn is_cloud_vm(&self) -> HostFuture<'_, bool> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let cloud = self.cloud;
        Box::pin(async move { cloud })
    }
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn sample_interfaces() -> Vec<NetInterface> {
    vec![
        NetInterface {
            name: "lo".to_owned(),
            addrs: vec![ip("127.0.0.1"), ip("::1")],
            is_loopback: true,
        },
        NetInterface {
            name: "eth0".to_owned(),
            addrs: vec![ip("192.168.1.42"), ip("203.0.113.10")],
            is_loopback: false,
        },
        NetInterface {
            name: "docker0".to_owned(),
            addrs: vec![ip("172.17.0.1")],
            is_loopback: false,
        },
        NetInterface {
            name: "veth99".to_owned(),
            addrs: vec![ip("172.18.0.2")],
            is_loopback: false,
        },
        NetInterface {
            name: "virbr0".to_owned(),
            addrs: vec![ip("192.168.122.1")],
            is_loopback: false,
        },
        NetInterface {
            name: "custombr0".to_owned(),
            addrs: vec![ip("10.88.0.1")],
            is_loopback: false,
        },
        NetInterface {
            name: "utun0".to_owned(),
            addrs: vec![ip("10.10.10.1")],
            is_loopback: false,
        },
        NetInterface {
            name: "utun3".to_owned(),
            addrs: vec![ip("100.80.1.2"), ip("fd7a:115c:a1e0::1234")],
            is_loopback: false,
        },
        NetInterface {
            name: "tailscale0".to_owned(),
            addrs: vec![ip("100.100.1.5")],
            is_loopback: false,
        },
    ]
}

#[tokio::test]
async fn loopback_bind_returns_empty_without_probing() {
    let ifaces = MockInterfaces::new(sample_interfaces(), &["custombr0"]);
    let cloud = MockCloudProbe::new(false);
    for bind in [None, Some("127.0.0.1"), Some("::1"), Some("localhost")] {
        let eps = discover_direct_endpoints(bind, 7431, &ifaces, &cloud).await;
        assert!(eps.is_empty());
    }
    assert_eq!(ifaces.calls.load(Ordering::SeqCst), 0);
    assert_eq!(cloud.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn wildcard_bind_filters_virtual_and_isolated_and_tags_tailnet_and_lan() {
    let ifaces = MockInterfaces::new(sample_interfaces(), &["custombr0"]);
    let cloud = MockCloudProbe::new(false);
    let eps = discover_direct_endpoints(Some("0.0.0.0"), 7431, &ifaces, &cloud).await;
    assert_eq!(
        eps,
        vec![
            ReportedEndpoint {
                kind: "lan".to_owned(),
                http_base_url: "http://192.168.1.42:7431".to_owned(),
                network: None,
            },
            ReportedEndpoint {
                kind: "tailnet".to_owned(),
                http_base_url: "http://100.80.1.2:7431".to_owned(),
                network: Some("tailscale".to_owned()),
            },
            ReportedEndpoint {
                kind: "tailnet".to_owned(),
                http_base_url: "http://[fd7a:115c:a1e0::1234]:7431".to_owned(),
                network: Some("tailscale".to_owned()),
            },
            ReportedEndpoint {
                kind: "tailnet".to_owned(),
                http_base_url: "http://100.100.1.5:7431".to_owned(),
                network: Some("tailscale".to_owned()),
            },
        ]
    );
}

#[tokio::test]
async fn cloud_vm_drops_lan_while_keeping_tailnet() {
    let ifaces = MockInterfaces::new(sample_interfaces(), &["custombr0"]);
    let cloud = MockCloudProbe::new(true);
    let eps = discover_direct_endpoints(Some("::"), 7431, &ifaces, &cloud).await;
    assert!(eps.iter().all(|ep| ep.kind == "tailnet"));
    assert_eq!(eps.len(), 3);
}

#[tokio::test]
async fn explicit_bind_ip_advertises_lan_or_tailnet() {
    let ifaces = MockInterfaces::new(sample_interfaces(), &[]);
    let cloud = MockCloudProbe::new(false);
    let lan = discover_direct_endpoints(Some("192.168.1.42"), 7431, &ifaces, &cloud).await;
    assert_eq!(
        lan,
        vec![ReportedEndpoint {
            kind: "lan".to_owned(),
            http_base_url: "http://192.168.1.42:7431".to_owned(),
            network: None,
        }]
    );
    let ts_v6 =
        discover_direct_endpoints(Some("fd7a:115c:a1e0::1234"), 7431, &ifaces, &cloud).await;
    assert_eq!(
        ts_v6,
        vec![ReportedEndpoint {
            kind: "tailnet".to_owned(),
            http_base_url: "http://[fd7a:115c:a1e0::1234]:7431".to_owned(),
            network: Some("tailscale".to_owned()),
        }]
    );
    let ts_v4 = discover_direct_endpoints(Some("100.100.1.5"), 7431, &ifaces, &cloud).await;
    assert_eq!(
        ts_v4,
        vec![ReportedEndpoint {
            kind: "tailnet".to_owned(),
            http_base_url: "http://100.100.1.5:7431".to_owned(),
            network: Some("tailscale".to_owned()),
        }]
    );
}

#[test]
fn isolated_linux_bridge_walks_sysfs_up_to_depth_three() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("eth0/device")).unwrap();
    assert!(!is_isolated_linux_bridge(root, "eth0"));

    std::fs::create_dir_all(root.join("br_iso/bridge")).unwrap();
    std::fs::create_dir_all(root.join("br_iso/brif/veth0")).unwrap();
    assert!(is_isolated_linux_bridge(root, "br_iso"));

    std::fs::create_dir_all(root.join("br_hw/bridge")).unwrap();
    std::fs::create_dir_all(root.join("br_hw/brif/eth0/device")).unwrap();
    assert!(!is_isolated_linux_bridge(root, "br_hw"));

    std::fs::create_dir_all(root.join("br_lower/bridge")).unwrap();
    std::fs::create_dir_all(root.join("br_lower/lower_bond0/lower_eth1/device")).unwrap();
    assert!(!is_isolated_linux_bridge(root, "br_lower"));
}

#[test]
fn parse_ip_json_extracts_interfaces() {
    let raw = br#"[
        {"ifname":"lo","flags":["LOOPBACK","UP"],"addr_info":[{"local":"127.0.0.1"}]},
        {"ifname":"eth0","flags":["UP"],"addr_info":[{"local":"192.168.1.10"},{"local":"fe80::1"}]}
    ]"#;
    let parsed = parse_ip_json(raw);
    assert_eq!(parsed.len(), 2);
    assert!(parsed[0].is_loopback);
    assert_eq!(parsed[1].name, "eth0");
    assert_eq!(parsed[1].addrs, vec![ip("192.168.1.10"), ip("fe80::1")]);
}
