import assert from "node:assert/strict";
import test, { mock } from "node:test";

import {
  COPY_FEEDBACK_MS,
  SIGN_IN_PATH,
  checkedLabel,
  createDiagnosisModal,
  originHost,
  renderDiagnosisPanel,
} from "../src/connect_js/diagnosis_view.js";
import { DIAGNOSIS_STYLE_ID } from "../src/connect_js/diagnosis_view_style.js";
import { ConnectTransport } from "../src/connect_transport.js";
import { DIAGNOSES } from "./fixtures/connect_diagnoses.mjs";
import { FakeDocument } from "./fixtures/fake_dom.mjs";

/** @param {FakeDocument} doc */
function mount(doc) {
  const container = doc.createElement("div");
  doc.body.append(container);
  return container;
}

/** @param {any} container */
const texts = (container, name) => container.findAll(name).map((node) => node.textContent);

const flush = () => new Promise((resolve) => setImmediate(resolve));

test("header, headline and summary show the route, phase and plain-language status", () => {
  const doc = new FakeDocument();
  const container = mount(doc);
  renderDiagnosisPanel(container, DIAGNOSES["connected-tailscale"]);
  assert.equal(container.find("diag-route-label").textContent, "Tailscale HTTPS");
  assert.equal(container.find("diag-phase").className, "diag-phase is-connected");
  assert.equal(container.find("diag-phase-label").textContent, "Connected");
  assert.equal(container.find("diag-headline").textContent, "Connected via Tailscale HTTPS");
  assert.match(container.find("diag-summary").textContent, /directly over your tailnet/);
  const panel = container.find("diag-panel");
  assert.equal(panel.getAttribute("aria-labelledby"), container.find("diag-headline").id);
  assert.equal(container.find("diag-close").getAttribute("aria-label"), "Close");
});

test("relay routes draw four hops and mark the segment into each hop with its status", () => {
  const doc = new FakeDocument();
  const container = mount(doc);
  renderDiagnosisPanel(container, DIAGNOSES["failed-tunnel-down"]);
  const hops = container.findAll("diag-hop");
  assert.deepEqual(texts(container, "diag-hop-label"), ["This device", "Relay", "Tunnel", "hermeslab"]);
  assert.deepEqual(
    hops.map((hop) => hop.className),
    ["diag-hop is-ok", "diag-hop is-ok", "diag-hop is-failed", "diag-hop is-unknown"],
  );
  assert.deepEqual(
    hops.map((hop) => hop.dataset.link),
    ["ok", "failed", "unknown", undefined],
  );
  assert.deepEqual(texts(container, "diag-hop-status"), ["OK", "OK", "Down", "Not checked"]);
  assert.equal(hops[2].getAttribute("aria-label"), "Tunnel: Down. hermeslab's tunnel is not connected");
  assert.equal(container.find("diag-hops").dataset.count, "4");
});

test("direct routes draw two hops", () => {
  const doc = new FakeDocument();
  const container = mount(doc);
  renderDiagnosisPanel(container, DIAGNOSES["backoff-reconnecting"]);
  assert.deepEqual(texts(container, "diag-hop-label"), ["This device", "hermeslab"]);
  assert.deepEqual(texts(container, "diag-hop-status"), ["OK", "Degraded"]);
  assert.equal(container.find("diag-hops").dataset.count, "2");
});

test("routes list shows each route in order with its badge and origin host", () => {
  const doc = new FakeDocument();
  const container = mount(doc);
  renderDiagnosisPanel(container, DIAGNOSES["connected-relay"]);
  assert.deepEqual(texts(container, "diag-route-name"), ["Tailscale HTTPS", "Connect"]);
  assert.deepEqual(texts(container, "diag-route-origin"), [
    "hermeslab.tail9c3e.ts.net",
    "m-7qx2hermeslab.residentlabs.dev",
  ]);
  assert.deepEqual(texts(container, "diag-badge"), ["Silent", "Active"]);
  const rows = container.findAll("diag-route-row");
  assert.equal(rows[1].className, "diag-route-row is-active");
  assert.match(container.find("diag-route-detail").textContent, /No answer within 2.5 s/);

  renderDiagnosisPanel(container, DIAGNOSES["failed-tunnel-down"]);
  assert.deepEqual(texts(container, "diag-badge"), ["Cooling down", "Silent"]);

  const blocked = DIAGNOSES["connected-relay"].routes.map((route) => ({ ...route, status: route.active ? "blocked" : "ready" }));
  renderDiagnosisPanel(container, { ...DIAGNOSES["connected-relay"], routes: blocked });
  assert.deepEqual(texts(container, "diag-badge"), ["Ready", "Blocked"]);
  assert.equal(container.findAll("diag-route-row")[1].className, "diag-route-row is-active");
});

test("every route status has a label", () => {
  const doc = new FakeDocument();
  const container = mount(doc);
  const base = DIAGNOSES["connected-relay"];
  const statuses = ["ready", "silent", "cooldown", "blocked", "unusable"];
  const routes = statuses.map((status, i) => ({
    id: `r${i}`,
    label: `Route ${i}`,
    kind: "lan",
    origin: `http://192.168.1.${i + 10}:7430`,
    active: false,
    status,
  }));
  renderDiagnosisPanel(container, { ...base, routes });
  assert.deepEqual(texts(container, "diag-badge"), ["Ready", "Silent", "Cooling down", "Blocked", "Not usable"]);
  assert.equal(texts(container, "diag-route-origin")[0], "192.168.1.10:7430");
});

test("steps are numbered when present and hidden when empty", () => {
  const doc = new FakeDocument();
  const container = mount(doc);
  renderDiagnosisPanel(container, DIAGNOSES["failed-tunnel-down"]);
  assert.equal(container.find("diag-steps").hidden, false);
  assert.equal(container.findAll("diag-step").length, 3);
  assert.equal(container.find("diag-step").tagName, "LI");
  assert.equal(container.find("diag-steps-list").tagName, "OL");

  renderDiagnosisPanel(container, DIAGNOSES["connected-relay"]);
  assert.equal(container.find("diag-steps").hidden, true);
  assert.equal(container.findAll("diag-step").length, 0);
});

test("Try now calls onRetry, is primary when unhealthy and disabled while connecting", () => {
  const doc = new FakeDocument();
  const container = mount(doc);
  let retries = 0;
  const actions = { onRetry: () => (retries += 1) };
  renderDiagnosisPanel(container, DIAGNOSES["backoff-reconnecting"], actions);
  const retry = container.find("diag-retry");
  assert.ok(retry.classList.contains("diag-btn-primary"));
  retry.click();
  assert.equal(retries, 1);

  renderDiagnosisPanel(container, DIAGNOSES["connected-tailscale"], actions);
  assert.ok(retry.classList.contains("diag-btn-secondary"));
  assert.equal(container.find("diag-retry").textContent, "Try now");

  renderDiagnosisPanel(container, { ...DIAGNOSES["backoff-reconnecting"], phase: "connecting" }, actions);
  assert.equal(retry.disabled, true);
  assert.ok(retry.classList.contains("is-busy"));
  assert.equal(retry.find("diag-btn-label").textContent, "Connecting…");
  retry.click();
  assert.equal(retries, 1);
});

test("blocked diagnoses offer Sign in again and show a hop's own status label", () => {
  const doc = new FakeDocument();
  const container = mount(doc);
  renderDiagnosisPanel(container, DIAGNOSES["failed-tunnel-down"]);
  const signIn = container.find("diag-signin");
  assert.equal(signIn.hidden, true);

  renderDiagnosisPanel(container, {
    ...DIAGNOSES["failed-tunnel-down"],
    phase: "blocked",
    headline: "Machine identity mismatch",
    hops: [
      { id: "device", label: "This device", status: "ok", detail: "Online" },
      { id: "server", label: "Server", status: "failed", statusLabel: "Wrong key", detail: "Machine key mismatch" },
    ],
  });
  assert.equal(signIn.hidden, false);
  assert.equal(signIn.tagName, "A");
  assert.equal(signIn.getAttribute("href"), SIGN_IN_PATH);
  assert.equal(SIGN_IN_PATH, "/connect");
  assert.equal(signIn.textContent, "Sign in again");
  assert.ok(container.find("diag-retry").classList.contains("diag-btn-secondary"));
  assert.deepEqual(texts(container, "diag-hop-status"), ["OK", "Wrong key"]);
  assert.equal(container.findAll("diag-hop")[1].getAttribute("aria-label"), "Server: Wrong key. Machine key mismatch");
});

test("re-rendering updates content in place and keeps the same buttons", () => {
  const doc = new FakeDocument();
  const container = mount(doc);
  renderDiagnosisPanel(container, DIAGNOSES["connected-tailscale"]);
  const retry = container.find("diag-retry");
  const close = container.find("diag-close");
  renderDiagnosisPanel(container, DIAGNOSES["failed-tunnel-down"]);
  assert.equal(container.find("diag-retry"), retry);
  assert.equal(container.find("diag-close"), close);
  assert.equal(container.findAll("diag-panel").length, 1);
  assert.equal(container.find("diag-headline").textContent, "Cannot reach hermeslab through Connect");
  assert.equal(container.find("diag-phase-label").textContent, "Offline");
});

test("Copy diagnostics passes copyText to onCopy and shows Copied, then resets", async () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const doc = new FakeDocument();
    const container = mount(doc);
    /** @type {string[]} */
    const copied = [];
    renderDiagnosisPanel(container, DIAGNOSES["failed-tunnel-down"], { onCopy: (text) => void copied.push(text) });
    const copy = container.find("diag-copy");
    copy.click();
    await flush();
    assert.deepEqual(copied, [DIAGNOSES["failed-tunnel-down"].copyText]);
    assert.equal(copy.dataset.state, "copied");
    assert.equal(copy.find("diag-btn-label").textContent, "Copied");
    mock.timers.tick(COPY_FEEDBACK_MS);
    assert.equal(copy.dataset.state, "idle");
    assert.equal(copy.find("diag-btn-label").textContent, "Copy diagnostics");
  } finally {
    mock.timers.reset();
  }
});

test("Copy diagnostics reports a failed copy", async () => {
  const doc = new FakeDocument();
  const container = mount(doc);
  renderDiagnosisPanel(container, DIAGNOSES["connected-relay"], { onCopy: () => Promise.reject(new Error("denied")) });
  const copy = container.find("diag-copy");
  copy.click();
  await flush();
  assert.equal(copy.dataset.state, "failed");
  assert.equal(copy.find("diag-btn-label").textContent, "Couldn't copy");
});

test("Copy diagnostics falls back to the clipboard API, then to execCommand", async () => {
  /** @type {string[]} */
  const written = [];
  const doc = new FakeDocument({ clipboard: { writeText: async (text) => void written.push(text) } });
  const container = mount(doc);
  renderDiagnosisPanel(container, DIAGNOSES["connected-relay"]);
  container.find("diag-copy").click();
  await flush();
  assert.deepEqual(written, [DIAGNOSES["connected-relay"].copyText]);

  const plain = new FakeDocument();
  const other = mount(plain);
  renderDiagnosisPanel(other, DIAGNOSES["connected-relay"]);
  other.find("diag-copy").click();
  await flush();
  assert.deepEqual(plain.execCommands, ["copy"]);
  assert.equal(other.find("diag-copy").dataset.state, "copied");
  assert.equal(plain.body.find("diag-copy-buffer"), null);
});

test("untrusted strings render as text, never as markup", () => {
  const doc = new FakeDocument();
  const container = mount(doc);
  const evil = "<img src=x onerror=alert(1)>";
  renderDiagnosisPanel(container, {
    ...DIAGNOSES["failed-tunnel-down"],
    headline: evil,
    summary: evil,
    routeLabel: evil,
    steps: [evil],
    hops: [{ id: "device", label: evil, status: "failed", detail: evil }],
    routes: [{ id: "x", label: evil, kind: "public", origin: evil, active: false, status: "blocked", detail: evil }],
  });
  assert.equal(container.find("diag-headline").textContent, evil);
  assert.equal(container.find("diag-route-origin").textContent, evil);
  assert.equal(
    container.descendants().filter((node) => node.tagName === "IMG").length,
    0,
  );
});

test("styles are injected once per document", () => {
  const doc = new FakeDocument();
  renderDiagnosisPanel(mount(doc), DIAGNOSES["connected-relay"]);
  renderDiagnosisPanel(mount(doc), DIAGNOSES["connected-tailscale"]);
  const styles = doc.head.children.filter((node) => node.id === DIAGNOSIS_STYLE_ID);
  assert.equal(styles.length, 1);
  assert.match(styles[0].textContent, /--nacho-panel/);
  assert.match(styles[0].textContent, /prefers-color-scheme: light/);
});

test("modal opens a dialog, follows diagnosis updates and closes on Escape", () => {
  const doc = new FakeDocument();
  const opener = doc.createElement("button");
  doc.body.append(opener);
  opener.focus();
  /** @type {((d: any) => void) | null} */
  let listener = null;
  let unsubscribed = 0;
  let closed = 0;
  const modal = createDiagnosisModal({
    documentImpl: /** @type {any} */ (doc),
    getDiagnosis: () => DIAGNOSES["backoff-reconnecting"],
    onDiagnosis: (cb) => {
      listener = cb;
      return () => (unsubscribed += 1);
    },
    onClose: () => (closed += 1),
  });
  modal.open();
  modal.open();
  assert.equal(modal.isOpen(), true);
  assert.equal(doc.body.findAll("diag-layer").length, 1);
  const dialog = doc.body.find("diag-sheet");
  assert.equal(dialog.getAttribute("role"), "dialog");
  assert.equal(dialog.getAttribute("aria-modal"), "true");
  assert.equal(doc.activeElement, doc.body.find("diag-close"));
  assert.equal(doc.body.find("diag-headline").textContent, "Reconnecting…");

  listener?.(DIAGNOSES["connected-tailscale"]);
  assert.equal(doc.body.find("diag-headline").textContent, "Connected via Tailscale HTTPS");

  const event = doc.key("Escape");
  assert.equal(event.defaultPrevented, true);
  assert.equal(modal.isOpen(), false);
  assert.equal(doc.body.find("diag-layer"), null);
  assert.equal(unsubscribed, 1);
  assert.equal(closed, 1);
  assert.equal(doc.activeElement, opener);
  assert.equal(doc.listeners.get("keydown")?.length, 0);
});

test("modal closes from the close button and the backdrop, and calls onRetry", () => {
  const doc = new FakeDocument();
  let closed = 0;
  let retries = 0;
  const modal = createDiagnosisModal({
    documentImpl: /** @type {any} */ (doc),
    getDiagnosis: () => DIAGNOSES["failed-tunnel-down"],
    onRetry: () => (retries += 1),
    onClose: () => (closed += 1),
  });
  modal.open();
  doc.body.find("diag-retry").click();
  assert.equal(retries, 1);
  assert.equal(modal.isOpen(), true);
  doc.body.find("diag-close").click();
  assert.equal(modal.isOpen(), false);
  modal.open();
  doc.body.find("diag-backdrop").click();
  assert.equal(modal.isOpen(), false);
  modal.close();
  assert.equal(closed, 2);
});

test("originHost and checkedLabel", () => {
  assert.equal(originHost("https://hermeslab.tail9c3e.ts.net/"), "hermeslab.tail9c3e.ts.net");
  assert.equal(originHost("http://192.168.1.40:7430"), "192.168.1.40:7430");
  assert.equal(originHost("not a url"), "not a url");
  assert.match(checkedLabel(Date.UTC(2026, 11, 1, 9, 41)), /^Checked \S/);
});

/**
 * @param {FakeDocument} doc
 * @param {string[]} redirects
 */
function transportFor(doc, redirects) {
  const memory = new Map();
  const storage = {
    getItem: (/** @type {string} */ key) => memory.get(key) ?? null,
    setItem: (/** @type {string} */ key, /** @type {string} */ value) => void memory.set(key, value),
    removeItem: (/** @type {string} */ key) => void memory.delete(key),
  };
  return new ConnectTransport({
    location: {
      origin: "https://m-7qx2hermeslab.residentlabs.dev",
      pathname: "/rooms/dyna",
      search: "",
      href: "https://m-7qx2hermeslab.residentlabs.dev/rooms/dyna",
      replace: (url) => void redirects.push(url),
    },
    storage,
    routeStorage: storage,
    documentImpl: /** @type {any} */ (doc),
  });
}

test("ConnectTransport renders the diagnosis panel for a blocked auth view instead of redirecting", () => {
  const doc = new FakeDocument();
  /** @type {string[]} */
  const redirects = [];
  const transport = transportFor(doc, redirects);
  const container = mount(doc);
  transport.renderAuthView(/** @type {any} */ (container), "blocked");
  assert.equal(container.find("diag-headline").textContent, transport.getDiagnosis().headline);
  assert.equal(container.find("diag-retry").disabled, transport.getDiagnosis().phase === "connecting");
  let retries = 0;
  transport.retryNow = () => void (retries += 1);
  transport.getDiagnosis = () => DIAGNOSES["failed-tunnel-down"];
  transport.renderAuthView(/** @type {any} */ (container), "blocked");
  transport.renderAuthView(/** @type {any} */ (container), "blocked");
  assert.deepEqual(redirects, []);
  assert.equal(container.findAll("diag-panel").length, 1);
  assert.equal(container.find("diag-headline").textContent, "Cannot reach hermeslab through Connect");
  assert.equal(container.find("diag-close").hidden, true);
  container.find("diag-retry").click();
  assert.equal(retries, 1);

  const other = mount(doc);
  transport.renderAuthView(/** @type {any} */ (other), "unauthenticated");
  assert.deepEqual(redirects, ["/connect?return=%2Frooms%2Fdyna"]);
  assert.equal(other.find("diag-panel"), null);
});

test("ConnectTransport.openDiagnosis opens one modal fed by the supervisor's diagnosis", () => {
  const doc = new FakeDocument();
  const transport = transportFor(doc, []);
  let retries = 0;
  transport.retryNow = () => void (retries += 1);
  transport.getDiagnosis = () => DIAGNOSES["backoff-reconnecting"];
  transport.openDiagnosis();
  transport.openDiagnosis();
  assert.equal(doc.body.findAll("diag-layer").length, 1);
  assert.equal(doc.body.find("diag-headline").textContent, "Reconnecting…");
  assert.equal(doc.body.find("diag-close").hidden, false);
  doc.body.find("diag-retry").click();
  assert.equal(retries, 1);
  doc.key("Escape");
  assert.equal(doc.body.find("diag-layer"), null);
  transport.openDiagnosis();
  assert.equal(doc.body.findAll("diag-layer").length, 1);
});
