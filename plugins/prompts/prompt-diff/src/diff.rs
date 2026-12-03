use similar::{ChangeTag, TextDiff};

const HEADER: &str = "[System context updated]";
pub(crate) const REPLACEMENT_HEADER: &str = "[Your current instructions. They replace the system prompt at the start of this conversation.]";

pub(crate) fn replacement(current: &str) -> String {
    format!("{REPLACEMENT_HEADER}\n{current}")
}

pub(crate) fn format_update(baseline: &str, current: &str) -> Option<String> {
    let old_lines: Vec<&str> = baseline.lines().collect();
    let new_lines: Vec<&str> = current.lines().collect();
    if old_lines == new_lines {
        return None;
    }
    let diff = TextDiff::from_slices(&old_lines, &new_lines);
    let mut rendered = Vec::new();
    for group in diff.grouped_ops(0) {
        let Some(first) = group.first() else {
            continue;
        };
        let Some(last) = group.last() else {
            continue;
        };
        let old_range = first.old_range().start..last.old_range().end;
        let new_range = first.new_range().start..last.new_range().end;
        let old_len = old_range.len();
        let new_len = new_range.len();
        let old_start = if old_len == 0 {
            old_range.start
        } else {
            old_range.start + 1
        };
        let new_start = if new_len == 0 {
            new_range.start
        } else {
            new_range.start + 1
        };
        rendered.push(format!("@@ -{old_start},{old_len} +{new_start},{new_len} @@"));
        for op in &group {
            for change in diff.iter_changes(op) {
                let prefix = match change.tag() {
                    ChangeTag::Delete => '-',
                    ChangeTag::Insert => '+',
                    ChangeTag::Equal => ' ',
                };
                rendered.push(format!("{prefix}{}", change.value()));
            }
        }
    }
    (!rendered.is_empty()).then(|| format!("{HEADER}\n{}", rendered.join("\n")))
}
