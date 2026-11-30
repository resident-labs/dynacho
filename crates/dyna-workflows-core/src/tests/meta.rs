use crate::meta::{
    MetaError, WorkflowMeta, check_reload_immutability, is_valid_mention_name, is_valid_meta_name,
    parse_meta,
};
use crate::models::MAX_SCRIPT_BYTES;

#[test]
fn parses_bare_keys_quotes_comments_and_trailing_commas() {
    let script = r#"
// leading comment
/* block comment */
export const meta = {
    name: 'pr-review',
    description: `Review each
PR head`,
    profiles: ["sol", 'fast',],
    size: "large",
    repo: 'owner/repo',
    gpu: 24,
    host: "arch",
}; // trailing comment
return await agent('hi')
"#;
    let meta = parse_meta(script).expect("valid meta");
    assert_eq!(meta.name, "pr-review");
    assert_eq!(meta.description, "Review each\nPR head");
    assert_eq!(meta.profiles, vec!["sol", "fast"]);
    assert_eq!(meta.size, "large");
    assert_eq!(meta.repo, "owner/repo");
    assert_eq!(meta.gpu, 24);
    assert_eq!(meta.host, "arch");
}

#[test]
fn rejects_template_interpolation_and_non_literals() {
    let interpolated = "export const meta = { name: `run-${id}`, profiles: ['sol'] }\n";
    assert!(matches!(
        parse_meta(interpolated),
        Err(MetaError::InvalidLiteral(msg)) if msg.contains("template")
    ));

    let computed = "export const meta = { name: getName(), profiles: ['sol'] }\n";
    assert!(matches!(
        parse_meta(computed),
        Err(MetaError::InvalidLiteral(_))
    ));

    let trailing = "export const meta = { name: 'ok', profiles: ['sol'] } + extra\n";
    assert_eq!(parse_meta(trailing), Err(MetaError::TrailingContent));
}

#[test]
fn rejects_unknown_fields_and_missing_required() {
    let unknown = "export const meta = { name: 'ok', profiles: ['sol'], colour: 'blue' }\n";
    assert!(matches!(parse_meta(unknown), Err(MetaError::Decode(_))));

    let missing_profiles = "export const meta = { name: 'ok', profiles: [] }\n";
    assert_eq!(parse_meta(missing_profiles), Err(MetaError::MissingRequired));

    let missing_header = "const meta = { name: 'ok', profiles: ['sol'] }\n";
    assert_eq!(parse_meta(missing_header), Err(MetaError::MissingHeader));
}

#[test]
fn validates_meta_name_length_and_mention_syntax() {
    let max_ok = "a".repeat(57);
    assert!(is_valid_meta_name(&max_ok));
    assert!(!is_valid_meta_name(&"a".repeat(58)));
    assert!(!is_valid_meta_name("-leading-dash"));
    assert!(!is_valid_meta_name("has space"));
    assert!(is_valid_meta_name("v1.2_ok-name"));
    assert!(is_valid_mention_name(&"a".repeat(64)));
    assert!(!is_valid_mention_name(&"a".repeat(65)));

    let bad_script = format!(
        "export const meta = {{ name: '{}', profiles: ['sol'] }}\n",
        "a".repeat(58)
    );
    assert_eq!(parse_meta(&bad_script), Err(MetaError::InvalidName));
}

#[test]
fn rejects_script_over_one_mib() {
    let huge = format!(
        "export const meta = {{ name: 'big', profiles: ['sol'] }}\n{}",
        "x".repeat(MAX_SCRIPT_BYTES)
    );
    assert_eq!(parse_meta(&huge), Err(MetaError::ScriptTooLarge));
}

#[test]
fn reload_immutability_checks_five_fields_and_allows_profiles_or_description() {
    let current = WorkflowMeta {
        name: "sweep".to_owned(),
        description: "old".to_owned(),
        profiles: vec!["fast".to_owned()],
        size: "medium".to_owned(),
        repo: "owner/repo".to_owned(),
        gpu: 0,
        host: String::new(),
    };
    let mut allowed = current.clone();
    allowed.description = "new".to_owned();
    allowed.profiles.push("deep".to_owned());
    assert!(check_reload_immutability(&current, "owner/repo", &allowed, "owner/repo").is_ok());

    let mut changed_name = current.clone();
    changed_name.name = "other".to_owned();
    assert!(matches!(
        check_reload_immutability(&current, "owner/repo", &changed_name, "owner/repo"),
        Err(MetaError::ImmutableFieldChanged { field: "name", .. })
    ));

    let mut changed_host = current.clone();
    changed_host.host = "arch".to_owned();
    let err = check_reload_immutability(&current, "owner/repo", &changed_host, "owner/repo")
        .unwrap_err();
    assert!(err.to_string().contains("which is unset"));
    assert!(err.to_string().contains("\"arch\""));

    let mut changed_gpu = current.clone();
    changed_gpu.gpu = 16;
    assert!(matches!(
        check_reload_immutability(&current, "owner/repo", &changed_gpu, "owner/repo"),
        Err(MetaError::ImmutableFieldChanged { field: "gpu", .. })
    ));

    assert!(matches!(
        check_reload_immutability(&current, "owner/repo", &current, "owner/other"),
        Err(MetaError::ImmutableFieldChanged { field: "repo", .. })
    ));
}
