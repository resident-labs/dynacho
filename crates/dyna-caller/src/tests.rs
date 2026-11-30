use crate::{CallerDenied, CallerPolicy, check_guest};

#[test]
fn rejects_none_and_empty_caller() {
    let policy = CallerPolicy::new()
        .allow("complete", &["nacho.llm"])
        .allow_any("status");

    assert_eq!(
        policy.check(None, "complete"),
        Err(CallerDenied::MissingCaller {
            method: "complete".to_owned(),
        })
    );
    assert_eq!(
        policy.check(Some(""), "complete"),
        Err(CallerDenied::MissingCaller {
            method: "complete".to_owned(),
        })
    );
    assert_eq!(
        policy.check(None, "status"),
        Err(CallerDenied::MissingCaller {
            method: "status".to_owned(),
        })
    );
}

#[test]
fn rejects_unknown_methods_by_default() {
    let policy = CallerPolicy::new().allow("complete", &["nacho.llm"]);

    assert_eq!(
        policy.check(Some("nacho.llm"), "delete_account"),
        Err(CallerDenied::UnknownMethod {
            method: "delete_account".to_owned(),
        })
    );
    let empty = CallerPolicy::new();
    assert_eq!(
        empty.check(Some("nacho.host"), "list_accounts"),
        Err(CallerDenied::UnknownMethod {
            method: "list_accounts".to_owned(),
        })
    );
}

#[test]
fn allows_exact_match_and_rejects_prefix_or_near_matches() {
    let policy = CallerPolicy::new()
        .allow("complete", &["nacho.llm"])
        .allow("render_ui", &["nacho.ui-registry", "nacho.ui.shell"])
        .allow_methods(&["list_accounts", "delete_account"], &["nacho.host"]);

    assert_eq!(policy.check(Some("nacho.llm"), "complete"), Ok(()));
    assert_eq!(policy.check(Some("nacho.ui-registry"), "render_ui"), Ok(()));
    assert_eq!(policy.check(Some("nacho.ui.shell"), "render_ui"), Ok(()));
    assert_eq!(policy.check(Some("nacho.host"), "list_accounts"), Ok(()));
    assert_eq!(policy.check(Some("nacho.host"), "delete_account"), Ok(()));

    for bad in [
        "nacho.llm.extra",
        "nacho.ll",
        "evil.nacho.llm",
        "nacho.llm ",
        " nacho.llm",
        "nacho.*",
        "*",
    ] {
        assert_eq!(
            policy.check(Some(bad), "complete"),
            Err(CallerDenied::Forbidden {
                caller: bad.to_owned(),
                method: "complete".to_owned(),
            })
        );
    }

    for bad_ui in ["nacho.ui-evil", "nacho.ui.registry", "nacho.ui-"] {
        assert_eq!(
            policy.check(Some(bad_ui), "render_ui"),
            Err(CallerDenied::Forbidden {
                caller: bad_ui.to_owned(),
                method: "render_ui".to_owned(),
            })
        );
    }
}

#[test]
fn allow_any_permits_authenticated_callers_and_guest_helper_formats_errors() {
    let policy = CallerPolicy::new()
        .allow("complete", &["nacho.llm"])
        .allow_any("health");

    assert_eq!(check_guest(&policy, "health", Some("any.plugin")), Ok(()));
    assert_eq!(check_guest(&policy, "complete", Some("nacho.llm")), Ok(()));

    let missing_err = check_guest(&policy, "health", None).unwrap_err();
    assert!(missing_err.contains("caller identity is required"));

    let forbidden_err = check_guest(&policy, "complete", Some("other.plugin")).unwrap_err();
    assert!(forbidden_err.contains("other.plugin"));
    assert!(forbidden_err.contains("complete"));
}

#[test]
fn caller_ids_lists_every_explicit_allowlist_entry_excluding_allow_any() {
    let policy = CallerPolicy::new()
        .allow("complete", &["nacho.llm"])
        .allow("render_ui", &["nacho.ui-registry", "nacho.ui.shell"])
        .allow_methods(&["list_accounts", "delete_account"], &["nacho.host"])
        .allow_any("health");

    let ids: Vec<&str> = policy.caller_ids().into_iter().collect();
    assert_eq!(
        ids,
        vec!["nacho.host", "nacho.llm", "nacho.ui-registry", "nacho.ui.shell"]
    );
}
