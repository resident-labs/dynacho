use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::{collect_manifests, collect_rs_files, read, rel_path};

pub(crate) struct PluginInfo {
    pub dir: String,
    pub id: String,
    pub provides: BTreeSet<String>,
    pub requires: BTreeSet<String>,
    pub called: BTreeSet<String>,
    pub lazy: BTreeSet<String>,
    pub peer_literals: BTreeSet<String>,
    pub ssh_signals: BTreeSet<String>,
    pub host_and_contributor: bool,
    pub has_ui: bool,
    pub machinery: BTreeSet<String>,
}

const STD_SERVICES: [(&str, &str); 22] = [
    ("STORAGE", "service.storage"),
    ("SESSION", "service.session"),
    ("TIMER", "service.timer"),
    ("TOOLS", "service.tools"),
    ("COMMANDS", "service.commands"),
    ("RUNTIMES", "service.runtimes"),
    ("LOOP", "service.loop"),
    ("PROVIDERS", "service.providers"),
    ("PROJECTS", "service.projects"),
    ("HTTP", "service.http"),
    ("FS_LOCAL", "service.fs_local"),
    ("SHELL_LOCAL", "service.shell_local"),
    ("GIT_LOCAL", "service.git_local"),
    ("GITHUB", "service.github"),
    ("UI", "service.ui"),
    ("KERNEL_CONTROL", "service.kernel_control"),
    ("BROWSER_AUTH", "service.browser_auth"),
    ("MODEL_CATALOG", "service.model_catalog"),
    ("FILE_STORE", "service.file_store"),
    ("SESSION_INBOX", "service.session_inbox"),
    ("SESSION_TREE", "service.session_tree"),
    ("COMPUTE_HOSTS", "service.compute_hosts"),
];

pub(crate) fn discover_plugins(root: &Path) -> Vec<PluginInfo> {
    let mut manifests = Vec::new();
    collect_manifests(&root.join("plugins"), 3, &mut manifests);
    manifests.sort();
    let readme = read(&root.join("README.md"));
    let lazy_by_dir = parse_readme_lazy(&readme);
    manifests
        .into_iter()
        .filter_map(|m| m.parent().map(Path::to_path_buf))
        .filter(|d| !matches!(d.file_name().and_then(|n| n.to_str()), Some("core" | "egress")))
        .map(|d| scan_plugin(root, &d, &lazy_by_dir))
        .collect()
}

fn scan_plugin(
    root: &Path,
    dir: &Path,
    lazy_by_dir: &BTreeMap<String, BTreeSet<String>>,
) -> PluginInfo {
    let rel_dir = rel_path(root, dir);
    let manifest_path = dir.join("src/manifest.rs");
    let manifest_text = if manifest_path.is_file() {
        read(&manifest_path)
    } else {
        read(&dir.join("src/lib.rs"))
    };
    let mconsts = extract_consts(&manifest_text);
    let id = extract_id(&manifest_text, &mconsts);
    let provides = extract_list(&manifest_text, "PROVIDES", "provides", &mconsts);
    let requires = extract_list(&manifest_text, "REQUIRES", "requires", &mconsts);
    let files = plugin_non_test_files(root, dir);
    let mut called = BTreeSet::new();
    let mut peer_literals = BTreeSet::new();
    let mut ssh_signals = BTreeSet::new();
    let mut handles_register = false;
    let mut has_builtin_contrib = false;
    let mut has_ui = false;
    let mut machinery = BTreeSet::new();
    for path in files {
        let text = read(&path);
        let fconsts = extract_consts(&text);
        collect_calls(&text, &fconsts, &mconsts, &provides, &mut called);
        collect_peer_literals(&text, &id, &mut peer_literals);
        collect_ssh_signals(&text, &mut ssh_signals);
        if text.contains("REGISTER_") && text.contains("=>")
            || text.contains("METHOD_REGISTER") && text.contains("=>")
        {
            handles_register = true;
        }
        if text.contains("VendorAdapter") || text.contains("LOCAL_HOST_ID") {
            has_builtin_contrib = true;
        }
        if text.contains("UiNode") {
            has_ui = true;
        }
        collect_machinery(&text, &mut machinery);
    }
    PluginInfo {
        lazy: lazy_by_dir.get(&rel_dir).cloned().unwrap_or_default(),
        dir: rel_dir,
        id,
        provides,
        requires,
        called,
        peer_literals,
        ssh_signals,
        host_and_contributor: handles_register && has_builtin_contrib,
        has_ui,
        machinery,
    }
}

pub(crate) fn plugin_non_test_files(root: &Path, dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_rs_files(&dir.join("src"), &mut files);
    files.sort();
    files
        .into_iter()
        .filter(|path| {
            let rel = rel_path(root, path);
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !rel.contains("/tests/")
                && name != "tests.rs"
                && !name.ends_with("_tests.rs")
                && name != "test_support.rs"
        })
        .collect()
}

fn std_service(name: &str) -> Option<String> {
    STD_SERVICES
        .iter()
        .find(|(k, _)| *k == name)
        .map(|(_, v)| (*v).to_owned())
}

fn extract_consts(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.split("const ").nth(1) else {
            continue;
        };
        let Some((name, after)) = rest.split_once(':') else {
            continue;
        };
        let Some((ty, rhs)) = after.split_once('=') else {
            continue;
        };
        if !ty.trim().contains("&str") {
            continue;
        }
        let val = rhs.trim().trim_end_matches(';').trim();
        if let Some(lit) = unquote(val) {
            map.insert(name.trim().to_owned(), lit);
        } else if let Some(resolved) = resolve_ident(val, &map, &BTreeMap::new()) {
            map.insert(name.trim().to_owned(), resolved);
        }
    }
    map
}

fn unquote(s: &str) -> Option<String> {
    let s = s.trim();
    if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        Some(s[1..s.len() - 1].to_owned())
    } else {
        None
    }
}

fn resolve_ident(
    token: &str,
    local: &BTreeMap<String, String>,
    manifest: &BTreeMap<String, String>,
) -> Option<String> {
    let cleaned = token.trim().trim_end_matches(".to_owned()").trim();
    if let Some(lit) = unquote(cleaned) {
        return Some(lit);
    }
    let short = cleaned.rsplit("::").next().unwrap_or(cleaned);
    local
        .get(short)
        .or_else(|| manifest.get(short))
        .cloned()
        .or_else(|| std_service(short))
}

fn extract_id(text: &str, consts: &BTreeMap<String, String>) -> String {
    if let Some(id) = consts.get("ID") {
        return id.clone();
    }
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("id:")
            && let Some(first) = rest.split('"').nth(1)
        {
            return first.to_owned();
        }
    }
    String::new()
}

fn extract_list(
    text: &str,
    const_name: &str,
    field_name: &str,
    consts: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    let needle_const = format!("const {const_name}");
    if let Some(pos) = text.find(&needle_const)
        && let Some(eq) = text[pos..].find('=')
        && let Some(body) = bracket_body(&text[pos + eq..])
    {
        return parse_token_list(body, consts);
    }
    let needle_field = format!("{field_name}: vec![");
    if let Some(pos) = text.find(&needle_field)
        && let Some(body) = bracket_body(&text[pos..])
    {
        return parse_token_list(body, consts);
    }
    BTreeSet::new()
}

fn bracket_body(text: &str) -> Option<&str> {
    let start = text.find('[')?;
    let end = text[start + 1..].find(']')?;
    Some(&text[start + 1..start + 1 + end])
}

fn parse_token_list(body: &str, consts: &BTreeMap<String, String>) -> BTreeSet<String> {
    body.split(',')
        .filter_map(|tok| resolve_ident(tok, consts, consts))
        .collect()
}

struct CallCtx<'a> {
    local: &'a BTreeMap<String, String>,
    manifest: &'a BTreeMap<String, String>,
    provides: &'a BTreeSet<String>,
}

fn collect_calls(
    text: &str,
    local: &BTreeMap<String, String>,
    manifest: &BTreeMap<String, String>,
    provides: &BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    let ctx = CallCtx { local, manifest, provides };
    for pat in [".call(", ".call_bytes(", ".call_service("] {
        scan_call_arg(text, pat, 0, &ctx, out);
    }
    for pat in ["call_json(", "call_json::<", "call_void("] {
        scan_call_arg(text, pat, 1, &ctx, out);
    }
}

fn scan_call_arg(
    text: &str,
    pat: &str,
    arg_index: usize,
    ctx: &CallCtx<'_>,
    out: &mut BTreeSet<String>,
) {
    let mut offset = 0;
    while let Some(found) = text[offset..].find(pat) {
        let start = offset + found + pat.len();
        offset = start;
        let open = if pat.ends_with('<') {
            match text[start..].find('(') {
                Some(idx) => start + idx + 1,
                None => continue,
            }
        } else {
            start
        };
        let slice = &text[open..text.len().min(open + 160)];
        let Some(arg) = nth_arg(slice, arg_index) else {
            continue;
        };
        if let Some(svc) = resolve_ident(arg, ctx.local, ctx.manifest)
            && svc.starts_with("service.")
            && !ctx.provides.contains(&svc)
        {
            out.insert(svc);
        }
    }
}

fn nth_arg(slice: &str, index: usize) -> Option<&str> {
    let mut parts = slice.split(',');
    let raw = parts.nth(index)?;
    Some(raw.split(')').next().unwrap_or(raw).trim())
}

fn collect_peer_literals(text: &str, own_id: &str, out: &mut BTreeSet<String>) {
    let mut rest = text;
    while let Some(start) = rest.find("\"dyna.") {
        let after = &rest[start + 1..];
        let Some(end) = after.find('"') else {
            break;
        };
        let lit = &after[..end];
        rest = &after[end + 1..];
        if lit != own_id && !is_topic_literal(lit, own_id) {
            out.insert(lit.to_owned());
        }
    }
}

fn is_topic_literal(lit: &str, own_id: &str) -> bool {
    if !own_id.is_empty() && lit.starts_with(&format!("{own_id}.")) {
        return true;
    }
    lit.starts_with("dyna.room.")
        || [
            ".tick",
            ".ready",
            ".paused",
            ".closed",
            ".batch",
            ".transferred",
            ".account_switch",
            ".pre_model_applied",
            ".feed",
        ]
        .iter()
        .any(|suffix| lit.ends_with(suffix))
}

fn collect_machinery(text: &str, out: &mut BTreeSet<String>) {
    if text.contains("reqwest") {
        out.insert("reqwest".to_owned());
    }
    if text.contains("process::Command") {
        out.insert("subprocess".to_owned());
    }
    if text.contains("oauth") || text.contains("OAuth") || text.contains("token_endpoint") {
        out.insert("oauth".to_owned());
    }
    if text.contains("TcpListener") || text.contains("tungstenite") {
        out.insert("network-server".to_owned());
    }
}

fn parse_readme_lazy(readme: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut map = BTreeMap::new();
    for line in readme.lines() {
        if !line.starts_with('|') {
            continue;
        }
        let cols: Vec<&str> = line.split('|').map(str::trim).collect();
        if cols.len() < 4 {
            continue;
        }
        let dir = cols[2].trim_matches('`');
        if dir.is_empty() || dir == "Path" || dir.chars().all(|c| c == '-') {
            continue;
        }
        let mut services = extract_lazy_services(cols[3]);
        if cols.len() >= 6 {
            services.extend(extract_lazy_services(cols[4]));
        }
        if !services.is_empty() {
            map.entry(dir.to_owned())
                .or_insert_with(BTreeSet::new)
                .extend(services);
        }
    }
    map
}

fn extract_lazy_services(desc: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for sentence in split_sentences(desc) {
        let lower = sentence.to_ascii_lowercase();
        if lower.contains("lazily") || lower.contains("when present") {
            extract_backticked_services(sentence, &mut out);
        }
    }
    out
}

fn split_sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_backticks = false;
    let bytes = text.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'`' {
            in_backticks = !in_backticks;
            continue;
        }
        if !in_backticks && matches!(b, b'.' | b'!' | b'?') {
            let at_boundary = bytes.get(idx + 1).is_none_or(u8::is_ascii_whitespace);
            if at_boundary {
                out.push(&text[start..idx]);
                start = idx + 1;
            }
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

fn extract_backticked_services(sentence: &str, out: &mut BTreeSet<String>) {
    let mut rest = sentence;
    while let Some(open) = rest.find('`') {
        rest = &rest[open + 1..];
        let Some(close) = rest.find('`') else {
            break;
        };
        let token = &rest[..close];
        if is_service_name(token) {
            out.insert(token.to_owned());
        }
        rest = &rest[close + 1..];
    }
}

fn collect_ssh_signals(text: &str, out: &mut BTreeSet<String>) {
    if text.contains("service.compute_host.ssh") {
        out.insert("service.compute_host.ssh".to_owned());
    }
    if text.contains("ssh_target") {
        out.insert("ssh_target".to_owned());
    }
    if text.contains("Command::new(\"ssh\")")
        || text.contains("\"ssh ")
        || text.contains(" ssh -")
    {
        out.insert("ssh_spawn".to_owned());
    }
}

fn is_service_name(token: &str) -> bool {
    token.len() > "service.".len()
        && token.starts_with("service.")
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[test]
fn parse_readme_lazy_extracts_generic_service_names() {
    let readme = "\
| Plugin | Path | What it does | Needs | Status |
|---|---|---|---|---|
| `dyna.profiles` | `plugins/dyna/profiles` | Named agent profiles. | `service.storage`. Calls `service.dyna_rooms` lazily. | Implemented |
| `dyna.sharedfs` | `plugins/files/sharedfs` | Shared folder across hosts. | `service.storage`. Registers with `service.runtime.podman` when present. | Implemented |
| `dyna.rooms` | `plugins/dyna` | Session tree and posts. | `service.file_store`. Calls `service.attachments` and `service.extra` lazily when present; ignores `dyna.rooms` and `service.bad name`. | Implemented |
| `dyna.plain` | `plugins/plain` | Plain plugin. | `service.storage` | Implemented |
";
    let parsed = parse_readme_lazy(readme);
    assert_eq!(parsed.len(), 3);
    assert_eq!(
        parsed["plugins/dyna/profiles"],
        BTreeSet::from(["service.dyna_rooms".to_owned()])
    );
    assert_eq!(
        parsed["plugins/files/sharedfs"],
        BTreeSet::from(["service.runtime.podman".to_owned()])
    );
    assert_eq!(
        parsed["plugins/dyna"],
        BTreeSet::from([
            "service.attachments".to_owned(),
            "service.extra".to_owned(),
        ])
    );
    assert!(!parsed.contains_key("plugins/plain"));
}
