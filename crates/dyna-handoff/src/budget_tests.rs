use super::*;

fn input(user_text: &str) -> BudgetInput<'_> {
    BudgetInput {
        token_cap: None,
        user_text,
        attachments: &[],
        model_context_window: None,
        native_context_estimate: 0,
        usage: None,
    }
}

#[test]
fn token_cap_defaults_and_clamps_before_the_byte_ceiling() {
    for (token_cap, expected) in [
        (None, 64_000),
        (Some(0), 4_096),
        (Some(1_023), 4_096),
        (Some(5_000), 20_000),
        (Some(64_000), 64_000),
        (Some(u64::MAX), 64_000),
    ] {
        assert_eq!(
            handoff_budget(BudgetInput {
                token_cap,
                ..input("")
            }),
            expected
        );
    }
}

#[test]
fn reserves_ceil_quarter_bounded_by_minimum_and_ceil_half() {
    for (window, expected) in [(8_001, 3_998), (40_000, 23_998), (80_001, 59_998)] {
        let given = BudgetInput {
            model_context_window: Some(window),
            ..input("")
        };
        assert_eq!(handoff_budget(given), expected);
    }
}

#[test]
fn reported_usage_and_window_bounds_include_json_and_attachments() {
    let prompt = "é\n\0\"🙂";
    let current = json_string_bytes(prompt) + 8_192 + 4_096;
    let given = BudgetInput {
        attachments: &[AttachmentKind::Image, AttachmentKind::Other],
        model_context_window: Some(63_000),
        native_context_estimate: u64::MAX,
        usage: Some(ContextUsage {
            used_tokens: 500,
            max_tokens: Some(55_000),
            auto_compact_threshold: Some(51_000),
        }),
        ..input(prompt)
    };
    assert_eq!(handoff_budget(given), 51_000 - 16_000 - 500 - current);
    let usage = Some(ContextUsage {
        auto_compact_threshold: None,
        ..given.usage.unwrap()
    });
    assert_eq!(
        handoff_budget(BudgetInput { usage, ..given }),
        55_000 - 16_000 - 500 - current
    );
    assert_eq!(
        handoff_budget(BudgetInput {
            model_context_window: Some(45_000),
            usage,
            ..given
        }),
        45_000 - 16_000 - 500 - current
    );
    assert_eq!(
        handoff_budget(BudgetInput {
            model_context_window: None,
            usage,
            ..given
        }),
        55_000 - 16_000 - 500 - current
    );
    assert_eq!(
        handoff_budget(BudgetInput {
            usage: None,
            ..given
        }),
        0
    );
}

#[test]
fn counts_plain_utf8_and_json_control_escapes() {
    for text in ["", "plain", "💡é\\\"", "\0\x01\x08\t\n\x0c\r\x1f"] {
        assert_eq!(
            json_string_bytes(text),
            serde_json::to_vec(text).unwrap().len()
        );
    }
}
