use crate::types::LEASE_VARIABLE;
use crate::workflow::{should_use_self_hosted, validate_workflow_gate};

#[test]
fn routing_defaults_to_github_hosted() {
    let now = 1_000_000i64;
    let live = (now + 60).to_string();
    let expired = (now - 60).to_string();
    let denied = [
        (None, None, None),
        (None, Some("true"), None),
        (Some("false"), Some("true"), Some(live.as_str())),
        (Some("true"), Some("false"), Some(live.as_str())),
        (Some("true"), Some("true"), None),
        (Some("true"), Some("true"), Some(expired.as_str())),
        (Some("true"), Some("true"), Some("soon")),
    ];
    for (enabled, same_repo, lease) in denied {
        assert!(!should_use_self_hosted(enabled, same_repo, lease, now));
    }
    assert!(should_use_self_hosted(
        Some("true"),
        Some("true"),
        Some(&live),
        now
    ));
}

#[test]
fn workflow_keeps_the_gate() {
    let valid_ci = format!(
        "env:\n  ENABLED: ${{{{ vars.DYNA_CI_SELF_HOSTED }}}}\n  LEASE: ${{{{ vars.{LEASE_VARIABLE} }}}}\n  SAME_REPO: ${{{{ github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository }}}}\njobs:\n  changes:\n    runs-on: ubuntu-latest\n  build:\n    runs-on: ${{{{ needs.changes.outputs.self_hosted == 'true' && 'dyna-large' || 'ubuntu-latest' }}}}\n"
    );
    assert!(validate_workflow_gate(&valid_ci, &[("release.yml", "runs-on: ubuntu-latest")]).is_ok());
    let bad_prt = format!("on: pull_request_target\n{valid_ci}");
    assert!(validate_workflow_gate(&bad_prt, &[]).is_err());
    let unrouted = format!("{valid_ci}  sneaky:\n    runs-on: dyna-large\n");
    assert!(validate_workflow_gate(&unrouted, &[]).is_err());
    assert!(validate_workflow_gate(&valid_ci, &[("other.yml", "runs-on: self-hosted")]).is_err());
}
