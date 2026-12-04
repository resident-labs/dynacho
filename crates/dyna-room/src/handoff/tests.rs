use super::*;

#[test]
fn composed_span_leaves_the_entire_original_input_and_attachment_suffix() {
    let context = format!("{COVERAGE_PREFIX} Héllo\n> User message:\n> tool output");
    let input = "user's request\n\nUser message:\nmore text";
    let (mut prompt, prefix_bytes) = compose_inline(&context, input);
    prompt.push_str("\n\n[Attachments: appendix.md]");
    assert!(could_carry_inline(&prompt));
    assert_eq!(
        split_marked_input(&prompt, prefix_bytes),
        Some((
            context.as_str(),
            "user's request\n\nUser message:\nmore text\n\n[Attachments: appendix.md]"
        ))
    );
}

#[test]
fn a_marker_must_name_an_in_bounds_utf8_span_ending_at_the_separator() {
    let (prompt, prefix_bytes) = compose_inline("É", "text");
    for bad in [1, prefix_bytes - 1, prompt.len() + 1] {
        assert_eq!(split_marked_input(&prompt, bad), None);
    }
    assert_eq!(
        split_marked_input(&prompt, prefix_bytes),
        Some(("É", "text"))
    );
}
