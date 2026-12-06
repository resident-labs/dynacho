use nacho_contracts::llm::ToolDef;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, ListToolsRes};
use serde_json::{Value, json};

use crate::api::{BoatRuntimeConfig, VmRecord};
use crate::client;
use crate::host::{Host, HostError};

pub(crate) fn list_defs() -> ListToolsRes {
    ListToolsRes {
        tools: vec![
            tool(
                "run_command",
                "Run a shell command inside the boat.dev Ubuntu VM.",
                json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" },
                        "cwd": { "type": "string" }
                    },
                    "required": ["command"]
                }),
            ),
            sandbox_file_page::definition(),
            tool(
                "write_file",
                "Write content to a file inside the boat.dev Ubuntu VM.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    },
                    "required": ["path", "content"]
                }),
            ),
            tool(
                "list_files",
                "List files under a directory inside the boat.dev Ubuntu VM.",
                json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } }
                }),
            ),
            tool(
                "search_files",
                "Search file contents for literal text, case-insensitively. Use grep -E or rg in the shell for patterns.",
                json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "path": { "type": "string" }
                    },
                    "required": ["query"]
                }),
            ),
        ],
    }
}

pub(crate) async fn invoke<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    record: &VmRecord,
    req: InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    match req.tool_name.as_str() {
        "run_command" => run_command(host, config, record, &req.arguments).await,
        "read_file" => read_file(host, config, record, &req.arguments).await,
        "write_file" => write_file(host, config, record, &req.arguments).await,
        "list_files" => list_files(host, config, record, &req.arguments).await,
        "search_files" => search_files(host, config, record, &req.arguments).await,
        other => Ok(tool_err(format!("unknown boat sandbox tool '{other}'"))),
    }
}

async fn run_command<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    record: &VmRecord,
    args: &Value,
) -> Result<InvokeToolRes, HostError> {
    let command = str_arg(args, "command");
    if command.is_empty() {
        return Ok(tool_err("command is required".to_owned()));
    }
    let cwd = non_empty_arg(args, "cwd").unwrap_or(&config.workspace_dir);
    let wrapped = format!("cd {} && {command}", shell_quote(cwd));
    let res = client::exec_command(host, config, &record.sandbox_id, &wrapped).await?;
    let combined = combine_output(&res.stdout, &res.stderr);
    let exit_code = res.exit_code.unwrap_or_default();
    Ok(InvokeToolRes {
        ok: exit_code == 0,
        summary: format!("exit {exit_code}"),
        output: combined,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: Some("boat".to_owned()),
        run_id: None,
        images: Vec::new(),
        exit_code: Some(exit_code),
    })
}

async fn read_file<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    record: &VmRecord,
    args: &Value,
) -> Result<InvokeToolRes, HostError> {
    let args = match sandbox_file_page::ReadArgs::parse(args) {
        Ok(args) => args,
        Err(message) => return Ok(tool_err(message.to_owned())),
    };
    let resolved = resolve_path(&config.workspace_dir, args.path());
    let content = client::read_file(host, config, &record.sandbox_id, &resolved).await?;
    let output = match args.render(&content) {
        Ok(output) => output,
        Err(message) => return Ok(tool_err(message.to_owned())),
    };
    Ok(InvokeToolRes {
        ok: true,
        summary: format!("read {resolved}"),
        output,
        file_path: Some(resolved),
        additions: 0,
        deletions: 0,
        backend_used: Some("boat".to_owned()),
        run_id: None,
        images: Vec::new(),
        exit_code: Some(0),
    })
}

async fn write_file<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    record: &VmRecord,
    args: &Value,
) -> Result<InvokeToolRes, HostError> {
    let path = str_arg(args, "path");
    if path.is_empty() {
        return Ok(tool_err("path is required".to_owned()));
    }
    let content = args.get("content").and_then(Value::as_str).unwrap_or("");
    let resolved = resolve_path(&config.workspace_dir, path);
    client::write_file(host, config, &record.sandbox_id, &resolved, content).await?;
    Ok(InvokeToolRes {
        ok: true,
        summary: format!("wrote {resolved}"),
        output: format!("Wrote {} bytes to {resolved}", content.len()),
        file_path: Some(resolved),
        additions: 0,
        deletions: 0,
        backend_used: Some("boat".to_owned()),
        run_id: None,
        images: Vec::new(),
        exit_code: Some(0),
    })
}

async fn list_files<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    record: &VmRecord,
    args: &Value,
) -> Result<InvokeToolRes, HostError> {
    let dir = non_empty_arg(args, "path")
        .map(|p| resolve_path(&config.workspace_dir, p))
        .unwrap_or_else(|| config.workspace_dir.clone());
    let cmd = format!("ls -la -- {}", shell_quote(&dir));
    let res = client::exec_command(host, config, &record.sandbox_id, &cmd).await?;
    let exit_code = res.exit_code.unwrap_or_default();
    Ok(InvokeToolRes {
        ok: exit_code == 0,
        summary: format!("listed {dir}"),
        output: combine_output(&res.stdout, &res.stderr),
        file_path: Some(dir),
        additions: 0,
        deletions: 0,
        backend_used: Some("boat".to_owned()),
        run_id: None,
        images: Vec::new(),
        exit_code: Some(exit_code),
    })
}

async fn search_files<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    record: &VmRecord,
    args: &Value,
) -> Result<InvokeToolRes, HostError> {
    let Some(query) = args["query"].as_str().filter(|query| !query.is_empty()) else {
        return Ok(tool_err("query must be non-empty literal text".to_owned()));
    };
    if query.contains(['\n', '\0']) {
        return Ok(tool_err(
            "query must be one line of literal text without NUL; use the shell for other searches"
                .to_owned(),
        ));
    }
    let dir = args["path"]
        .as_str()
        .filter(|p| !p.is_empty())
        .map(|p| resolve_path(&config.workspace_dir, p))
        .unwrap_or_else(|| config.workspace_dir.clone());
    if dir.contains('\0') {
        return Ok(tool_err("search path must not contain NUL".to_owned()));
    }
    let cmd = format!("grep -F -rin -- {} {}", shell_quote(query), shell_quote(&dir));
    let res = client::exec_command(host, config, &record.sandbox_id, &cmd).await?;
    let output = combine_output(&res.stdout, &res.stderr);
    let exit_code = res.exit_code.ok_or_else(|| {
        HostError::new(
            "boat_exec_status",
            format!("Boat search response omitted the command exit code. {output}"),
        )
    })?;
    Ok(InvokeToolRes {
        ok: matches!(exit_code, 0 | 1),
        summary: match exit_code {
            0 => format!("searched {dir}"),
            1 => format!("no matches in {dir}"),
            code => format!("search failed in {dir} (exit {code})"),
        },
        output,
        file_path: Some(dir),
        additions: 0,
        deletions: 0,
        backend_used: Some("boat".to_owned()),
        run_id: None,
        images: Vec::new(),
        exit_code: Some(exit_code),
    })
}

fn tool(name: &str, description: &str, parameters: Value) -> ToolDef {
    ToolDef {
        name: name.to_owned(),
        description: description.to_owned(),
        parameters,
    }
}

fn tool_err(message: String) -> InvokeToolRes {
    InvokeToolRes {
        ok: false,
        summary: message.clone(),
        output: message,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: Some("boat".to_owned()),
        run_id: None,
        images: Vec::new(),
        exit_code: Some(1),
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or("").trim()
}

fn non_empty_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    let val = str_arg(args, key);
    (!val.is_empty()).then_some(val)
}

fn resolve_path(workspace: &str, path: &str) -> String {
    if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("{}/{}", workspace.trim_end_matches('/'), path)
    }
}

fn combine_output(stdout: &str, stderr: &str) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (false, true) => stdout.to_owned(),
        (true, false) => stderr.to_owned(),
        (false, false) => format!("{stdout}\n{stderr}"),
        (true, true) => String::new(),
    }
}

pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
