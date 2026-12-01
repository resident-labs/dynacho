use nacho_contracts::ui::{ButtonVariant, UiNode};

use super::nodes::Action;
use crate::manifest::{ID, SERVICE};

pub(super) struct ComposerData {
    pub(super) field_id: String,
    pub(super) session_name: String,
    pub(super) running: bool,
}

pub(super) fn composer_surface(data: ComposerData) -> UiNode {
    let placeholder = if data.running {
        "Send a follow-up to steer the current turn...".to_owned()
    } else {
        format!("Message {}", data.session_name)
    };
    let bottom_right = composer_right(&data.field_id, data.running);
    UiNode::Composer {
        field_id: data.field_id,
        placeholder,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "rooms.post_dm".to_owned(),
        supports_attachments: false,
        attachment_hint: None,
        bottom_left: Vec::new(),
        bottom_right,
    }
}

fn composer_right(field_id: &str, running: bool) -> Vec<UiNode> {
    let send = Action::new(&format!("conv-send-{field_id}"), SERVICE, "rooms.post_dm")
        .icon("arrow-up")
        .tooltip(if running {
            "Queue follow-up (Enter)"
        } else {
            "Send message (Enter)"
        })
        .variant(ButtonVariant::CircleSend)
        .fields(&[field_id])
        .build();
    if !running {
        return vec![send];
    }
    let stop = Action::new(&format!("conv-stop-{field_id}"), SERVICE, "rooms.stop_turn")
        .icon("square")
        .tooltip("Stop generating")
        .variant(ButtonVariant::CircleStop)
        .build();
    vec![stop, send]
}
