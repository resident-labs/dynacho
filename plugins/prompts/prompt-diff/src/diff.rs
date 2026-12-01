const HEADER: &str = "[System context updated]";
pub(crate) const REPLACEMENT_HEADER: &str = "[Your current instructions. They replace the system prompt at the start of this conversation.]";
const MAX_LCS_LINES: usize = 500;

pub(crate) fn replacement(current: &str) -> String {
    format!("{REPLACEMENT_HEADER}\n{current}")
}

pub(crate) fn format_update(baseline: &str, current: &str) -> Option<String> {
    if baseline == current {
        return None;
    }
    if baseline.is_empty() {
        return Some(format!("{HEADER}\n{current}"));
    }
    let old_lines: Vec<&str> = baseline.lines().collect();
    let new_lines: Vec<&str> = current.lines().collect();
    if old_lines.len() > MAX_LCS_LINES || new_lines.len() > MAX_LCS_LINES {
        return Some(format!("{HEADER}\n{current}"));
    }
    let dp = lcs_table(&old_lines, &new_lines);
    let changes = diff_lines(&old_lines, &new_lines, &dp);
    if changes.is_empty() {
        return Some(format!("{HEADER}\n{current}"));
    }
    let rendered = changes.join("\n");
    if !current.is_empty() && rendered.len() > current.len() {
        Some(format!("{HEADER}\n{current}"))
    } else {
        Some(format!("{HEADER}\n{rendered}"))
    }
}

fn lcs_table(old: &[&str], new: &[&str]) -> Vec<Vec<usize>> {
    let mut dp = vec![vec![0usize; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            dp[i][j] = if old[i] == new[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    dp
}

fn diff_lines(old: &[&str], new: &[&str], dp: &[Vec<usize>]) -> Vec<String> {
    let mut changes = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < old.len() && j < new.len() {
        if old[i] == new[j] {
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            changes.push(format!("- {}", old[i]));
            i += 1;
        } else {
            changes.push(format!("+ {}", new[j]));
            j += 1;
        }
    }
    for line in &old[i..] {
        changes.push(format!("- {line}"));
    }
    for line in &new[j..] {
        changes.push(format!("+ {line}"));
    }
    changes
}
