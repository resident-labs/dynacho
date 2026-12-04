use super::mocked_script;

const LIST_MOCK: &str = r#"
const assert = require('node:assert/strict');
globalThis.fetch = async (_, { body }) => {
  const { method, params } = JSON.parse(body);
  assert.equal(method, 'tools/list');
  assert.deepEqual(params, {});
  return { ok: true, json: async () => ({ result: { tools: [{
    name: 'read_file', description: 'Read a workspace file',
    inputSchema: { type: 'object', properties: { path: { type: 'string' } }, required: ['path'] },
  }, {
    name: 'post', description: 'Send a message',
    inputSchema: { type: 'object', properties: { text: { type: 'string' } }, required: ['text'] },
  }] } }) };
};
"#;

#[test]
fn boxed_search_matches_names_and_descriptions_or_lists_scoped_tools() {
    let code = r#"
const assert = require('node:assert/strict');
const names = (results) => results.map(({ name }) => name);
assert.deepEqual(names(await tools.search('WORKSPACE')), ['read_file']);
assert.deepEqual(names(await tools.search({ query: 'POST' })), ['post']);
assert.deepEqual(names(await tools.search('')), ['read_file', 'post']);
assert.deepEqual(names(await tools.search({ query: '' })), ['read_file', 'post']);
assert.deepEqual(names(await tools.search()), ['read_file', 'post']);
assert.deepEqual(await tools.search({ query: 'code_exec' }), []);
return 'done';
"#;
    assert_eq!(mocked_script("search", LIST_MOCK, code), b"done\n");
}

#[test]
fn boxed_describe_example_prints_the_exact_tool_definition() {
    let expected = br#"{
  "name": "post",
  "description": "Send a message",
  "inputSchema": {
    "type": "object",
    "properties": {
      "text": {
        "type": "string"
      }
    },
    "required": [
      "text"
    ]
  }
}
"#;
    for code in [
        "return await tools.describe({ name: 'post' })",
        "return await tools.describe('post')",
    ] {
        assert_eq!(mocked_script("describe", LIST_MOCK, code), expected);
    }
}

#[test]
fn boxed_describe_rejects_names_not_in_the_scoped_list() {
    let code = r#"
const assert = require('node:assert/strict');
for (const name of ['POST', 'code_exec']) {
  assert.deepEqual(await tools.describe({ name }), {
    ok: false, code: 'tool_unavailable', summary: `Tool ${name} is not available in this session.`,
  });
}
return 'done';
"#;
    assert_eq!(mocked_script("unavailable", LIST_MOCK, code), b"done\n");
}

#[test]
fn boxed_discovery_preserves_bridge_errors_and_rejects_invalid_arguments() {
    let mock = r#"
globalThis.fetch = async () => ({ ok: true, json: async () => ({
  error: { message: 'Could not list tools', data: { code: 'storage_error' } },
}) });
"#;
    let code = r#"
const assert = require('node:assert/strict');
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
    assert_eq!(mocked_script("discovery-errors", mock, code), b"done\n");
}
