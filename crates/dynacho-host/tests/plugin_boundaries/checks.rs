use std::collections::{BTreeMap, BTreeSet};

use super::scan::PluginInfo;

pub(crate) fn undeclared_calls(plugins: &[PluginInfo]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for p in plugins {
        for svc in &p.called {
            if !p.requires.contains(svc) && !p.lazy.contains(svc) {
                out.insert(format!("undeclared\t{}\t{svc}", p.dir));
            }
        }
    }
    out
}

fn is_dyna_plugin(dir: &str) -> bool {
    dir == "plugins/dyna" || dir.starts_with("plugins/dyna/")
}

pub(crate) fn dyna_leaks(plugins: &[PluginInfo]) -> BTreeSet<String> {
    let dyna_services: BTreeSet<&str> = plugins
        .iter()
        .filter(|p| is_dyna_plugin(&p.dir))
        .flat_map(|p| p.provides.iter().map(String::as_str))
        .collect();
    let mut out = BTreeSet::new();
    for p in plugins {
        if is_dyna_plugin(&p.dir) {
            continue;
        }
        for svc in p.requires.iter().chain(&p.called).chain(&p.lazy) {
            if dyna_services.contains(svc.as_str()) {
                out.insert(format!("dyna_leak\t{}\t{svc}", p.dir));
            }
        }
    }
    out
}

pub(crate) fn ssh_leaks(plugins: &[PluginInfo]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for p in plugins {
        if p.dir == "plugins/machines/machines" {
            continue;
        }
        for signal in &p.ssh_signals {
            out.insert(format!("ssh_leak\t{}\t{signal}", p.dir));
        }
    }
    out
}

pub(crate) fn hardcoded_peers(plugins: &[PluginInfo]) -> BTreeSet<String> {
    let known_ids: BTreeSet<&str> = plugins
        .iter()
        .map(|p| p.id.as_str())
        .filter(|id| !id.is_empty())
        .collect();
    let mut out = BTreeSet::new();
    for p in plugins {
        for lit in &p.peer_literals {
            if known_ids.contains(lit.as_str()) {
                out.insert(format!("hardcoded_peer\t{}\t{lit}", p.dir));
            }
        }
    }
    out
}

struct CycleWalk<'a> {
    start: &'a str,
    edges: &'a BTreeMap<&'a str, BTreeSet<(&'a str, &'a str)>>,
    nodes: Vec<&'a str>,
    steps: Vec<String>,
    seen: BTreeSet<Vec<String>>,
    out: BTreeSet<String>,
}

pub(crate) fn service_cycles(plugins: &[PluginInfo]) -> BTreeSet<String> {
    let mut providers: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for p in plugins {
        for svc in &p.provides {
            providers.entry(svc.as_str()).or_default().push(p.dir.as_str());
        }
    }
    let mut edges: BTreeMap<&str, BTreeSet<(&str, &str)>> = BTreeMap::new();
    for p in plugins {
        let entry = edges.entry(p.dir.as_str()).or_default();
        for svc in p.requires.union(&p.called) {
            if let Some(provs) = providers.get(svc.as_str()) {
                for &target in provs {
                    if target != p.dir.as_str() {
                        entry.insert((target, svc.as_str()));
                    }
                }
            }
        }
    }
    let mut walk = CycleWalk {
        start: "",
        edges: &edges,
        nodes: Vec::new(),
        steps: Vec::new(),
        seen: BTreeSet::new(),
        out: BTreeSet::new(),
    };
    for p in plugins {
        walk.start = p.dir.as_str();
        walk.nodes = vec![p.dir.as_str()];
        walk.steps = vec![p.dir.clone()];
        dfs_cycles(&mut walk);
    }
    walk.out
}

fn dfs_cycles<'a>(walk: &mut CycleWalk<'a>) {
    let cur = *walk.nodes.last().unwrap();
    let Some(nexts) = walk.edges.get(cur) else {
        return;
    };
    for &(nxt, svc) in nexts {
        if nxt == walk.start {
            let key = canonical_rotation(&walk.nodes);
            if walk.seen.insert(key) {
                let mut full = walk.steps.clone();
                full.push(format!("--({svc})--> {nxt}"));
                walk.out.insert(format!("cycle\t{}", full.join(" ")));
            }
        } else if !walk.nodes.contains(&nxt) && walk.nodes.len() < 5 {
            walk.nodes.push(nxt);
            walk.steps.push(format!("--({svc})--> {nxt}"));
            dfs_cycles(walk);
            walk.nodes.pop();
            walk.steps.pop();
        }
    }
}

fn canonical_rotation(nodes: &[&str]) -> Vec<String> {
    let n = nodes.len();
    (0..n)
        .map(|k| {
            nodes[k..]
                .iter()
                .chain(nodes[..k].iter())
                .map(|s| (*s).to_owned())
                .collect::<Vec<_>>()
        })
        .min()
        .unwrap_or_default()
}

pub(crate) fn print_advisory_table(plugins: &[PluginInfo]) {
    let mut rows = Vec::new();
    for p in plugins {
        if p.host_and_contributor {
            rows.push(format!("| host+contributor | {} | handles register_* + built-in provider |", p.dir));
        }
        if p.has_ui && !p.machinery.is_empty() {
            let list: Vec<&str> = p.machinery.iter().map(String::as_str).collect();
            rows.push(format!("| ui+machinery | {} | UiNode + {} |", p.dir, list.join(", ")));
        }
    }
    if !rows.is_empty() {
        eprintln!("\n=== plugin_boundaries advisory report (review judgment) ===");
        eprintln!("| Smell | Plugin | Signal |");
        eprintln!("| --- | --- | --- |");
        for row in rows {
            eprintln!("{row}");
        }
    }
}

#[test]
fn dyna_leaks_catches_non_dyna_dependency_on_dyna_service() {
    let make = |dir: &str, provides: &[&str], requires: &[&str], called: &[&str], lazy: &[&str]| {
        PluginInfo {
            dir: dir.to_owned(),
            id: String::new(),
            provides: provides.iter().map(|s| (*s).to_owned()).collect(),
            requires: requires.iter().map(|s| (*s).to_owned()).collect(),
            called: called.iter().map(|s| (*s).to_owned()).collect(),
            lazy: lazy.iter().map(|s| (*s).to_owned()).collect(),
            peer_literals: BTreeSet::new(),
            ssh_signals: BTreeSet::new(),
            host_and_contributor: false,
            has_ui: false,
            machinery: BTreeSet::new(),
        }
    };
    let plugins = vec![
        make("plugins/dyna", &["service.dyna_rooms"], &[], &[], &[]),
        make("plugins/dyna/ops", &["service.dyna_ops"], &["service.dyna_rooms"], &[], &[]),
        make("plugins/providers/acp-providers", &[], &[], &["service.dyna_rooms"], &[]),
        make("plugins/files/sharedfs", &[], &[], &[], &["service.dyna_ops"]),
        make("plugins/machines/compute-hosts", &["service.compute_hosts"], &["service.storage"], &[], &[]),
    ];
    assert_eq!(
        dyna_leaks(&plugins),
        BTreeSet::from([
            "dyna_leak\tplugins/providers/acp-providers\tservice.dyna_rooms".to_owned(),
            "dyna_leak\tplugins/files/sharedfs\tservice.dyna_ops".to_owned(),
        ])
    );
}

#[test]
fn ssh_leaks_catches_non_hosts_ssh_usage() {
    let make = |dir: &str, signals: &[&str]| PluginInfo {
        dir: dir.to_owned(),
        id: String::new(),
        provides: BTreeSet::new(),
        requires: BTreeSet::new(),
        called: BTreeSet::new(),
        lazy: BTreeSet::new(),
        peer_literals: BTreeSet::new(),
        ssh_signals: signals.iter().map(|s| (*s).to_owned()).collect(),
        host_and_contributor: false,
        has_ui: false,
        machinery: BTreeSet::new(),
    };
    let plugins = vec![
        make("plugins/machines/machines", &["ssh_target", "ssh_spawn"]),
        make("plugins/machines/runtime-podman", &["ssh_target"]),
        make("plugins/files/sharedfs", &["ssh_spawn"]),
    ];
    assert_eq!(
        ssh_leaks(&plugins),
        BTreeSet::from([
            "ssh_leak\tplugins/machines/runtime-podman\tssh_target".to_owned(),
            "ssh_leak\tplugins/files/sharedfs\tssh_spawn".to_owned(),
        ])
    );
}
