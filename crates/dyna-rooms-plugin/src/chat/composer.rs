use nacho_contracts::ui::{ButtonVariant, UiNode};

use super::nodes::Action;
use crate::manifest::{ID, SERVICE};

pub(super) struct ComposerData {
    pub(super) running: bool,
}

pub(super) fn composer_surface(data: ComposerData) -> UiNode {
    let placeholder = if data.running {
        "Send a follow-up to steer the current turn..."
    } else {
        "Ask anything, @ to mention files, / for commands"
    };
    UiNode::Composer {
        field_id: "prompt".to_owned(),
        placeholder: placeholder.to_owned(),
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "send_prompt".to_owned(),
        supports_attachments: false,
        attachment_hint: None,
        bottom_left: Vec::new(),
        bottom_right: composer_right(data.running),
    }
}

fn composer_right(running: bool) -> Vec<UiNode> {
    let send = Action::new("conv-send", SERVICE, "send_prompt")
        .icon("arrow-up")
        .tooltip(if running {
            "Queue follow-up (Enter)"
        } else {
            "Send message (Enter)"
        })
        .variant(ButtonVariant::CircleSend)
        .fields(&["prompt"])
        .build();
    vec![send]
}
