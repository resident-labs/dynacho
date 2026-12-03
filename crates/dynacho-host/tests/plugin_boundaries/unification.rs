use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::{collect_manifests, read, rel_path};

use super::scan::{PluginInfo, plugin_non_test_files};

#[doc = "The registry returns this value for an explicit local binding; reading it is not choosing a backend."]
const ALLOWED_LOCAL_BINDING: (&str, &str) = (
    "crates/sandbox-binding/src/lib.rs",
    "const LOCAL_BINDING: &str = \"local\";",
);

const FORBIDDEN_BACKEND_LITERALS: [&str; 18] = [
    "podman",
    "incus",
    "boat",
    "cloudflare",
    "local",
    "claude",
    "claude-code",
    "anthropic",
    "openai",
    "codex",
    "opencode-go",
    "vibe",
    "vibe-acp",
    "mistral-vibe",
    "agy",
    "antigravity",
    "gemini",
    "mistral",
];

const LEGACY_CRATE_DEPS: [&str; 5] = [
    "dyna-link",
    "dyna-link-client",
    "dyna-hosts",
    "dyna-compute-hosts-contracts",
    "dyna-runtime-podman",
];

const LEGACY_SERVICES: [&str; 5] = [
    "service.dyna_link",
    "service.dyna_link_client",
    "service.compute_hosts",
    "service.compute_host.ssh",
    "service.runtime.podman",
];

const LEGACY_PLUGIN_IDS: [&str; 4] = [
    "dyna.link",
    "dyna.link-client",
    "dyna.compute-hosts",
    "dyna.runtime-podman",
];

const REQUIRED_SANDBOX_METHODS: [(&str, &str); 3] = [
    ("sandbox_ensure", "METHOD_SANDBOX_ENSURE"),
    ("sandbox_list_tools", "METHOD_SANDBOX_LIST_TOOLS"),
    ("sandbox_invoke_tool", "METHOD_SANDBOX_INVOKE_TOOL"),
];

const FORBIDDEN_REMOTE_RUNTIME_SERVICES: [&str; 3] = [
    "service.shell_local",
    "service.fs_local",
    "service.compute_hosts",
];

pub(crate) fn hardcoded_backends(root: &Path, plugins: &[PluginInfo]) -> BTreeSet<String> {
    let mut dirs = core_crate_dirs(root);
    for p in plugins {
        if is_router_or_registry_dir(&p.dir) {
            dirs.push(root.join(&p.dir));
        }
    }
    dirs.sort();
    dirs.dedup();
    let mut out = BTreeSet::new();
    for dir in dirs {
        let rel = rel_path(root, &dir);
        for path in plugin_non_test_files(root, &dir) {
            let source = rel_path(root, &path);
            for lit in forbidden_backend_literals(&source, &read(&path)) {
                out.insert(format!("hardcoded_backend\t{rel}\t{lit}"));
            }
        }
    }
    out
}

fn core_crate_dirs(root: &Path) -> Vec<PathBuf> {
    let mut manifests = Vec::new();
    collect_manifests(&root.join("crates"), 1, &mut manifests);
    manifests
        .into_iter()
        .filter_map(|m| m.parent().map(Path::to_path_buf))
        .collect()
}

fn is_router_or_registry_dir(dir: &str) -> bool {
    if dir == "plugins/providers/accounts" {
        return true;
    }
    let name = dir.rsplit('/').next().unwrap_or(dir);
    name.contains("router") || name.contains("durable-loop") || name.contains("runtime-registry")
}

fn forbidden_backend_literals(source: &str, text: &str) -> Vec<String> {
    let (allowed_source, allowed_line) = ALLOWED_LOCAL_BINDING;
    let literals = if source == allowed_source {
        extract_string_literals(&text.replacen(&format!("\n{allowed_line}\n"), "\n", 1))
    } else {
        extract_string_literals(text)
    };
    literals
        .into_iter()
        .filter(|lit| is_forbidden_backend_literal(lit))
        .collect()
}

fn is_forbidden_backend_literal(lit: &str) -> bool {
    FORBIDDEN_BACKEND_LITERALS.contains(&lit)
        || (lit.starts_with("service.runtime.") && lit.len() > "service.runtime.".len())
}

fn char_literal_len(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i) != Some(&b'\'') {
        return None;
    }
    if bytes.get(i + 1) == Some(&b'\\') && bytes.get(i + 3) == Some(&b'\'') {
        return Some(4);
    }
    if bytes.get(i + 1).is_some_and(|&b| b != b'\\') && bytes.get(i + 2) == Some(&b'\'') {
        return Some(3);
    }
    None
}

fn extract_string_literals(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(skip) = char_literal_len(bytes, i) {
            i += skip;
        } else if bytes[i] == b'"' {
            let start = i + 1;
            i = start;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    out.push(text[start..i].to_owned());
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}

pub(crate) fn legacy_deps(root: &Path, plugins: &[PluginInfo]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for p in plugins {
        for dep in non_dev_cargo_deps(&read(&root.join(&p.dir).join("Cargo.toml"))) {
            if LEGACY_CRATE_DEPS.contains(&dep.as_str()) && !is_own_legacy_crate(&p.dir, &dep) {
                out.insert(format!("legacy_dep\t{}\t{dep}", p.dir));
            }
        }
        collect_legacy_service_and_peer_deps(p, &mut out);
    }
    out
}

fn is_own_legacy_crate(dir: &str, dep: &str) -> bool {
    dir == "plugins/machines/hosts" && dep == "dyna-compute-hosts-contracts"
}

fn collect_legacy_service_and_peer_deps(p: &PluginInfo, out: &mut BTreeSet<String>) {
    for svc in p.requires.iter().chain(&p.called).chain(&p.lazy) {
        if LEGACY_SERVICES.contains(&svc.as_str()) && !p.provides.contains(svc) {
            out.insert(format!("legacy_dep\t{}\t{svc}", p.dir));
        }
    }
    for peer in &p.peer_literals {
        if LEGACY_PLUGIN_IDS.contains(&peer.as_str()) && peer != &p.id {
            out.insert(format!("legacy_dep\t{}\t{peer}", p.dir));
        }
    }
}

fn non_dev_cargo_deps(manifest: &str) -> BTreeSet<String> {
    let mut deps = BTreeSet::new();
    let mut in_deps = false;
    for raw in manifest.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_deps = is_runtime_dep_section(line);
            continue;
        }
        if !in_deps || line.is_empty() {
            continue;
        }
        if let Some((name, _)) = line.split_once('=') {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                deps.insert(trimmed.to_owned());
            }
        }
    }
    deps
}

fn is_runtime_dep_section(header: &str) -> bool {
    header == "[dependencies]"
        || (header.starts_with("[target.") && header.ends_with(".dependencies]"))
}

pub(crate) fn sandbox_contract(root: &Path, plugins: &[PluginInfo]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for p in plugins {
        if is_compute_runtime(p) {
            check_compute_runtime(root, p, &mut out);
        } else {
            check_no_direct_runtime_calls(p, &mut out);
        }
    }
    out
}

fn is_compute_runtime(p: &PluginInfo) -> bool {
    p.dir.starts_with("plugins/machines/runtime-")
        || (!p.dir.starts_with("plugins/providers/")
            && p.provides.iter().any(|s| s.starts_with("service.runtime.")))
}

fn check_compute_runtime(root: &Path, p: &PluginInfo, out: &mut BTreeSet<String>) {
    let sources: String = plugin_non_test_files(root, &root.join(&p.dir))
        .into_iter()
        .map(|path| read(&path))
        .collect::<Vec<_>>()
        .join("\n");
    for (method, constant) in REQUIRED_SANDBOX_METHODS {
        let quoted = format!("\"{method}\"");
        if !sources.contains(&quoted) && !sources.contains(constant) {
            out.insert(format!("sandbox_contract\t{}\tmissing:{method}", p.dir));
        }
    }
    if p.dir != "plugins/machines/runtime-local" {
        check_thin_remote_runtime(p, out);
    }
}

fn check_thin_remote_runtime(p: &PluginInfo, out: &mut BTreeSet<String>) {
    for svc in p.requires.iter().chain(&p.called).chain(&p.lazy) {
        if FORBIDDEN_REMOTE_RUNTIME_SERVICES.contains(&svc.as_str()) {
            out.insert(format!("sandbox_contract\t{}\tforbidden:{svc}", p.dir));
        }
    }
    if p.machinery.contains("subprocess") {
        out.insert(format!("sandbox_contract\t{}\tforbidden:subprocess", p.dir));
    }
}

fn check_no_direct_runtime_calls(p: &PluginInfo, out: &mut BTreeSet<String>) {
    for svc in p.requires.iter().chain(&p.called).chain(&p.lazy) {
        if svc.starts_with("service.runtime.") {
            out.insert(format!(
                "sandbox_contract\t{}\tdirect_runtime_call:{svc}",
                p.dir
            ));
        }
    }
}

#[test]
fn hardcoded_backends_filters_exact_backend_and_provider_literals() {
    let sample = r#"
        let q = b'"';
        const A: &str = "podman";
        const B: &str = "localhost";
        const C: &str = "service.runtime.incus";
        const D: &str = "claude-code";
        const E: &str = "service.runtimes";
    "#;
    let found: BTreeSet<String> = forbidden_backend_literals("crates/example/src/lib.rs", sample)
        .into_iter()
        .collect();
    assert_eq!(
        found,
        BTreeSet::from([
            "podman".to_owned(),
            "service.runtime.incus".to_owned(),
            "claude-code".to_owned(),
        ])
    );
}

#[test]
fn only_the_local_binding_declaration_is_allowed() {
    let text = "\nconst LOCAL_BINDING: &str = \"local\";\nlet other = \"incus\";\nlet chosen = \"local\";\n";
    assert_eq!(
        forbidden_backend_literals("crates/sandbox-binding/src/lib.rs", text),
        ["incus", "local"],
    );
    assert_eq!(
        forbidden_backend_literals("crates/example/src/lib.rs", text),
        ["local", "incus", "local"],
    );
}

#[test]
fn non_dev_cargo_deps_ignores_dev_dependencies() {
    let manifest = "\
[dependencies]
dyna-compute-hosts-contracts = { workspace = true }
serde = { workspace = true }

[target.'cfg(target_arch = \"wasm32\")'.dependencies]
dyna-link = { path = \"../remote/link\" }

[dev-dependencies]
dyna-link-client = { path = \"../remote/link-client\" }
";
    let deps = non_dev_cargo_deps(manifest);
    assert!(deps.contains("dyna-compute-hosts-contracts"));
    assert!(deps.contains("dyna-link"));
    assert!(!deps.contains("dyna-link-client"));
}

#[test]
fn legacy_service_and_peer_deps_catches_link_hosts_and_podman() {
    let plugin = PluginInfo {
        dir: "plugins/providers/cli-providers".to_owned(),
        id: "dyna.cli-providers".to_owned(),
        provides: BTreeSet::new(),
        requires: BTreeSet::from(["service.dyna_link".to_owned()]),
        called: BTreeSet::from(["service.compute_hosts".to_owned()]),
        lazy: BTreeSet::from(["service.runtime.podman".to_owned()]),
        peer_literals: BTreeSet::from(["dyna.link".to_owned()]),
        ssh_signals: BTreeSet::new(),
        host_and_contributor: false,
        has_ui: false,
        machinery: BTreeSet::new(),
    };
    let mut out = BTreeSet::new();
    collect_legacy_service_and_peer_deps(&plugin, &mut out);
    assert_eq!(
        out,
        BTreeSet::from([
            "legacy_dep\tplugins/providers/cli-providers\tservice.dyna_link".to_owned(),
            "legacy_dep\tplugins/providers/cli-providers\tservice.compute_hosts".to_owned(),
            "legacy_dep\tplugins/providers/cli-providers\tservice.runtime.podman".to_owned(),
            "legacy_dep\tplugins/providers/cli-providers\tdyna.link".to_owned(),
        ])
    );
}

#[test]
fn sandbox_contract_flags_direct_runtime_calls_and_fat_remote_runtimes() {
    let remote = PluginInfo {
        dir: "plugins/machines/runtime-incus".to_owned(),
        id: "dyna.runtime-incus".to_owned(),
        provides: BTreeSet::from(["service.runtime.incus".to_owned()]),
        requires: BTreeSet::from(["service.shell_local".to_owned()]),
        called: BTreeSet::new(),
        lazy: BTreeSet::new(),
        peer_literals: BTreeSet::new(),
        ssh_signals: BTreeSet::new(),
        host_and_contributor: false,
        has_ui: false,
        machinery: BTreeSet::from(["subprocess".to_owned()]),
    };
    let caller = PluginInfo {
        dir: "plugins/dyna/example".to_owned(),
        id: "dyna.example".to_owned(),
        provides: BTreeSet::new(),
        requires: BTreeSet::new(),
        called: BTreeSet::from(["service.runtime.incus".to_owned()]),
        lazy: BTreeSet::new(),
        peer_literals: BTreeSet::new(),
        ssh_signals: BTreeSet::new(),
        host_and_contributor: false,
        has_ui: false,
        machinery: BTreeSet::new(),
    };
    let mut out = BTreeSet::new();
    check_thin_remote_runtime(&remote, &mut out);
    check_no_direct_runtime_calls(&caller, &mut out);
    assert_eq!(
        out,
        BTreeSet::from([
            "sandbox_contract\tplugins/machines/runtime-incus\tforbidden:service.shell_local"
                .to_owned(),
            "sandbox_contract\tplugins/machines/runtime-incus\tforbidden:subprocess".to_owned(),
            "sandbox_contract\tplugins/dyna/example\tdirect_runtime_call:service.runtime.incus"
                .to_owned(),
        ])
    );
}
