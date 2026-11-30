use serde_json::json;

use crate::models::{HandlerEvent, ServiceMode};
use crate::prelude::{CREW_API, CREW_PRELUDE, build_script_envelope, rewrite_meta_export};

#[test]
fn embedded_prelude_contains_determinism_guards_and_api() {
    assert!(CREW_PRELUDE.contains("Date.now()"));
    assert!(CREW_PRELUDE.contains("Math.random()"));
    assert!(CREW_PRELUDE.contains("new Date()"));
    assert!(CREW_API.contains("serve"));
    assert!(CREW_API.contains("workflow"));
}

#[test]
fn rewrite_meta_export_preserves_line_numbers() {
    let source = "// header\n/* line 2\nline 3 */\nexport const meta = { name: 'demo', profiles: ['sol'] }\nreturn 42";
    let rewritten = rewrite_meta_export(source);
    assert_eq!(
        source.lines().count(),
        rewritten.lines().count()
    );
    assert!(rewritten.contains("\nconst meta = { name: 'demo'"));
    assert!(!rewritten.contains("export const meta"));
}

#[test]
fn rewrite_ignores_non_meta_identifier_prefix() {
    let source = "export const metadata = { a: 1 }\n";
    assert_eq!(rewrite_meta_export(source), source);
}

#[test]
fn build_script_envelope_starts_script_on_line_one() {
    let source = "export const meta = { name: 'demo', profiles: ['sol'] }\nreturn args";
    let service = ServiceMode {
        scope: "boot:abc".to_owned(),
        row: 0,
        handler: Some(HandlerEvent {
            row: 7,
            key: "pr-7".to_owned(),
            event: json!({"id": 7}),
        }),
    };
    let envelope = build_script_envelope(source, "", "", 0, Some(&service)).expect("envelope");
    let first_line = envelope.lines().next().expect("line 1");
    assert!(first_line.starts_with("async function script({"));
    assert!(first_line.contains("const meta = { name: 'demo'"));
    assert!(envelope.contains(r#""null""#));
    assert!(envelope.contains("boot:abc"));
}
