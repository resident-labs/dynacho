use std::sync::Arc;

use dyna_session_contracts::ToolDeclarations;
use serde_json::json;

use crate::code::definition;
use crate::declaration::contribute;
use crate::tests::mock_host::{MockStreamTransport, SharedMockTransport, rig};

#[tokio::test]
async fn sandbox_declarations_require_an_explicit_language_and_enrich_when_transport_available() {
    let (_, host) = rig();
    host.clear_sandbox();
    let base = definition();
    let mut declaration = ToolDeclarations {
        session_id: "s1".to_owned(),
        tools: vec![base.clone()],
        boxed_tool: None,
    };
    let transport = MockStreamTransport::with_frames(Vec::new());
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
    assert!(!contribute(host.as_ref(), &mut declaration).await);
    host.set_sandbox("local");
    assert!(!contribute(host.as_ref(), &mut declaration).await);
    assert_eq!(declaration.tools[0].description, base.description);
    assert_eq!(declaration.tools[0].parameters, base.parameters);
    assert_eq!(declaration.boxed_tool, None);

    host.set_sandbox("box-a");
    assert!(contribute(host.as_ref(), &mut declaration).await);
    let tool = &declaration.tools[0];
    assert_eq!(
        tool.parameters["required"],
        json!(["code", "description", "language"])
    );
    assert_eq!(
        tool.parameters["properties"]["language"]["enum"],
        json!(["js", "sh"])
    );
    assert_eq!(
        tool.parameters["properties"]["backend"]["enum"],
        json!(["auto", "container"])
    );
    assert!(tool.description.starts_with("In a Linux sandbox, choose"));
    assert!(tool.description.contains("tools.describe"));
    assert_eq!(declaration.boxed_tool.as_deref(), Some("code_exec"));

    let (_, nonboxed) = rig();
    nonboxed.set_sandbox("box-a");
    declaration.tools[0] = base;
    declaration.boxed_tool = None;
    assert!(!contribute(nonboxed.as_ref(), &mut declaration).await);
    assert!(!declaration.tools[0].description.contains("tools.describe"));
    assert_eq!(declaration.boxed_tool, None);
}

#[tokio::test]
async fn a_foreign_code_exec_declaration_is_left_unchanged_in_a_linux_sandbox() {
    let (_, host) = rig();
    host.set_sandbox("box-a");
    let transport = MockStreamTransport::with_frames(Vec::new());
    for bridge in [false, true] {
        if bridge {
            host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
        }
        let mut different_schema = definition();
        different_schema.parameters = json!({"type": "object", "required": ["script"]});
        let mut different_description = definition();
        different_description.description = "Run another tool's code.".to_owned();
        for foreign in [different_schema, different_description] {
            let mut declaration = ToolDeclarations {
                session_id: "s1".to_owned(),
                tools: vec![foreign.clone()],
                boxed_tool: None,
            };
            assert!(!contribute(host.as_ref(), &mut declaration).await);
            assert_eq!(declaration.tools[0].description, foreign.description);
            assert_eq!(declaration.tools[0].parameters, foreign.parameters);
            assert_eq!(declaration.boxed_tool, None);
        }
    }
}
