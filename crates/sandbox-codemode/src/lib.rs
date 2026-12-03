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

pub fn node_source(code: &str) -> String {
    format!("{CODEMODE_PRELUDE}{code}{CODEMODE_EPILOGUE}")
}
