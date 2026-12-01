use std::collections::HashSet;

use dyna_room::api::SessionRecord;
use dyna_room::types::SessionState;

const GROUPS: [&str; 3] = ["parent", "children", "siblings"];
const TRAILING: [char; 6] = ['.', ',', ';', ':', '!', '?'];

pub(crate) struct Parsed {
    pub text: String,
    pub mentions: Vec<String>,
}

fn mentionable(session: &SessionRecord) -> bool {
    session.state != SessionState::Closed
        && !GROUPS.contains(&session.name.as_str())
        && !(session.name == "root" && session.parent.is_some())
}

fn opens_name(before: Option<char>) -> bool {
    before.is_none_or(|c| matches!(c, ' ' | '\t' | '\n' | '('))
}

fn mention_name(after: &[char]) -> String {
    let word: String = after
        .iter()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(**c, '.' | '_' | ':' | '-'))
        .collect();
    let trimmed = word.trim_end_matches(TRAILING);
    if trimmed.is_empty() {
        word.chars().take(1).collect()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) fn parse_mentions<'a>(
    draft: &str,
    sessions: impl IntoIterator<Item = &'a SessionRecord>,
) -> Parsed {
    let names: HashSet<&str> = sessions
        .into_iter()
        .filter(|s| mentionable(s))
        .map(|s| s.name.as_str())
        .collect();
    let chars: Vec<char> = draft.trim().chars().collect();
    let mut text = String::with_capacity(draft.len());
    let mut mentions: Vec<String> = Vec::new();
    let mut code = 0;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '`' {
            let run = chars[i..].iter().take_while(|&&b| b == '`').count();
            code = match code {
                0 => run,
                open if open == run => 0,
                open => open,
            };
            text.extend(&chars[i..i + run]);
            i += run;
            continue;
        }
        i += 1;
        if code != 0 {
            text.push(c);
            continue;
        }
        if c == '\\' && chars.get(i) == Some(&'@') {
            continue;
        }
        if c == '@' && opens_name(i.checked_sub(2).map(|at| chars[at])) {
            let name = mention_name(&chars[i..]);
            if names.contains(name.as_str()) && !mentions.contains(&name) {
                mentions.push(name);
            }
        }
        text.push(c);
    }
    Parsed { text, mentions }
}
