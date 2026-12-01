use crate::models::ServiceMode;

pub const CREW_PRELUDE: &str = include_str!("crew_prelude.js");

pub const CREW_API: &str = "state, args, phase, log, console, status, agent, run, merge, post, serve, parallel, pipeline, workflow, Date, Math";

pub fn rewrite_meta_export(source: &str) -> String {
    let prefix_end = leading_trivia_len(source);
    let tail = &source[prefix_end..];
    let Some(decl_len) = match_export_const_meta(tail) else {
        return source.to_owned();
    };
    let mut out = String::with_capacity(source.len());
    out.push_str(&source[..prefix_end]);
    out.push_str("const meta");
    out.push_str(&tail[decl_len..]);
    out
}

pub fn build_script_envelope(
    source: &str,
    args: &str,
    parent: &str,
    depth: u32,
    service: Option<&ServiceMode>,
) -> Result<String, serde_json::Error> {
    let effective_args = if args.is_empty() { "null" } else { args };
    let args_literal = serde_json::to_string(effective_args)?;
    let parent_literal = serde_json::to_string(parent)?;
    let service_json = serde_json::to_string(&service)?;
    let service_literal = serde_json::to_string(&service_json)?;
    let rewritten = rewrite_meta_export(source);
    Ok(format!(
        "async function script({{{CREW_API}}}) {{{{{rewritten}\n}}}}\nreturn await ({CREW_PRELUDE})(dyna.call, dyna.send, {args_literal}, {parent_literal}, {depth}, {service_literal})(script)"
    ))
}

fn leading_trivia_len(source: &str) -> usize {
    let mut pos = 0;
    let bytes = source.as_bytes();
    while pos < bytes.len() {
        let rest = &source[pos..];
        if bytes[pos].is_ascii_whitespace() {
            pos += 1;
        } else if let Some(after) = rest.strip_prefix("//") {
            let Some(nl) = after.find('\n') else {
                break;
            };
            pos += 2 + nl + 1;
        } else if let Some(after) = rest.strip_prefix("/*") {
            let Some(end) = after.find("*/") else {
                break;
            };
            pos += 2 + end + 2;
        } else {
            break;
        }
    }
    pos
}

fn match_export_const_meta(text: &str) -> Option<usize> {
    let after_export = text.strip_prefix("export")?;
    let ws1 = count_leading_ws(after_export);
    if ws1 == 0 {
        return None;
    }
    let after_const = after_export[ws1..].strip_prefix("const")?;
    let ws2 = count_leading_ws(after_const);
    if ws2 == 0 {
        return None;
    }
    let after_meta = after_const[ws2..].strip_prefix("meta")?;
    if after_meta
        .as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return None;
    }
    Some(text.len() - after_meta.len())
}

fn count_leading_ws(text: &str) -> usize {
    text.bytes()
        .take_while(u8::is_ascii_whitespace)
        .count()
}
