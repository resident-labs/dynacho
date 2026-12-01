// The relay's pages: one static HTML shell per path, one script and one
// style sheet. The script reads the URL and calls the JSON API. Nothing
// here takes HTML from the server: every value goes in through
// textContent.

const titles: Record<string, string> = {
  "/": "Resident Labs Connect",
  "/signin": "Sign in · Resident Labs Connect",
  "/enroll": "Join · Resident Labs Connect",
  "/recover": "Recover · Resident Labs Connect",
  "/link": "Link a machine · Resident Labs Connect",
  "/open": "Open a machine · Resident Labs Connect",
};

export function page(path: string): string {
  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="dark light">
<title>${titles[path] ?? titles["/"]}</title>
<link rel="stylesheet" href="/app.css">
<script type="module" src="/app.js"></script>
</head>
<body>
<header><span class="logo">◆</span> Resident Labs <b>Connect</b></header>
<main id="app" data-page="${path}"><p class="muted">Loading…</p></main>
</body>
</html>`;
}

export const style = `
:root { --bg:#0f1115; --card:#181b22; --line:#2a2f3a; --text:#e8eaf0; --muted:#9aa3b5; --accent:#7aa2ff; --accent-fg:#0f1115; --bad:#ff7a7a; --ok:#7adf9a; }
@media (prefers-color-scheme: light) { :root { --bg:#f6f7f9; --card:#fff; --line:#dde1e8; --text:#161a22; --muted:#5b6475; --accent:#2f5fe0; --accent-fg:#fff; --bad:#c62828; --ok:#1e7d3c; } }
* { box-sizing: border-box; }
body { margin:0; background:var(--bg); color:var(--text); font:15px/1.5 system-ui, -apple-system, Segoe UI, sans-serif; }
header { padding:14px 20px; border-bottom:1px solid var(--line); font-size:16px; }
header .logo { color:var(--accent); }
main { max-width:760px; margin:0 auto; padding:20px; }
h1 { font-size:22px; margin:8px 0 16px; }
h2 { font-size:16px; margin:0 0 10px; }
a { color:var(--accent); }
a:hover { text-decoration:underline; }
section { background:var(--card); border:1px solid var(--line); border-radius:12px; padding:16px; margin:0 0 16px; }
.row { display:flex; gap:10px; align-items:center; justify-content:space-between; padding:10px 0; border-top:1px solid var(--line); flex-wrap:wrap; }
.row:first-of-type { border-top:0; }
.row > div:first-child { flex:1 1 240px; min-width:0; }
.row > button, .row > .actions { flex-shrink:0; }
.muted { color:var(--muted); }
.small { font-size:13px; }
.mono { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; overflow-wrap:anywhere; }
.big { font-size:24px; letter-spacing:2px; }
button, .btn { font:inherit; display:inline-flex; align-items:center; justify-content:center; gap:6px; border-radius:8px; border:1px solid var(--line); background:transparent; color:var(--text); padding:8px 14px; cursor:pointer; text-decoration:none; line-height:1.3; transition:border-color .15s, background-color .15s, opacity .15s; }
button:hover:not(:disabled), .btn:hover { border-color:var(--muted); text-decoration:none; }
button:focus-visible, .btn:focus-visible, input:focus-visible, select:focus-visible { outline:2px solid var(--accent); outline-offset:2px; }
button.primary, .btn.primary { background:var(--accent); border-color:var(--accent); color:var(--accent-fg); }
button.primary:hover:not(:disabled), .btn.primary:hover { opacity:.9; border-color:var(--accent); }
button.accent, .btn.accent { border-color:var(--accent); color:var(--accent); }
button.accent:hover:not(:disabled), .btn.accent:hover { background:color-mix(in srgb, var(--accent) 12%, transparent); border-color:var(--accent); }
button.danger, .btn.danger { color:var(--bad); }
button.danger:hover:not(:disabled), .btn.danger:hover { border-color:var(--bad); }
button[aria-expanded="true"] { border-color:var(--muted); background:var(--bg); }
button:disabled { opacity:.5; cursor:default; }
input, select { font:inherit; padding:8px 10px; border-radius:8px; border:1px solid var(--line); background:var(--bg); color:var(--text); max-width:100%; }
.error { color:var(--bad); margin:10px 0 0; }
.ok { color:var(--ok); }
.codes { display:grid; grid-template-columns:repeat(2, 1fr); gap:6px; }
.actions { display:flex; gap:8px; flex-wrap:wrap; margin-top:12px; align-items:center; }
.actions .error { flex-basis:100%; margin:4px 0 0; }
.pill { display:inline-block; font-size:12px; border:1px solid var(--line); border-radius:99px; padding:1px 8px; color:var(--muted); vertical-align:middle; }
.pill.ok { border-color:var(--ok); color:var(--ok); }
.recovery-note { margin:0; padding-top:10px; border-top:1px solid var(--line); }
.totp-section { margin:16px 0; padding:16px 0; border-top:1px solid var(--line); border-bottom:1px solid var(--line); }
.totp-form { display:flex; flex-direction:column; gap:12px; margin-top:12px; max-width:340px; }
.totp-form .actions { margin-top:4px; }
.field { display:flex; flex-direction:column; gap:4px; font-size:14px; }
.field input { width:100%; }
.code-input { letter-spacing:2px; font-variant-numeric:tabular-nums; max-width:180px; }
.totp-setup { display:flex; gap:20px; align-items:flex-start; margin:16px 0; flex-wrap:wrap; }
.qr-frame { background:#fff; padding:12px; border-radius:10px; border:1px solid var(--line); display:inline-block; line-height:0; flex-shrink:0; }
.qr { display:block; width:192px; height:192px; max-width:100%; }
.totp-setup-side { flex:1 1 220px; min-width:0; display:flex; flex-direction:column; gap:12px; }
.totp-setup-side p { margin:0 0 6px; }
.totp-setup-side .actions { margin-top:0; }
.secret-key { display:block; background:var(--bg); border:1px solid var(--line); border-radius:8px; padding:10px 12px; font-size:14px; letter-spacing:1px; line-height:1.6; overflow-wrap:anywhere; user-select:all; }
.totp-confirm { margin-top:16px; padding-top:16px; border-top:1px solid var(--line); display:flex; flex-direction:column; gap:10px; }
.totp-confirm .actions { margin-top:4px; }
@media (max-width: 520px) {
  main { padding:16px; }
  .totp-setup { flex-direction:column-reverse; align-items:stretch; }
  .qr-frame { align-self:center; }
  .totp-setup-side .actions { flex-direction:column; align-items:stretch; }
  .totp-setup-side .actions > * { width:100%; min-height:44px; }
  .totp-form { max-width:none; }
  .code-input { max-width:none; }
}
`;

export { default as script } from "../browser/app.js";
