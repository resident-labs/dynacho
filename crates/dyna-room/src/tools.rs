use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: Value,
}

pub fn tool_specs() -> Vec<ToolSpec> {
    vec![post_tool_spec(), session_tool_spec()]
}

fn post_tool_spec() -> ToolSpec {
    ToolSpec {
        name: "post",
        description: "Post a message to the room feed or mention sessions (@name, @parent, @children, @siblings, @root). Set paths to attach files from /box/shared/... or private box paths. Set forward to an event ID to forward a feed post or your own DM from your room, with optional text.",
        parameters: json!({
            "type": "object",
            "properties": {
                "text": { "type": "string" },
                "paths": { "type": "array", "items": { "type": "string" } },
                "forward": { "type": "string" },
                "mentions": { "type": "array", "items": { "type": "string" } },
                "reply_to": { "type": "string" },
                "end_turn": { "type": "boolean" },
                "client_id": { "type": "string" }
            }
        }),
    }
}

fn session_tool_spec() -> ToolSpec {
    ToolSpec {
        name: "session",
        description: "Manage sessions in the room tree: start, close, move, list, or set_profile. To start a child, give its name and profile, a goal, done_when (how to verify completion), and a brief (the context and scope for the child). Omit parent to start it under yourself. Omit host to use the configured runtime; host: local opts out of the remote sandbox. set_profile takes session and profile and changes which profile that session runs on; you may change your own session's or one you manage. Every change, your own included, is a session.set_profile request that climbs the session tree to a session with authority over it; root's own run at once. The new profile applies from that session's next model step, and its context window and vision follow from its next turn.",
        parameters: json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["start", "close", "move", "list", "set_profile"] },
                "name": { "type": "string" },
                "parent": { "type": "string" },
                "session": { "type": "string" },
                "new_parent": { "type": "string" },
                "goal": { "type": "string" },
                "done_when": { "type": "string" },
                "brief": { "type": "string" },
                "profile": { "type": "string" },
                "host": { "type": "string" }
            },
            "required": ["action"]
        }),
    }
}
