use std::process::{Command, Output};

use crate::node_source_with_tools;

mod discovery;

fn run_with_fd_handler(handler_js: &str, code: &str) -> Output {
    let child_source = node_source_with_tools(code);
    let harness = r#"
const { spawn } = require('node:child_process');
const handler = new Function('req', process.argv[1]);
const childSource = process.argv[2];
const child = spawn(process.execPath, ['-e', childSource], {
  stdio: ['ignore', 'pipe', 'pipe', 'pipe'],
  env: { ...process.env, NACHO_TOOL_FD: '3' },
});
const ipc = child.stdio[3];
ipc.setEncoding('utf8');
let buf = '';
ipc.on('data', (chunk) => {
  buf += chunk;
  for (;;) {
    const nl = buf.indexOf('\n');
    if (nl === -1) break;
    const line = buf.slice(0, nl).trim();
    buf = buf.slice(nl + 1);
    if (!line) continue;
    const req = JSON.parse(line);
    const reply = handler(req);
    if (reply === '__CLOSE__') {
      ipc.end();
      continue;
    }
    ipc.write(JSON.stringify({ id: req.id, ...reply }) + '\n');
  }
});
child.stdout.pipe(process.stdout);
child.stderr.pipe(process.stderr);
child.on('exit', (code) => process.exit(code ?? 1));
"#;
    Command::new("node")
        .args(["-e", harness, handler_js, &child_source])
        .output()
        .unwrap()
}

pub(super) fn mocked_script(handler_js: &str, code: &str) -> Vec<u8> {
    let output = run_with_fd_handler(handler_js, code);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    output.stdout
}

#[test]
fn boxed_script_calls_tools_over_nacho_tool_fd_and_gets_structured_failures() {
    let handler = r#"
const assert = require('node:assert/strict');
assert.equal(req.type, 'tool_req');
assert.equal(req.method, 'tools/call');
assert.deepEqual(req.params.arguments, { path: 'README.md' });
return {
  read_file: { result: { ok: true, summary: 'Read 5 bytes', output: 'hello' } },
  run_command: { result: { ok: false, exit_code: 7, output: 'failed' } },
  search: { result: { ok: true, output: 'registered search tool' } },
  then: { result: { ok: true, output: 'registered then tool' } },
  code_exec: { error: { code: 'tool_excluded', message: 'Recursive scripts are not allowed' } },
}[req.params.name];
"#;
    let code = r#"
const assert = require('node:assert/strict');
assert.equal(process.env.NACHO_TOOL_FD, undefined);
assert.equal(process.env.DYNA_BOXED_TOOLS_URL, undefined);
assert.equal(process.env.DYNA_BOXED_TOOLS_BEARER, undefined);
assert.equal(process.env.DYNA_BOXED_TOOLS_SOCKET, undefined);
assert.equal((await tools.read_file({ path: 'README.md' })).output, 'hello');
assert.equal((await tools.call('search', { path: 'README.md' })).output, 'registered search tool');
assert.equal((await tools.call('then', { path: 'README.md' })).output, 'registered then tool');
assert.deepEqual(await tools.run_command({ path: 'README.md' }), { ok: false, exit_code: 7, output: 'failed' });
assert.deepEqual(await tools.code_exec({ path: 'README.md' }), {
  ok: false, code: 'tool_excluded', summary: 'Recursive scripts are not allowed',
});
return 'done';
"#;
    assert_eq!(mocked_script(handler, code), b"done\n");
}

#[test]
fn boxed_script_polls_requests_status_over_nacho_tool_fd() {
    let handler = r#"
globalThis.__polls = (globalThis.__polls || 0) + 1;
if (req.method === 'requests/status' && req.params.id === 'req-1') {
  return { result: { state: 'allowed', result: { ok: true } } };
}
return { error: { code: 'unexpected', message: 'unexpected method' } };
"#;
    let code = r#"
const assert = require('node:assert/strict');
const status = await tools.waitForRequest('req-1');
assert.deepEqual(status, { state: 'allowed', result: { ok: true } });
return 'ok';
"#;
    assert_eq!(mocked_script(handler, code), b"ok\n");
}

#[test]
fn boxed_script_without_nacho_tool_fd_returns_unavailable() {
    let output = Command::new("node")
        .arg("-e")
        .arg(node_source_with_tools(
            "return await tools.post({ text: 'hi' });",
        ))
        .env_remove("NACHO_TOOL_FD")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("boxed_tools_unavailable"), "{stdout}");
}

#[test]
fn boxed_script_reports_stream_closed_when_fd_closes_mid_call() {
    let handler = "return '__CLOSE__';";
    let code = r#"
const assert = require('node:assert/strict');
const res = await tools.post({ text: 'hi' });
assert.equal(res.ok, false);
assert.equal(res.code, 'sandbox_stream_closed');
return 'closed';
"#;
    assert_eq!(mocked_script(handler, code), b"closed\n");
}

#[test]
fn boxed_script_reports_syntax_error_cleanly() {
    let output = run_with_fd_handler("return { result: {} };", "return (");
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("SyntaxError"));
}

#[test]
fn boxed_script_return_image_enforces_768kib_frame_cap_and_keeps_stream_open() {
    let handler = r#"
if (req.method === 'images/return') {
  return { result: { ok: true, id: 'img_1', name: req.params.name, mime_type: req.params.mime_type, size_bytes: 68 } };
}
if (req.method === 'tools/call' && req.params.name === 'ping') {
  return { result: { ok: true, output: 'pong' } };
}
return { error: { code: 'unexpected', message: 'unexpected method' } };
"#;
    let code = r#"
const assert = require('node:assert/strict');
const huge = 'A'.repeat(768 * 1024);
const rejected = await tools.returnImage({ mime_type: 'image/png', data_base64: huge, name: 'huge.png' });
assert.equal(rejected.ok, false);
assert.equal(rejected.code, 'image_too_large');
const small = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=';
const ok = await tools.returnImage({ mime_type: 'image/png', data_base64: small, name: 'ok.png' });
assert.equal(ok.ok, true);
assert.equal(ok.id, 'img_1');
const after = await tools.ping({});
assert.equal(after.output, 'pong');
return 'stream-alive';
"#;
    assert_eq!(mocked_script(handler, code), b"stream-alive\n");
}
