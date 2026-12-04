use nacho_contracts::ui::{
    Axis, ButtonVariant, DropdownSearch, TextSize, UiActionTarget, UiNode, UiTone,
};
use serde_json::json;

use crate::{
    Action, Dropdown, MenuItem, bold, field_group, group, group_heading, menu_slide_down, text,
};

#[test]
fn an_action_carries_the_plugin_and_service_it_names() {
    let node = Action::new("dyna.test", "save", "service.test", "test.save")
        .label("Save")
        .payload(json!({ "id": 1 }))
        .build();
    let UiNode::ActionButton {
        plugin_id,
        service,
        action_id,
        variant,
        label,
        payload,
        disabled,
        ..
    } = node
    else {
        panic!("not an action button");
    };
    assert_eq!(plugin_id, "dyna.test");
    assert_eq!(service, "service.test");
    assert_eq!(action_id, "test.save");
    assert_eq!(variant, ButtonVariant::Secondary);
    assert_eq!(label.as_deref(), Some("Save"));
    assert_eq!(payload, json!({ "id": 1 }));
    assert!(!disabled);
}

#[test]
fn action_fields_take_borrowed_or_owned_ids() {
    let borrowed = Action::new("p", "a", "s", "x")
        .fields(["name", "key"])
        .build();
    let owned = Action::new("p", "a", "s", "x")
        .fields(vec!["name".to_owned(), "key".to_owned()])
        .build();
    for node in [borrowed, owned] {
        let UiNode::ActionButton { field_ids, .. } = node else {
            panic!("not an action button");
        };
        assert_eq!(field_ids, vec!["name", "key"]);
    }
}

#[test]
fn a_group_puts_dividers_between_its_rows() {
    let rows = vec![
        text("a", TextSize::Sm, UiTone::Default),
        text("b", TextSize::Sm, UiTone::Default),
    ];
    let UiNode::Box { children, .. } = group(group_heading("HEADING"), rows) else {
        panic!("not a box");
    };
    let UiNode::Box { children: card, .. } = &children[1] else {
        panic!("no card");
    };
    assert_eq!(card.len(), 3);
    assert!(matches!(card[1], UiNode::Divider));
}

#[test]
fn a_field_group_shows_its_error_last() {
    let control = text("input", TextSize::Sm, UiTone::Default);
    let UiNode::Box { children, .. } = field_group("Key", None, control, Some("bad key")) else {
        panic!("not a box");
    };
    assert_eq!(children.len(), 3);
    assert!(
        matches!(&children[2], UiNode::RichText { value, tone: UiTone::Danger, .. } if value == "bad key")
    );
}

#[test]
fn a_field_group_stacks_label_above_hint() {
    let control = text("input", TextSize::Sm, UiTone::Default);
    let UiNode::Box { style, children } = field_group(
        "Runtime",
        Some("Default for new sessions"),
        control.clone(),
        Some("bad runtime"),
    ) else {
        panic!("not a box");
    };
    assert_eq!((style.axis, style.gap), (Axis::Vertical, Some(6)));
    let UiNode::Box {
        style: header_style,
        children: header,
    } = &children[0]
    else {
        panic!("header is not a box");
    };
    assert_eq!(
        (header_style.axis, header_style.gap, header_style.justify),
        (Axis::Vertical, Some(2), None)
    );
    assert_eq!(
        header,
        &vec![
            bold("Runtime", TextSize::Xs, UiTone::Default),
            text("Default for new sessions", TextSize::Xs, UiTone::Muted),
        ]
    );
    assert_eq!(
        &children[1..],
        &[control, text("bad runtime", TextSize::Xs, UiTone::Danger)]
    );
}

#[test]
fn a_menu_item_targets_the_action_it_names() {
    let item = MenuItem::new("pick-a", "A", "dyna.test", "service.test", "test.pick")
        .payload(json!({ "pick": "a" }))
        .build();
    assert_eq!(item.id, "pick-a");
    assert_eq!(item.label, "A");
    assert_eq!(item.plugin_id, "dyna.test");
    assert_eq!(item.service, "service.test");
    assert_eq!(item.action_id, "test.pick");
    assert_eq!(item.payload, json!({ "pick": "a" }));
    assert!(!item.active);
}

#[test]
fn a_dropdown_is_a_secondary_button_with_its_items() {
    let item = MenuItem::new("a", "A", "p", "s", "x").build();
    let secondary = Dropdown::new("pick", "Pick").items(vec![item]).build();
    let UiNode::Dropdown {
        variant,
        items,
        menu_animation,
        ..
    } = secondary
    else {
        panic!("not a dropdown");
    };
    assert_eq!(variant, ButtonVariant::Secondary);
    assert_eq!(items.len(), 1);
    assert_eq!(menu_animation, Some(menu_slide_down()));
}

#[test]
fn dropdown_sets_search_and_custom_action() {
    let target = UiActionTarget {
        service: "service.test".to_owned(),
        plugin_id: "dyna.test".to_owned(),
        action_id: "test.custom".to_owned(),
        payload: json!({ "generation": 1 }),
    };
    let node = Dropdown::new("pick", "Pick")
        .search(DropdownSearch::Always)
        .custom_action(Some(target.clone()))
        .build();
    let UiNode::Dropdown {
        search,
        custom_action,
        ..
    } = node
    else {
        panic!("not a dropdown");
    };
    assert_eq!(search, DropdownSearch::Always);
    assert_eq!(custom_action, Some(target));
}

#[test]
fn menu_item_sets_subtitle_and_value() {
    let default = MenuItem::new("a", "A", "p", "s", "x").build();
    assert_eq!(default.subtitle, None);
    assert_eq!(default.value, None);

    let item = MenuItem::new("b", "Claude Sonnet", "p", "s", "x")
        .subtitle("claude-sonnet-4-6")
        .value("claude-sonnet-4-6")
        .build();
    assert_eq!(item.subtitle.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(item.value.as_deref(), Some("claude-sonnet-4-6"));
}
