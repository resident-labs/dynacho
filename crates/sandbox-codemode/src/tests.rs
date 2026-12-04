use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{BOXED_TOOLS_BOOTSTRAP, node_source_with_tools};

fn fixture_dir(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("boxed-{label}-{}", std::process::id()))
}

fn bootstrap(dir: &Path, lifetime_ms: u128) -> (String, String) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let output = Command::new("node")
        .args(["-e", BOXED_TOOLS_BOOTSTRAP])
        .arg(dir)
        .arg((now + lifetime_ms).to_string())
        .arg(lifetime_ms.to_string())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let reply = String::from_utf8(output.stdout).unwrap();
    let (socket, digest) = reply.split_once(' ').unwrap();
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|ch| ch.is_ascii_hexdigit()));
    assert!(dir.join(socket).exists());
    (socket.to_owned(), digest.to_owned())
}

fn script(dir: &Path, socket: &str, source: impl AsRef<std::ffi::OsStr>) -> Output {
    Command::new("node")
        .arg("-e")
        .arg(source)
        .env(
            "DYNA_BOXED_TOOLS_URL",
            "http://box-fixture.invalid/mcp/boxed/s1/run1",
        )
        .env("DYNA_BOXED_TOOLS_SOCKET", socket)
        .env("d", dir)
        .output()
        .unwrap()
}

#[test]
fn boxed_script_discovers_tools_calls_them_and_gets_structured_failures() {
    let mock = r#"
const assert = require('node:assert/strict');
globalThis.fetch = async (url, options) => {
  assert.equal(url, 'http://box-fixture.invalid/mcp/boxed/s1/run1');
  assert.match(options.headers.Authorization, /^Bearer [a-f0-9]{64}$/);
  assert.equal(options.redirect, 'error');
  const { method, params } = JSON.parse(options.body);
  let payload;
  if (method === 'tools/list') {
    assert.deepEqual(params, {});
    payload = globalThis.mockListError
      ? { error: { message: 'Could not list tools', data: { code: 'storage_error' } } }
      : { result: { tools: [{
          name: 'read_file', description: 'Read a workspace file',
          inputSchema: { type: 'object', properties: { path: { type: 'string' } }, required: ['path'] },
        }, {
          name: 'post', description: 'Send a message',
          inputSchema: { type: 'object', properties: { text: { type: 'string' } }, required: ['text'] },
        }] } };
  } else {
    assert.equal(method, 'tools/call');
    assert.deepEqual(params.arguments, { path: 'README.md' });
    payload = {
      read_file: { result: { ok: true, summary: 'Read 5 bytes', output: 'hello' } },
      run_command: { result: { ok: false, exit_code: 7, output: 'failed' } },
      search: { result: { ok: true, output: 'registered search tool' } },
      then: { result: { ok: true, output: 'registered then tool' } },
      code_exec: { error: { message: 'Recursive scripts are not allowed', data: { code: 'tool_excluded' } } },
    }[params.name];
  }
  return { ok: true, json: async () => payload };
};
"#;
    let code = r#"
const assert = require('node:assert/strict');
assert.equal(process.env.DYNA_BOXED_TOOLS_URL, undefined);
assert.equal(process.env.DYNA_BOXED_TOOLS_BEARER, undefined);
assert.equal(process.env.DYNA_BOXED_TOOLS_SOCKET, undefined);
const names = (results) => results.map(({ name }) => name);
assert.deepEqual(names(await tools.search('WORKSPACE')), ['read_file']);
assert.deepEqual(names(await tools.search({ query: 'POST' })), ['post']);
assert.deepEqual(names(await tools.search('')), ['read_file', 'post']);
assert.deepEqual(names(await tools.search({ query: '' })), ['read_file', 'post']);
assert.deepEqual(names(await tools.search()), ['read_file', 'post']);
const post = {
  name: 'post', description: 'Send a message',
  inputSchema: { type: 'object', properties: { text: { type: 'string' } }, required: ['text'] },
};
assert.deepEqual(await tools.describe('post'), post);
assert.deepEqual(await tools.describe({ name: 'post' }), post);
assert.equal((await tools.describe({ name: 'POST' })).code, 'tool_unavailable');
assert.deepEqual(await tools.search({ query: 'code_exec' }), []);
assert.deepEqual(await tools.describe({ name: 'code_exec' }), {
  ok: false, code: 'tool_unavailable', summary: 'Tool code_exec is not available in this session.',
});
assert.equal((await tools.read_file({ path: 'README.md' })).output, 'hello');
assert.equal((await tools.call('search', { path: 'README.md' })).output, 'registered search tool');
assert.equal((await tools.call('then', { path: 'README.md' })).output, 'registered then tool');
assert.deepEqual(await tools.run_command({ path: 'README.md' }), { ok: false, exit_code: 7, output: 'failed' });
assert.deepEqual(await tools.code_exec({ path: 'README.md' }), {
  ok: false, code: 'tool_excluded', summary: 'Recursive scripts are not allowed',
});
globalThis.mockListError = true;
const listError = { ok: false, code: 'storage_error', summary: 'Could not list tools' };
assert.deepEqual(await tools.search({ query: 'post' }), listError);
assert.deepEqual(await tools.describe({ name: 'post' }), listError);
const badQuery = {
  ok: false, code: 'invalid_params', summary: 'tools.search expects a query string or { query: string }.',
};
for (const input of [null, 1, [], {}, { query: 1 }]) {
  assert.deepEqual(await tools.search(input), badQuery);
}
const badName = {
  ok: false, code: 'invalid_params', summary: 'tools.describe expects a non-empty tool name or { name: string }.',
};
for (const input of [undefined, null, '', ' ', [], {}, { name: 1 }]) {
  assert.deepEqual(await tools.describe(input), badName);
}
return 'done';
"#;
    let dir = fixture_dir("valid");
    let (socket, _) = bootstrap(&dir, 10_000);
    let output = script(
        &dir,
        &socket,
        format!("{mock}{}", node_source_with_tools(code)),
    );
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    std::fs::remove_dir(dir).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"done\n");
    assert!(output.stderr.is_empty());
}

#[test]
fn boxed_script_consumes_credential_before_a_syntax_failure() {
    let dir = fixture_dir("syntax");
    let (socket, _) = bootstrap(&dir, 10_000);
    let output = script(&dir, &socket, node_source_with_tools("return ("));
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    std::fs::remove_dir(dir).unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("SyntaxError"));
}

#[test]
fn abandoned_bootstrap_does_not_block_a_second_attempt_in_the_same_directory() {
    let dir = fixture_dir("abandoned");
    let (abandoned, abandoned_digest) = bootstrap(&dir, 4_000);
    let (resumed, resumed_digest) = bootstrap(&dir, 10_000);
    assert_ne!(abandoned, resumed);
    assert_ne!(abandoned_digest, resumed_digest);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);

    let mock = format!(
        r#"
const assert = require('node:assert/strict');
const {{ createHash }} = require('node:crypto');
globalThis.fetch = async (_, {{ headers }}) => {{
  const bearer = headers.Authorization.split(' ')[1];
  assert.equal(createHash('sha256').update(bearer).digest('hex'), '{resumed_digest}');
  return {{ ok: true, json: async () => ({{ result: {{ ok: true }} }}) }};
}};
"#
    );
    let output = script(
        &dir,
        &resumed,
        format!(
            "{mock}{}",
            node_source_with_tools("return (await tools.history({})).ok;")
        ),
    );
    assert!(output.status.success());
    assert_eq!(output.stdout, b"true\n");
    assert!(!dir.join(&resumed).exists());
    assert!(dir.join(&abandoned).exists());

    let output = script(
        &dir,
        &abandoned,
        r#"
const fs = require('node:fs');
const { dirname, join } = require('node:path');
const dir = process.env.d;
const watcher = fs.watch(dirname(dir), done, { persistent: false });
const timeout = setTimeout(() => { watcher.close(); process.exitCode = 1; }, 8000);
function done() {
  if (fs.existsSync(join(dir, process.env.DYNA_BOXED_TOOLS_SOCKET))) return;
  clearTimeout(timeout);
  watcher.close();
}
done();
"#,
    );
    assert!(output.status.success());
    assert!(!dir.join(abandoned).exists());
    if let Ok(entries) = std::fs::read_dir(&dir) {
        assert_eq!(entries.count(), 0);
        let _ = std::fs::remove_dir(dir);
    }
}
