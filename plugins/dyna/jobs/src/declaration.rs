use dyna_session_contracts::ToolDeclarations;
use nacho_contracts::llm::ToolDef;

use crate::code::{CODE_EXEC, definition};
use crate::host::Host;

const SUMMARY_CHARS: usize = 160;

pub(crate) async fn contribute(host: &dyn Host, declaration: &mut ToolDeclarations) -> bool {
    let Some(index) = declaration
        .tools
        .iter()
        .position(|tool| tool.name == CODE_EXEC)
    else {
        return false;
    };
    let tool = &declaration.tools[index];
    let registered = definition();
    if tool.description != registered.description
        || tool.parameters != registered.parameters
        || !crate::sandbox::has_boxed_capabilities(host, &declaration.session_id)
            .await
            .unwrap_or(false)
    {
        return false;
    }
    if crate::boxed_tools::available(host) {
        enrich(&mut declaration.tools, index);
        declaration.boxed_tool = Some(CODE_EXEC.to_owned());
        return true;
    }
    false
}

fn enrich(tools: &mut [ToolDef], index: usize) {
    let (before, from_code) = tools.split_at_mut(index);
    let (code, after) = from_code.split_at_mut(1);
    let description = &mut code[0].description;
    description.push_str(
        "\n\n`tools.*` requires a supported, provisioned Linux box. In that box's JavaScript, call the tools below with `await tools.<name>(args)`.\n`return await tools.search({ query: 'post' })` shows matches by name or description. An empty query or no argument lists all tools available to this script; `return (await tools.search()).map(t => t.name)` shows just their names.\n`return await tools.describe({ name: 'post' })` shows the full description and `inputSchema` for that exact name.\nUse `tools.call(name, args)` for a tool whose name is also a helper or a JavaScript property. `tools.code_exec` and `tools.run_command` are unavailable; run JavaScript directly or use the bare `run_command` helper. A gated tool returns its usual request receipt; use `await tools.waitForRequest(id)` to read its eventual outcome without reissuing it (an `\"approved\"` outcome means re-call the tool with the same arguments). For inline runs, `await tools.returnImage({ mime_type, data_base64, name })` attaches a small generated PNG/JPEG/GIF/WebP image to the tool result.\n",
    );
    for tool in before
        .iter()
        .chain(after.iter())
        .filter(|tool| !crate::boxed_tools::EXCLUDED_TOOLS.contains(&tool.name.as_str()))
    {
        description.push_str("\n- ");
        description.push_str(&tool.name);
        let summary = first_sentence(&tool.description);
        if !summary.is_empty() {
            description.push_str(": ");
            description.push_str(&summary);
        }
    }
}

fn first_sentence(description: &str) -> String {
    let text = description.trim_start();
    let max_end = text
        .char_indices()
        .nth(SUMMARY_CHARS)
        .map_or(text.len(), |(offset, _)| offset);
    let end = text[..max_end]
        .char_indices()
        .find_map(|(offset, ch)| {
            let end = offset + ch.len_utf8();
            (matches!(ch, '.' | '!' | '?')
                && text[end..].chars().next().is_none_or(char::is_whitespace))
            .then_some(end)
        })
        .unwrap_or(max_end);
    text[..end].split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests;
