#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{FakeHost, FakeRelay, FakeTunnelRunner, TEST_MACHINE_ID, TEST_ORIGIN};
use dyna_connect_plugin::crypto::{hello_message, public_key_b64url, sign_ed25519_b64url};
use dyna_connect_plugin::direct_endpoints::{CloudMetadataProbe, InterfaceProvider, NetInterface};
use dyna_connect_plugin::discovery::{DiscoveryDeps, RouteDiscovery, RouteDiscoveryConfig};
use dyna_connect_plugin::files::ConnectFiles;
use dyna_connect_plugin::tailscale::{
    CmdOutput, EnsureServeOutcome, HelloProber, MachineIdentity, TailscaleRunner,
    disable_tailscale_serve, ensure_tailscale_serve, parse_tailscale_serve_routes_to,
    parse_tailscale_status, probe_tailscale_origins, read_tailscale_serve_root_holder,
};
use dyna_connect_plugin::{
    ConnectConfig, ConnectSettings, DynaConnectNativePlugin, HelloRes, Host, HostFuture,
    LinkRecord, Owner, ReportedEndpoint, TOPIC_ROUTES_UPDATED, TunnelContext, TunnelSupervisor,
    store,
};
use ed25519_dalek::SigningKey;
use nacho_contracts::services;
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::json;
use tempfile::TempDir;

struct StubInfraPlugin(Arc<FakeHost>);

impl PluginInstance for StubInfraPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.infra".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::STORAGE.to_owned(), services::TIMER.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::STORAGE)?;
            let _ = ctx.provide_service(services::TIMER)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let host = Arc::clone(&self.0);
        Box::pin(async move {
            let val = if input.body.is_empty() {
                serde_json::Value::Null
            } else {
                input.parse_json()?
            };
            let out = host
                .call(service, method, val)
                .await
                .map_err(|e| KernelError::plugin(e.code, e.message))?;
            Payload::json(&out)
        })
    }
}

struct MockTailscaleRunner {
    status_stdout: String,
    serve_status_stdout: String,
    calls: Mutex<Vec<Vec<String>>>,
}

impl MockTailscaleRunner {
    fn new(status_stdout: String, serve_status_stdout: String) -> Self {
        Self {
            status_stdout,
            serve_status_stdout,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }
}

impl TailscaleRunner for MockTailscaleRunner {
    fn run<'a>(
        &'a self,
        args: &'a [&'a str],
        _limit: Duration,
    ) -> HostFuture<'a, Result<CmdOutput, String>> {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        self.calls.lock().unwrap().push(owned.clone());
        let stdout = if owned.first().map(String::as_str) == Some("status") {
            self.status_stdout.clone()
        } else if owned.starts_with(&["serve".to_owned(), "status".to_owned()]) {
            self.serve_status_stdout.clone()
        } else {
            String::new()
        };
        Box::pin(async move {
            Ok(CmdOutput {
                success: true,
                stdout,
                stderr: String::new(),
            })
        })
    }
}

struct MockHelloProber {
    responses: HashMap<String, (String, SigningKey)>,
    live_ports: HashSet<u16>,
}

impl HelloProber for MockHelloProber {
    fn fetch_hello<'a>(
        &'a self,
        origin: &'a str,
        nonce: &'a str,
    ) -> HostFuture<'a, Result<HelloRes, String>> {
        let found = self.responses.get(origin).cloned();
        let origin_str = origin.to_owned();
        let nonce_str = nonce.to_owned();
        Box::pin(async move {
            let Some((machine, key)) = found else {
                return Err("unreachable".to_owned());
            };
            let msg = hello_message(&machine, &origin_str, &nonce_str);
            let sig = sign_ed25519_b64url(&key, msg.as_bytes());
            Ok(HelloRes {
                machine,
                origin: origin_str,
                nonce: nonce_str,
                sig,
                relay: "https://connect.residentlabs.dev".to_owned(),
                key: public_key_b64url(&key),
            })
        })
    }

    fn is_local_port_alive(&self, port: u16) -> HostFuture<'_, bool> {
        let alive = self.live_ports.contains(&port);
        Box::pin(async move { alive })
    }
}

struct CountingInterfaces(AtomicUsize);

impl InterfaceProvider for CountingInterfaces {
    fn list_interfaces(&self) -> HostFuture<'_, Vec<NetInterface>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Vec::new() })
    }

    fn is_isolated_bridge(&self, _name: &str) -> bool {
        false
    }
}

struct CountingCloud(AtomicUsize);

impl CloudMetadataProbe for CountingCloud {
    fn is_cloud_vm(&self) -> HostFuture<'_, bool> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { false })
    }
}

fn running_status_json(https: bool) -> String {
    json!({
        "BackendState": "Running",
        "Self": {
            "DNSName": "hermeslab.tail123.ts.net.",
            "TailscaleIPs": ["100.100.1.5", "fd7a:115c:a1e0::5"],
            "CapMap": { "https": if https { json!([{}]) } else { json!([]) } }
        }
    })
    .to_string()
}

#[test]
fn parses_tailscale_status_json() {
    let running = parse_tailscale_status(&serde_json::from_str(&running_status_json(true)).unwrap());
    assert!(running.running);
    assert_eq!(running.dns_name.as_deref(), Some("hermeslab.tail123.ts.net"));
    assert_eq!(running.tailscale_ips.len(), 2);
    assert_eq!(running.https_serve_enabled, Some(true));

    let stopped = parse_tailscale_status(&json!({
        "BackendState": "Stopped",
        "Self": { "DNSName": "old.ts.net.", "CapMap": { "https": false } }
    }));
    assert!(!stopped.running);
    assert_eq!(stopped.https_serve_enabled, Some(false));
}

#[test]
fn parses_tailscale_serve_routes_across_all_shapes() {
    let serve = json!({
        "TCP": {
            "443": { "HTTPS": true },
            "80": { "HTTP": true },
            "8443": { "HTTPS": true }
        },
        "Web": {
            "a.ts.net:443": { "Handlers": { "/": { "Proxy": "http://127.0.0.1:7431" } } },
            "b.ts.net:80": { "Handlers": { "/": { "Proxy": "http://127.0.0.1:7431" } } },
            "c.ts.net:8443": { "Handlers": { "/": { "Proxy": "https+insecure://localhost:7431" } } },
            "d.ts.net:9443": { "Handlers": { "/": { "Proxy": "7431" } } },
            "other.ts.net:443": { "Handlers": { "/": { "Proxy": "http://127.0.0.1:9999" } } }
        },
        "Services": {
            "svc:dynacho": {
                "Web": {
                    "e.ts.net:443": { "Handlers": { "/": { "Proxy": "http://[::ffff:127.0.0.1]:7431" } } }
                }
            }
        },
        "Foreground": {
            "123": {
                "Web": {
                    "f.ts.net:7443": { "Handlers": { "/": { "Proxy": "http://0.0.0.0:7431" } } },
                    "g.ts.net:7444": { "Handlers": { "/": { "Proxy": "http://[::]:7431" } } }
                }
            }
        }
    });
    let routes = parse_tailscale_serve_routes_to(&serve, 7431);
    assert_eq!(
        routes,
        vec![
            "https://a.ts.net",
            "https://c.ts.net:8443",
            "https://d.ts.net:9443",
            "https://e.ts.net",
            "https://f.ts.net:7443",
            "https://g.ts.net:7444",
        ]
    );
}

#[tokio::test]
async fn root_holder_protects_live_server_and_reclaims_dead_loopback() {
    let serve_held = json!({
        "Web": {
            "box.ts.net:443": { "Handlers": { "/": { "Proxy": "http://127.0.0.1:8080" } } }
        }
    });
    let holder = read_tailscale_serve_root_holder(&serve_held, 443).unwrap();
    assert_eq!(holder.local_port, Some(8080));

    let runner_live = MockTailscaleRunner::new(running_status_json(true), serve_held.to_string());
    let live_prober = MockHelloProber {
        responses: HashMap::new(),
        live_ports: HashSet::from([8080]),
    };
    let err = ensure_tailscale_serve(&runner_live, &live_prober, 7431, 443).await;
    assert!(err.is_err());

    let runner_dead = MockTailscaleRunner::new(running_status_json(true), serve_held.to_string());
    let dead_prober = MockHelloProber {
        responses: HashMap::new(),
        live_ports: HashSet::new(),
    };
    let outcome = ensure_tailscale_serve(&runner_dead, &dead_prober, 7431, 443)
        .await
        .unwrap();
    assert_eq!(outcome, EnsureServeOutcome::Reclaimed);
    assert!(
        runner_dead
            .calls()
            .iter()
            .any(|args| args == &["serve", "--bg", "--https=443", "http://127.0.0.1:7431"])
    );

    disable_tailscale_serve(&runner_dead, 443).await.unwrap();
    assert!(
        runner_dead
            .calls()
            .iter()
            .any(|args| args == &["serve", "--https=443", "--set-path=/", "off"])
    );
}

#[tokio::test]
async fn self_probe_verifies_ed25519_signature_and_machine_id() {
    let good_key = SigningKey::from_bytes(&[11u8; 32]);
    let wrong_key = SigningKey::from_bytes(&[22u8; 32]);
    let mut responses = HashMap::new();
    responses.insert(
        "https://good.ts.net".to_owned(),
        (TEST_MACHINE_ID.to_owned(), good_key.clone()),
    );
    responses.insert(
        "https://wrong-key.ts.net".to_owned(),
        (TEST_MACHINE_ID.to_owned(), wrong_key),
    );
    responses.insert(
        "https://wrong-id.ts.net".to_owned(),
        ("other_machine".to_owned(), good_key.clone()),
    );
    let prober = MockHelloProber {
        responses,
        live_ports: HashSet::new(),
    };
    let origins = vec![
        "https://good.ts.net".to_owned(),
        "https://wrong-key.ts.net".to_owned(),
        "https://wrong-id.ts.net".to_owned(),
        "https://unreachable.ts.net".to_owned(),
    ];
    let vk = good_key.verifying_key();
    let verified = probe_tailscale_origins(
        &prober,
        &origins,
        MachineIdentity {
            id: TEST_MACHINE_ID,
            key: &vk,
        },
    )
    .await;
    assert_eq!(
        verified,
        vec![ReportedEndpoint {
            kind: "tailnet".to_owned(),
            http_base_url: "https://good.ts.net".to_owned(),
            network: Some("tailscale".to_owned()),
        }]
    );
}

#[tokio::test]
async fn mount_does_not_probe_when_unlinked_and_tailscale_disabled() {
    let tmp = TempDir::new().unwrap();
    let ifaces = Arc::new(CountingInterfaces(AtomicUsize::new(0)));
    let cloud = Arc::new(CountingCloud(AtomicUsize::new(0)));
    let ts = Arc::new(MockTailscaleRunner::new(
        running_status_json(true),
        "{}".to_owned(),
    ));
    let prober = Arc::new(MockHelloProber {
        responses: HashMap::new(),
        live_ports: HashSet::new(),
    });
    let plugin = Arc::new(
        DynaConnectNativePlugin::with_runner(Arc::new(FakeTunnelRunner::new(false)))
            .with_discovery_deps(DiscoveryDeps {
                interfaces: Arc::clone(&ifaces) as Arc<dyn InterfaceProvider>,
                cloud_probe: Arc::clone(&cloud) as Arc<dyn CloudMetadataProbe>,
                tailscale: Arc::clone(&ts) as Arc<dyn TailscaleRunner>,
                prober,
            }),
    );
    let kernel = Kernel::new();
    let stub = Arc::new(StubInfraPlugin(Arc::new(FakeHost::new(1_700_000_000))));
    kernel
        .register_plugin(stub as Arc<dyn PluginInstance>, Payload::empty())
        .await
        .unwrap();
    let cfg = ConnectConfig {
        data_dir: Some(tmp.path().to_string_lossy().into_owned()),
        bind_host: Some("0.0.0.0".to_owned()),
        app_port: 7431,
        no_tunnel: true,
        ..ConnectConfig::default()
    };
    kernel
        .register_plugin(
            Arc::clone(&plugin) as Arc<dyn PluginInstance>,
            Payload::json(&cfg).unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(ifaces.0.load(Ordering::SeqCst), 0);
    assert_eq!(cloud.0.load(Ordering::SeqCst), 0);
    assert!(ts.calls().is_empty());
}

async fn seed_linked_host(host: &FakeHost, relay_base: &str) {
    store::put_link(
        host,
        &LinkRecord {
            relay: relay_base.to_owned(),
            machine: TEST_MACHINE_ID.to_owned(),
            name: "box".to_owned(),
            owner: Owner {
                id: "usr_1".to_owned(),
                name: "Aria".to_owned(),
            },
            app: TEST_ORIGIN.to_owned(),
            cards: None,
            epoch: 1,
            generation: 1,
            linked: true,
        },
    )
    .await
    .unwrap();
    store::put_settings(host, &ConnectSettings::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn refresh_publishes_verified_routes_and_emits_event() {
    let tmp = TempDir::new().unwrap();
    let relay = FakeRelay::start().await;
    let host = Arc::new(FakeHost::new(1_700_000_000));
    let files = Arc::new(ConnectFiles::open(tmp.path()).unwrap());
    let key = files.replace_key().unwrap();
    seed_linked_host(host.as_ref(), &relay.base_url).await;
    let serve_json = json!({
        "Web": { "hermeslab.tail123.ts.net:443": { "Handlers": { "/": { "Proxy": "http://127.0.0.1:7431" } } } }
    })
    .to_string();
    let ts = Arc::new(MockTailscaleRunner::new(running_status_json(true), serve_json));
    let prober = Arc::new(MockHelloProber {
        responses: HashMap::from([(
            "https://hermeslab.tail123.ts.net".to_owned(),
            (TEST_MACHINE_ID.to_owned(), key),
        )]),
        live_ports: HashSet::new(),
    });
    let routes = Arc::new(Mutex::new(Vec::new()));
    let tunnel = Arc::new(TunnelSupervisor::start(TunnelContext {
        files: Arc::clone(&files),
        host: Arc::clone(&host) as Arc<dyn Host>,
        runner: Arc::new(FakeTunnelRunner::new(false)),
        app_port: 7431,
        enabled: false,
        routes: Arc::clone(&routes),
        backoff_base_ms: 20,
    }));
    let discovery = RouteDiscovery::new(RouteDiscoveryConfig {
        files,
        configured_routes: Vec::new(),
        bind_host: Some("127.0.0.1".to_owned()),
        app_port: 7431,
        deps: DiscoveryDeps {
            interfaces: Arc::new(CountingInterfaces(AtomicUsize::new(0))),
            cloud_probe: Arc::new(CountingCloud(AtomicUsize::new(0))),
            tailscale: ts,
            prober,
        },
        routes,
        tunnel,
    });
    let discovered = discovery.refresh(host.as_ref()).await.unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].http_base_url, "https://hermeslab.tail123.ts.net");
    assert!(host.emitted_events().iter().any(|(t, _)| t == TOPIC_ROUTES_UPDATED));
}
