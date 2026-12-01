use std::collections::BTreeSet;

use crate::types::{LEASE_VARIABLE, SIZES, set_name};

pub fn should_use_self_hosted(
    enabled: Option<&str>,
    same_repo: Option<&str>,
    lease: Option<&str>,
    now_secs: i64,
) -> bool {
    if enabled != Some("true") || same_repo != Some("true") {
        return false;
    }
    let Some(raw) = lease else {
        return false;
    };
    let Ok(until) = raw.trim().parse::<i64>() else {
        return false;
    };
    until > now_secs
}

pub fn validate_workflow_gate(
    ci_yml: &str,
    other_workflows: &[(&str, &str)],
) -> Result<(), String> {
    if ci_yml.contains("pull_request_target") {
        return Err("ci.yml must not use pull_request_target".to_owned());
    }
    let required = [
        "ENABLED: ${{ vars.DYNA_CI_SELF_HOSTED }}".to_owned(),
        format!("LEASE: ${{{{ vars.{LEASE_VARIABLE} }}}}"),
        "SAME_REPO: ${{ github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository }}".to_owned(),
    ];
    for needle in &required {
        if !ci_yml.contains(needle) {
            return Err(format!("ci.yml lost {needle:?}"));
        }
    }
    let mut allowed = BTreeSet::new();
    allowed.insert("runs-on: ubuntu-latest".to_owned());
    for size in SIZES {
        allowed.insert(format!(
            "runs-on: ${{{{ needs.changes.outputs.self_hosted == 'true' && '{}' || 'ubuntu-latest' }}}}",
            set_name(size)
        ));
    }
    let mut pooled = 0usize;
    for line in ci_yml.lines().map(str::trim) {
        if !line.starts_with("runs-on:") {
            continue;
        }
        if !allowed.contains(line) {
            return Err(format!("unrouted self-hosted job: {line}"));
        }
        if line.contains("'dyna-") {
            pooled += 1;
        }
    }
    if pooled == 0 {
        return Err("no job of ci.yml names a runner size".to_owned());
    }
    for &(name, content) in other_workflows {
        if content.contains("runs-on: dyna")
            || content.contains("'dyna-")
            || content.contains("self-hosted")
        {
            return Err(format!("{name} reaches the pool"));
        }
    }
    Ok(())
}
