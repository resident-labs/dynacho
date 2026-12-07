use super::*;
use serde_json::{json, to_value};

#[test]
fn discovery_changes_only_code_description_and_uses_bounded_authored_text()
-> Result<(), serde_json::Error> {
    let mut tools = vec![
        ToolDef {
            name: "history".to_owned(),
            description: "Read past v1.2\nturns. More details.".to_owned(),
            parameters: json!({"type": "object"}),
        },
        crate::code::definition(),
        ToolDef {
            name: "other".to_owned(),
            description: format!("{}EXCESS", "é".repeat(SUMMARY_CHARS)),
            parameters: json!({"type": "string"}),
        },
    ];
    let original_description = tools[1].description.clone();
    let original = to_value(&tools)?;
    enrich(&mut tools, 1);
    let modified = to_value(&tools)?;
    assert_eq!(modified[0], original[0]);
    assert_eq!(modified[2], original[2]);
    assert_eq!(modified[1]["name"], original[1]["name"]);
    assert_eq!(modified[1]["parameters"], original[1]["parameters"]);
    let description = &tools[1].description;
    assert!(description.starts_with(original_description.as_str()));
    assert!(description.contains("`tools.*` requires a supported, provisioned Linux box."));
    assert!(description.contains("`return await tools.search({ query: 'post' })`"));
    assert!(description.contains("An empty query or no argument lists all tools available"));
    assert!(description.contains("`return (await tools.search()).map(t => t.name)`"));
    assert!(description.contains("`return await tools.describe({ name: 'post' })`"));
    assert!(description.contains("an `\"approved\"` outcome means re-call the tool with the same arguments"));
    assert!(description.contains("\n- history: Read past v1.2 turns.\n"));
    assert!(description.ends_with(&format!("- other: {}", "é".repeat(SUMMARY_CHARS))));
    assert!(!description.contains("\n- code_exec"));
    Ok(())
}
