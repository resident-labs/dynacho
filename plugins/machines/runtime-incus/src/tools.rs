use std::sync::atomic::{AtomicU64, Ordering};

use nacho_contracts::llm::ToolDef;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, ListToolsRes};
use serde_json::{Value, json};

use crate::api::{IncusRuntimeConfig, InstanceRecord};
use crate::client::{self, ExecTimings};
use crate::host::{Host, HostError};
use crate::manifest::RUNTIME_ID;

pub(crate) fn list_defs() -> ListToolsRes {
    ListToolsRes {
        tools: vec![
            run_command_def(),
            read_file_def(),
            write_file_def(),
            edit_file_def(),
            list_files_def(),
            grep_def(),
            code_exec_def(),
        ],
    }
}

fn run_command_def() -> ToolDef {
    tool(
        "run_command",
        "Run a shell command inside the Incus sandbox instance.",
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string" },
                "cwd": { "type": "string" }
            },
            "required": ["command"]
        }),
    )
}

fn read_file_def() -> ToolDef {
    tool(
        "read_file",
        "Read a file inside the Incus sandbox instance.",
        json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        }),
    )
}

fn write_file_def() -> ToolDef {
    tool(
        "write_file",
        "Write content to a file inside the Incus sandbox instance.",
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" }
            },
            "required": ["path", "content"]
        }),
    )
}

fn edit_file_def() -> ToolDef {
    tool(
        "edit_file",
        "Replace an exact text snippet in a file inside the Incus sandbox instance.",
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "old_text": { "type": "string" },
                "new_text": { "type": "string" }
            },
            "required": ["path", "old_text", "new_text"]
        }),
    )
}

fn list_files_def() -> ToolDef {
    tool(
        "list_files",
        "List files under a directory inside the Incus sandbox instance.",
        json!({
            "type": "object",
            "properties": { "path": { "type": "string" } }
        }),
    )
}

fn grep_def() -> ToolDef {
    tool(
        "grep",
        "Search file contents inside the Incus sandbox instance.",
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "path": { "type": "string" }
            },
            "required": ["query"]
        }),
    )
}

fn code_exec_def() -> ToolDef {
    tool(
        "code_exec",
        "Execute JavaScript inside the Incus sandbox instance with workspace helpers: read_file(path), write_file(path, content), edit_file(path, old_text, new_text), list_files(path?), grep(query, path?), search_files(query, path?), and run_command(command, cwd?). Supports top-level await and returning a value.",
        json!({
            "type": "object",
            "properties": {
                "code": { "type": "string" },
                "description": { "type": "string" }
            },
            "required": ["code"]
        }),
    )
}

pub(crate) async fn invoke<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    record: &InstanceRecord,
    req: InvokeToolReq,
) -> Result<(InvokeToolRes, Option<ExecTimings>), HostError> {
    match req.tool_name.as_str() {
        "run_command" => run_command(host, config, record, &req.arguments).await,
        "read_file" => read_file(host, config, record, &req.arguments)
            .await
            .map(|res| (res, None)),
        "write_file" => write_file(host, config, record, &req.arguments)
            .await
            .map(|res| (res, None)),
        "edit_file" => edit_file(host, config, record, &req.arguments)
            .await
            .map(|res| (res, None)),
        "list_files" => list_files(host, config, record, &req.arguments).await,
        "grep" => grep(host, config, record, &req.arguments).await,
        "code_exec" => code_exec(host, config, record, &req.arguments).await,
        other => Ok((tool_err(format!("unknown incus sandbox tool '{other}'")), None)),
    }
}

async fn run_command<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    record: &InstanceRecord,
    args: &Value,
) -> Result<(InvokeToolRes, Option<ExecTimings>), HostError> {
    let command = str_arg(args, "command");
    if command.is_empty() {
        return Ok((tool_err("command is required".to_owned()), None));
    }
    let cwd = non_empty_arg(args, "cwd").unwrap_or(&config.workspace_dir);
    let res = client::exec_command(host, config, &record.instance_name, command, cwd).await?;
    let combined = combine_output(&res.stdout, &res.stderr);
    Ok((
        InvokeToolRes {
            ok: res.exit_code == 0,
            summary: format!("exit {}", res.exit_code),
            output: combined,
            file_path: None,
            additions: 0,
            deletions: 0,
            backend_used: Some(RUNTIME_ID.to_owned()),
            exit_code: Some(res.exit_code),
        },
        Some(res.timings),
    ))
}

async fn read_file<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    record: &InstanceRecord,
    args: &Value,
) -> Result<InvokeToolRes, HostError> {
    let path = str_arg(args, "path");
    if path.is_empty() {
        return Ok(tool_err("path is required".to_owned()));
    }
    let resolved = resolve_path(&config.workspace_dir, path);
    let content = client::read_file(host, config, &record.instance_name, &resolved).await?;
    Ok(InvokeToolRes {
        ok: true,
        summary: format!("read {resolved}"),
        output: content,
        file_path: Some(resolved),
        additions: 0,
        deletions: 0,
        backend_used: Some(RUNTIME_ID.to_owned()),
        exit_code: Some(0),
    })
}

async fn write_file<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    record: &InstanceRecord,
    args: &Value,
) -> Result<InvokeToolRes, HostError> {
    let path = str_arg(args, "path");
    if path.is_empty() {
        return Ok(tool_err("path is required".to_owned()));
    }
    let content = args.get("content").and_then(Value::as_str).unwrap_or("");
    let resolved = resolve_path(&config.workspace_dir, path);
    client::write_file(host, config, &record.instance_name, &resolved, content).await?;
    Ok(InvokeToolRes {
        ok: true,
        summary: format!("wrote {resolved}"),
        output: format!("Wrote {} bytes to {resolved}", content.len()),
        file_path: Some(resolved),
        additions: 0,
        deletions: 0,
        backend_used: Some(RUNTIME_ID.to_owned()),
        exit_code: Some(0),
    })
}

async fn edit_file<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    record: &InstanceRecord,
    args: &Value,
) -> Result<InvokeToolRes, HostError> {
    let path = str_arg(args, "path");
    if path.is_empty() {
        return Ok(tool_err("path is required".to_owned()));
    }
    let old_text = args.get("old_text").and_then(Value::as_str).unwrap_or("");
    if old_text.is_empty() {
        return Ok(tool_err("old_text is required".to_owned()));
    }
    let new_text = args.get("new_text").and_then(Value::as_str).unwrap_or("");
    let resolved = resolve_path(&config.workspace_dir, path);
    let content = client::read_file(host, config, &record.instance_name, &resolved).await?;
    if !content.contains(old_text) {
        return Ok(tool_err(format!("old_text not found in {resolved}")));
    }
    let updated = content.replacen(old_text, new_text, 1);
    client::write_file(host, config, &record.instance_name, &resolved, &updated).await?;
    Ok(InvokeToolRes {
        ok: true,
        summary: format!("edited {resolved}"),
        output: format!("Updated {resolved}"),
        file_path: Some(resolved),
        additions: 0,
        deletions: 0,
        backend_used: Some(RUNTIME_ID.to_owned()),
        exit_code: Some(0),
    })
}

static CODEMODE_SEQ: AtomicU64 = AtomicU64::new(1);

const CODEMODE_PRELUDE: &str = r#"const fs = require('fs');
const path = require('path');
const cp = require('child_process');
const WORKSPACE = process.cwd();
const _res = (p) => path.resolve(WORKSPACE, p || '.');
const read_file = (p) => fs.readFileSync(_res(p), 'utf8');
const write_file = (p, content) => {
  const f = _res(p);
  fs.mkdirSync(path.dirname(f), { recursive: true });
  fs.writeFileSync(f, String(content), 'utf8');
  return `Wrote ${Buffer.byteLength(String(content))} bytes to ${f}`;
};
const edit_file = (p, oldText, newText) => {
  const f = _res(p);
  const cur = fs.readFileSync(f, 'utf8');
  if (!cur.includes(oldText)) throw new Error(`old_text not found in ${f}`);
  fs.writeFileSync(f, cur.replace(oldText, () => newText), 'utf8');
  return `Updated ${f}`;
};
const list_files = (p) => fs.readdirSync(_res(p));
const run_command = (command, cwd) => {
  const r = cp.spawnSync('sh', ['-lc', String(command)], {
    cwd: cwd ? _res(cwd) : WORKSPACE,
    encoding: 'utf8',
    maxBuffer: 10 * 1024 * 1024,
  });
  return { exit_code: r.status ?? 1, stdout: r.stdout || '', stderr: r.stderr || '' };
};
const grep = (query, p) => {
  const r = cp.spawnSync('grep', ['-rn', '--', String(query), _res(p)], {
    cwd: WORKSPACE,
    encoding: 'utf8',
    maxBuffer: 10 * 1024 * 1024,
  });
  return r.stdout || '';
};
const search_files = grep;
(async () => {
  const __result = await (async () => {
"#;

const CODEMODE_EPILOGUE: &str = r#"
  })();
  if (__result !== undefined) {
    console.log(typeof __result === 'string' ? __result : JSON.stringify(__result, null, 2));
  }
})().catch((err) => {
  console.error(err && err.stack ? err.stack : String(err));
  process.exit(1);
});
"#;

async fn code_exec<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    record: &InstanceRecord,
    args: &Value,
) -> Result<(InvokeToolRes, Option<ExecTimings>), HostError> {
    let code = args
        .get("code")
        .or_else(|| args.get("command"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if code.is_empty() {
        return Ok((tool_err("code is required".to_owned()), None));
    }
    let seq = CODEMODE_SEQ.fetch_add(1, Ordering::Relaxed);
    let script_path = format!("/tmp/.nacho_codemode_{seq}.cjs");
    let script = format!("{CODEMODE_PRELUDE}{code}{CODEMODE_EPILOGUE}");
    client::write_file(host, config, &record.instance_name, &script_path, &script).await?;
    let cmd = format!("node {script_path}; rc=$?; rm -f {script_path}; exit $rc");
    let res = client::exec_command(
        host,
        config,
        &record.instance_name,
        &cmd,
        &config.workspace_dir,
    )
    .await?;
    let combined = combine_output(&res.stdout, &res.stderr);
    Ok((
        InvokeToolRes {
            ok: res.exit_code == 0,
            summary: format!("exit {}", res.exit_code),
            output: combined,
            file_path: None,
            additions: 0,
            deletions: 0,
            backend_used: Some(RUNTIME_ID.to_owned()),
            exit_code: Some(res.exit_code),
        },
        Some(res.timings),
    ))
}

async fn list_files<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    record: &InstanceRecord,
    args: &Value,
) -> Result<(InvokeToolRes, Option<ExecTimings>), HostError> {
    let dir = non_empty_arg(args, "path")
        .map(|p| resolve_path(&config.workspace_dir, p))
        .unwrap_or_else(|| config.workspace_dir.clone());
    let cmd = format!("ls -la -- {}", shell_quote(&dir));
    let res = client::exec_command(
        host,
        config,
        &record.instance_name,
        &cmd,
        &config.workspace_dir,
    )
    .await?;
    Ok((
        InvokeToolRes {
            ok: res.exit_code == 0,
            summary: format!("listed {dir}"),
            output: combine_output(&res.stdout, &res.stderr),
            file_path: Some(dir),
            additions: 0,
            deletions: 0,
            backend_used: Some(RUNTIME_ID.to_owned()),
            exit_code: Some(res.exit_code),
        },
        Some(res.timings),
    ))
}

async fn grep<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    record: &InstanceRecord,
    args: &Value,
) -> Result<(InvokeToolRes, Option<ExecTimings>), HostError> {
    let query = str_arg(args, "query");
    if query.is_empty() {
        return Ok((tool_err("query is required".to_owned()), None));
    }
    let dir = non_empty_arg(args, "path")
        .map(|p| resolve_path(&config.workspace_dir, p))
        .unwrap_or_else(|| config.workspace_dir.clone());
    let cmd = format!(
        "grep -rn -- {} {} || true",
        shell_quote(query),
        shell_quote(&dir)
    );
    let res = client::exec_command(
        host,
        config,
        &record.instance_name,
        &cmd,
        &config.workspace_dir,
    )
    .await?;
    Ok((
        InvokeToolRes {
            ok: res.exit_code == 0,
            summary: format!("searched {dir}"),
            output: combine_output(&res.stdout, &res.stderr),
            file_path: Some(dir),
            additions: 0,
            deletions: 0,
            backend_used: Some(RUNTIME_ID.to_owned()),
            exit_code: Some(res.exit_code),
        },
        Some(res.timings),
    ))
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
        backend_used: Some(RUNTIME_ID.to_owned()),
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
