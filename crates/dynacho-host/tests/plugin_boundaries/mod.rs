mod checks;
mod scan;
mod unification;

use std::collections::{BTreeMap, BTreeSet};

use crate::repo_root;

const BASELINE: &str = include_str!("../baselines/plugin_boundaries.txt");

fn parse_baseline() -> (BTreeMap<String, String>, Vec<String>) {
    let mut map = BTreeMap::new();
    let mut errors = Vec::new();
    for (idx, line) in BASELINE.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        let valid = match cols.first().copied() {
            Some(
                "undeclared"
                | "hardcoded_peer"
                | "dyna_leak"
                | "ssh_leak"
                | "hardcoded_backend"
                | "legacy_dep"
                | "sandbox_contract",
            ) => cols.len() == 4 && !cols[3].trim().is_empty(),
            Some("cycle") => cols.len() == 3 && !cols[2].trim().is_empty(),
            _ => false,
        };
        if !valid {
            errors.push(format!(
                "tests/baselines/plugin_boundaries.txt:{}: malformed or missing tracking note",
                idx + 1
            ));
            continue;
        }
        let key = if cols[0] == "cycle" {
            format!("{}\t{}", cols[0], cols[1])
        } else {
            format!("{}\t{}\t{}", cols[0], cols[1], cols[2])
        };
        map.insert(key, cols[cols.len() - 1].to_owned());
    }
    (map, errors)
}

#[test]
fn plugin_boundaries_hold_and_report_advisories() {
    let root = repo_root();
    let plugins = scan::discover_plugins(&root);
    let mut found = BTreeSet::new();
    found.extend(checks::undeclared_calls(&plugins));
    found.extend(checks::dyna_leaks(&plugins));
    found.extend(checks::ssh_leaks(&plugins));
    found.extend(checks::hardcoded_peers(&plugins));
    found.extend(checks::service_cycles(&plugins));
    found.extend(unification::hardcoded_backends(&root, &plugins));
    found.extend(unification::legacy_deps(&root, &plugins));
    found.extend(unification::sandbox_contract(&root, &plugins));
    checks::print_advisory_table(&plugins);

    let (baseline, mut failures) = parse_baseline();
    for entry in &found {
        if !baseline.contains_key(entry) {
            failures.push(format!("NEW boundary break (fix instead of baselining): {entry}"));
        }
    }
    for key in baseline.keys() {
        if !found.contains(key) {
            failures.push(format!(
                "RESOLVED boundary break (remove from tests/baselines/plugin_boundaries.txt): {key}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "plugin boundary violations:\n{}",
        failures.join("\n")
    );
}
