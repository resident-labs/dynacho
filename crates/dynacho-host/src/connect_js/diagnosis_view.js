/**
 * @typedef {import("./diagnosis.js").Diagnosis} Diagnosis
 * @typedef {import("./diagnosis.js").DiagnosisHop} DiagnosisHop
 * @typedef {import("./diagnosis.js").DiagnosisRouteEntry} DiagnosisRoute
 * @typedef {import("./diagnosis.js").HopStatus} HopStatus
 * @typedef {import("./diagnosis.js").RouteHealthStatus} RouteState
 * @typedef {import("./diagnosis.js").ConnectionPhase} DiagnosisPhase
 *
 * @typedef {{
 *   onRetry?: () => void,
 *   onClose?: () => void,
 *   onCopy?: (text: string) => Promise<void> | void,
 * }} DiagnosisActions
 *
 * @typedef {{
 *   getDiagnosis: () => Diagnosis,
 *   onDiagnosis?: (listener: (diagnosis: Diagnosis) => void) => (() => void) | void,
 *   onRetry?: () => void,
 *   onClose?: () => void,
 *   onCopy?: (text: string) => Promise<void> | void,
 *   documentImpl?: Document,
 * }} DiagnosisModalOptions
 *
 * @typedef {{
 *   open: () => void,
 *   close: () => void,
 *   isOpen: () => boolean,
 * }} DiagnosisModal
 *
 * @typedef {{
 *   root: HTMLElement,
 *   routeIcon: HTMLElement,
 *   routeLabel: HTMLElement,
 *   phase: HTMLElement,
 *   phaseLabel: HTMLElement,
 *   close: HTMLButtonElement,
 *   headline: HTMLElement,
 *   summary: HTMLElement,
 *   hops: HTMLElement,
 *   routesList: HTMLElement,
 *   checked: HTMLElement,
 *   steps: HTMLElement,
 *   stepsList: HTMLElement,
 *   copy: HTMLButtonElement,
 *   copyIcon: HTMLElement,
 *   copyLabel: HTMLElement,
 *   retry: HTMLButtonElement,
 *   retryIcon: HTMLElement,
 *   retryLabel: HTMLElement,
 *   signIn: HTMLAnchorElement,
 *   actions: DiagnosisActions,
 *   diagnosis: Diagnosis | null,
 *   copyTimer: ReturnType<typeof setTimeout> | null,
 * }} PanelRefs
 */

import { ensureDiagnosisStyles } from "./diagnosis_view_style.js";

export const COPY_FEEDBACK_MS = 1600;
export const SIGN_IN_PATH = "/connect";

const SVG_NS = "http://www.w3.org/2000/svg";

/** @type {Record<string, string>} */
const ICONS = {
  laptop:
    "path|d=M18 5a2 2 0 0 1 2 2v8.526a2 2 0 0 0 .212.897l1.068 2.127a1 1 0 0 1-.9 1.45H3.62a1 1 0 0 1-.9-1.45l1.068-2.127A2 2 0 0 0 4 15.526V7a2 2 0 0 1 2-2z;path|d=M20.054 15.987H3.946",
  cloud: "path|d=M17.5 19H9a7 7 0 1 1 6.71-9h1.79a4.5 4.5 0 1 1 0 9Z",
  route: "circle|cx=6|cy=19|r=3;path|d=M9 19h8.5a3.5 3.5 0 0 0 0-7h-11a3.5 3.5 0 0 1 0-7H15;circle|cx=18|cy=5|r=3",
  server:
    "rect|width=20|height=8|x=2|y=2|rx=2|ry=2;rect|width=20|height=8|x=2|y=14|rx=2|ry=2;line|x1=6|x2=6.01|y1=6|y2=6;line|x1=6|x2=6.01|y1=18|y2=18",
  wifi: "path|d=M12 20h.01;path|d=M2 8.82a15 15 0 0 1 20 0;path|d=M5 12.859a10 10 0 0 1 14 0;path|d=M8.5 16.429a5 5 0 0 1 7 0",
  network:
    "rect|x=16|y=16|width=6|height=6|rx=1;rect|x=2|y=16|width=6|height=6|rx=1;rect|x=9|y=2|width=6|height=6|rx=1;path|d=M5 16v-3a1 1 0 0 1 1-1h12a1 1 0 0 1 1 1v3;path|d=M12 12V8",
  shield:
    "path|d=M20 13c0 5-3.5 7.5-7.66 8.95a1 1 0 0 1-.67-.01C7.5 20.5 4 18 4 13V6a1 1 0 0 1 1-1c2 0 4.5-1.2 6.24-2.72a1.17 1.17 0 0 1 1.52 0C14.51 3.81 17 5 19 5a1 1 0 0 1 1 1z",
  globe: "circle|cx=12|cy=12|r=10;path|d=M12 2a14.5 14.5 0 0 0 0 20 14.5 14.5 0 0 0 0-20;path|d=M2 12h20",
  check: "path|d=M20 6 9 17l-5-5",
  login: "path|d=m10 17 5-5-5-5;path|d=M15 12H3;path|d=M15 3h4a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2h-4",
  bang: "path|d=M12 7v6;path|d=M12 17h.01",
  x: "path|d=M18 6 6 18;path|d=m6 6 12 12",
  dash: "path|d=M6 12h12",
  copy: "rect|width=14|height=14|x=8|y=8|rx=2|ry=2;path|d=M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2",
  refresh:
    "path|d=M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8;path|d=M21 3v5h-5;path|d=M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16;path|d=M8 16H3v5",
};

/** @type {Record<string, string>} */
const KIND_ICON = {
  loopback: "laptop",
  lan: "wifi",
  tailnet: "network",
  vpn: "shield",
  public: "globe",
  relay: "cloud",
};

/** @type {Record<DiagnosisHop["id"], string>} */
const HOP_ICON = { device: "laptop", relay: "cloud", tunnel: "route", server: "server" };

/** @type {Record<HopStatus, { glyph: string, label: string }>} */
const HOP_STATUS = {
  ok: { glyph: "check", label: "OK" },
  degraded: { glyph: "bang", label: "Degraded" },
  failed: { glyph: "x", label: "Down" },
  unknown: { glyph: "dash", label: "Not checked" },
};

/** @type {Record<DiagnosisPhase, string>} */
const PHASE_LABEL = {
  connecting: "Connecting",
  connected: "Connected",
  backoff: "Reconnecting",
  offline: "Offline",
  blocked: "Blocked",
};

/** @type {Record<RouteState, string>} */
const ROUTE_STATUS_LABEL = {
  active: "Active",
  ready: "Ready",
  silent: "Silent",
  cooldown: "Cooling down",
  blocked: "Blocked",
  unusable: "Not usable",
};

/** @type {WeakMap<Element, PanelRefs>} */
const panels = new WeakMap();

let nextHeadlineId = 0;

/**
 * @param {Document} doc
 * @param {string} tag
 * @param {string} [className]
 * @param {string} [text]
 * @returns {HTMLElement}
 */
function el(doc, tag, className, text) {
  const node = doc.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

/**
 * @param {Document} doc
 * @param {string} name
 * @param {number} size
 * @returns {HTMLElement}
 */
function icon(doc, name, size) {
  const svg = /** @type {SVGSVGElement} */ (doc.createElementNS(SVG_NS, "svg"));
  for (const [attr, value] of [
    ["width", String(size)],
    ["height", String(size)],
    ["viewBox", "0 0 24 24"],
    ["fill", "none"],
    ["stroke", "currentColor"],
    ["stroke-width", "2"],
    ["stroke-linecap", "round"],
    ["stroke-linejoin", "round"],
    ["aria-hidden", "true"],
    ["focusable", "false"],
  ]) {
    svg.setAttribute(attr, value);
  }
  for (const part of ICONS[name].split(";")) {
    const [tag, ...attrs] = part.split("|");
    const shape = doc.createElementNS(SVG_NS, tag);
    for (const pair of attrs) {
      const at = pair.indexOf("=");
      shape.setAttribute(pair.slice(0, at), pair.slice(at + 1));
    }
    svg.append(shape);
  }
  const wrap = el(doc, "span", "diag-icon");
  wrap.append(svg);
  return wrap;
}

/**
 * @param {HTMLElement} slot
 * @param {string} name
 * @param {number} size
 */
function setIcon(slot, name, size) {
  if (slot.dataset.icon === name) return;
  slot.dataset.icon = name;
  slot.replaceChildren(icon(slot.ownerDocument, name, size));
}

/**
 * @param {Document} doc
 * @param {string} className
 * @param {string} label
 * @param {string} iconName
 * @returns {{ button: HTMLButtonElement, iconSlot: HTMLElement, label: HTMLElement }}
 */
function button(doc, className, label, iconName) {
  const node = /** @type {HTMLButtonElement} */ (el(doc, "button", `diag-btn ${className}`));
  node.type = "button";
  const iconSlot = el(doc, "span", "diag-btn-glyph");
  setIcon(iconSlot, iconName, 15);
  const text = el(doc, "span", "diag-btn-label", label);
  node.append(iconSlot, text);
  return { button: node, iconSlot, label: text };
}

/**
 * @param {string} origin
 * @returns {string}
 */
export function originHost(origin) {
  return URL.canParse(origin) ? new URL(origin).host : origin;
}

/**
 * @param {number} updatedAt
 * @returns {string}
 */
export function checkedLabel(updatedAt) {
  const time = new Date(updatedAt).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  return `Checked ${time}`;
}

/**
 * @param {Document} doc
 * @param {PanelRefs} refs
 * @returns {HTMLElement}
 */
function buildHeader(doc, refs) {
  const head = el(doc, "header", "diag-head");
  const route = el(doc, "span", "diag-route");
  route.append(refs.routeIcon, refs.routeLabel);
  refs.phase.append(el(doc, "span", "diag-phase-dot"), refs.phaseLabel);
  refs.close.type = "button";
  refs.close.setAttribute("aria-label", "Close");
  refs.close.append(icon(doc, "x", 16));
  refs.close.addEventListener("click", () => refs.actions.onClose?.());
  head.append(route, refs.phase, el(doc, "span", "diag-head-gap"), refs.close);
  return head;
}

/**
 * @param {Document} doc
 * @param {string} title
 * @param {HTMLElement} content
 * @param {HTMLElement} [aside]
 * @returns {HTMLElement}
 */
function section(doc, title, content, aside) {
  const wrap = el(doc, "section", "diag-section");
  const heading = el(doc, "div", "diag-section-head");
  heading.append(el(doc, "h3", "diag-section-title", title));
  if (aside) heading.append(aside);
  wrap.append(heading, content);
  return wrap;
}

/**
 * @param {Document} doc
 * @param {PanelRefs} refs
 * @returns {HTMLElement}
 */
function buildBody(doc, refs) {
  const body = el(doc, "div", "diag-body");
  const intro = el(doc, "div", "diag-intro");
  intro.append(refs.headline, refs.summary);
  const path = el(doc, "div", "diag-path");
  path.append(refs.hops);
  refs.steps.append(el(doc, "h3", "diag-section-title", "What to try"), refs.stepsList);
  body.append(
    intro,
    section(doc, "Connection path", path),
    section(doc, "Routes", refs.routesList, refs.checked),
    refs.steps,
  );
  return body;
}

/**
 * @param {Document} doc
 * @param {PanelRefs} refs
 * @returns {HTMLElement}
 */
function buildFooter(doc, refs) {
  const foot = el(doc, "footer", "diag-foot");
  refs.copyLabel.setAttribute("aria-live", "polite");
  refs.copy.addEventListener("click", () => copyDiagnostics(refs));
  refs.retry.addEventListener("click", () => refs.actions.onRetry?.());
  foot.append(refs.copy, refs.retry, refs.signIn);
  return foot;
}

/**
 * @param {Document} doc
 * @returns {PanelRefs}
 */
function buildPanel(doc) {
  const copy = button(doc, "diag-btn-secondary diag-copy", "Copy diagnostics", "copy");
  const retry = button(doc, "diag-btn-primary diag-retry", "Try now", "refresh");
  const signIn = /** @type {HTMLAnchorElement} */ (el(doc, "a", "diag-btn diag-btn-primary diag-signin"));
  signIn.setAttribute("href", SIGN_IN_PATH);
  const signInGlyph = el(doc, "span", "diag-btn-glyph");
  setIcon(signInGlyph, "login", 15);
  signIn.append(signInGlyph, el(doc, "span", "diag-btn-label", "Sign in again"));
  const headline = el(doc, "h2", "diag-headline");
  nextHeadlineId += 1;
  headline.id = `diag-headline-${nextHeadlineId}`;
  /** @type {PanelRefs} */
  const refs = {
    root: el(doc, "section", "diag-panel"),
    routeIcon: el(doc, "span", "diag-route-glyph"),
    routeLabel: el(doc, "span", "diag-route-label"),
    phase: el(doc, "span", "diag-phase"),
    phaseLabel: el(doc, "span", "diag-phase-label"),
    close: /** @type {HTMLButtonElement} */ (el(doc, "button", "diag-close")),
    headline,
    summary: el(doc, "p", "diag-summary"),
    hops: el(doc, "ol", "diag-hops"),
    routesList: el(doc, "ul", "diag-routes"),
    checked: el(doc, "span", "diag-checked"),
    steps: el(doc, "section", "diag-section diag-steps"),
    stepsList: el(doc, "ol", "diag-steps-list"),
    copy: copy.button,
    copyIcon: copy.iconSlot,
    copyLabel: copy.label,
    retry: retry.button,
    retryIcon: retry.iconSlot,
    retryLabel: retry.label,
    signIn,
    actions: {},
    diagnosis: null,
    copyTimer: null,
  };
  refs.root.setAttribute("aria-labelledby", headline.id);
  refs.root.append(buildHeader(doc, refs), buildBody(doc, refs), buildFooter(doc, refs));
  return refs;
}

/**
 * @param {Document} doc
 * @param {DiagnosisHop} hop
 * @param {DiagnosisHop | undefined} next
 * @returns {HTMLElement}
 */
function hopItem(doc, hop, next) {
  const status = HOP_STATUS[hop.status];
  const statusLabel = hop.statusLabel ?? status.label;
  const item = el(doc, "li", `diag-hop is-${hop.status}`);
  if (next) item.dataset.link = next.status;
  const node = el(doc, "span", "diag-node");
  const badge = el(doc, "span", "diag-node-badge");
  badge.append(icon(doc, status.glyph, 10));
  node.append(icon(doc, HOP_ICON[hop.id], 18), badge);
  const text = el(doc, "span", "diag-hop-text");
  text.append(el(doc, "span", "diag-hop-label", hop.label), el(doc, "span", "diag-hop-status", statusLabel));
  if (hop.detail) text.append(el(doc, "span", "diag-hop-detail", hop.detail));
  item.setAttribute("aria-label", `${hop.label}: ${statusLabel}${hop.detail ? `. ${hop.detail}` : ""}`);
  item.append(node, text);
  return item;
}

/**
 * @param {Document} doc
 * @param {DiagnosisRoute} route
 * @returns {HTMLElement}
 */
function routeItem(doc, route) {
  const item = el(doc, "li", route.active ? "diag-route-row is-active" : "diag-route-row");
  const text = el(doc, "span", "diag-route-text");
  const origin = el(doc, "span", "diag-route-origin", originHost(route.origin));
  origin.title = route.origin;
  text.append(el(doc, "span", "diag-route-name", route.label), origin);
  if (route.detail) text.append(el(doc, "span", "diag-route-detail", route.detail));
  const state = route.active && route.status === "ready" ? "active" : route.status;
  item.append(
    icon(doc, KIND_ICON[route.kind] ?? "globe", 16),
    text,
    el(doc, "span", `diag-badge is-${state}`, ROUTE_STATUS_LABEL[state]),
  );
  return item;
}

/**
 * @param {Document} doc
 * @param {PanelRefs} refs
 * @param {Diagnosis} diagnosis
 */
function updatePanel(doc, refs, diagnosis) {
  refs.root.dataset.phase = diagnosis.phase;
  setIcon(refs.routeIcon, KIND_ICON[diagnosis.routeKind] ?? "globe", 14);
  refs.routeLabel.textContent = diagnosis.routeLabel;
  refs.phase.className = `diag-phase is-${diagnosis.phase}`;
  refs.phaseLabel.textContent = PHASE_LABEL[diagnosis.phase];
  refs.headline.textContent = diagnosis.headline;
  refs.summary.textContent = diagnosis.summary;
  refs.summary.hidden = diagnosis.summary === "";
  refs.hops.dataset.count = String(diagnosis.hops.length);
  refs.hops.replaceChildren(...diagnosis.hops.map((hop, i) => hopItem(doc, hop, diagnosis.hops[i + 1])));
  refs.routesList.replaceChildren(...diagnosis.routes.map((route) => routeItem(doc, route)));
  refs.checked.textContent = checkedLabel(diagnosis.updatedAt);
  refs.steps.hidden = diagnosis.steps.length === 0;
  refs.stepsList.replaceChildren(...diagnosis.steps.map((step) => el(doc, "li", "diag-step", step)));
  const connecting = diagnosis.phase === "connecting";
  const blocked = diagnosis.phase === "blocked";
  const quiet = diagnosis.phase === "connected" || blocked;
  refs.signIn.hidden = !blocked;
  refs.retry.disabled = connecting;
  refs.retry.className = `diag-btn diag-retry ${quiet ? "diag-btn-secondary" : "diag-btn-primary"}`;
  refs.retry.classList.toggle("is-busy", connecting);
  refs.retryLabel.textContent = connecting ? "Connecting…" : "Try now";
}

/**
 * @param {PanelRefs} refs
 * @param {"idle" | "copied" | "failed"} state
 */
function showCopyState(refs, state) {
  if (refs.copyTimer !== null) clearTimeout(refs.copyTimer);
  refs.copyTimer = null;
  refs.copy.dataset.state = state;
  setIcon(refs.copyIcon, state === "copied" ? "check" : state === "failed" ? "x" : "copy", 15);
  refs.copyLabel.textContent =
    state === "copied" ? "Copied" : state === "failed" ? "Couldn't copy" : "Copy diagnostics";
  if (state === "idle") return;
  refs.copyTimer = setTimeout(() => showCopyState(refs, "idle"), COPY_FEEDBACK_MS);
}

/**
 * @param {Document} doc
 * @param {string} text
 * @returns {Promise<void>}
 */
function writeClipboard(doc, text) {
  const clipboard = doc.defaultView?.navigator.clipboard;
  if (clipboard) return clipboard.writeText(text);
  const area = /** @type {HTMLTextAreaElement} */ (el(doc, "textarea", "diag-copy-buffer"));
  area.value = text;
  area.setAttribute("readonly", "");
  doc.body.append(area);
  area.select();
  const copied = doc.execCommand("copy");
  area.remove();
  return copied ? Promise.resolve() : Promise.reject(new Error("copy refused"));
}

/** @param {PanelRefs} refs */
function copyDiagnostics(refs) {
  const diagnosis = refs.diagnosis;
  if (!diagnosis) return;
  const doc = refs.root.ownerDocument;
  const write = refs.actions.onCopy ?? ((/** @type {string} */ text) => writeClipboard(doc, text));
  Promise.resolve(diagnosis.copyText)
    .then(write)
    .then(
      () => showCopyState(refs, "copied"),
      () => showCopyState(refs, "failed"),
    );
}

/**
 * @param {HTMLElement} container
 * @param {Diagnosis} diagnosis
 * @param {DiagnosisActions} [actions]
 * @returns {HTMLElement}
 */
export function renderDiagnosisPanel(container, diagnosis, actions = {}) {
  const doc = container.ownerDocument;
  ensureDiagnosisStyles(doc);
  let refs = panels.get(container);
  if (!refs) {
    refs = buildPanel(doc);
    panels.set(container, refs);
    container.replaceChildren(refs.root);
  }
  refs.actions = actions;
  refs.close.hidden = !actions.onClose;
  refs.diagnosis = diagnosis;
  updatePanel(doc, refs, diagnosis);
  return refs.root;
}

/**
 * @param {HTMLElement} sheet
 * @param {KeyboardEvent} event
 */
function trapFocus(sheet, event) {
  const focusable = Array.from(sheet.querySelectorAll("button:not([disabled])"));
  if (focusable.length === 0) return;
  const first = /** @type {HTMLElement} */ (focusable[0]);
  const last = /** @type {HTMLElement} */ (focusable[focusable.length - 1]);
  const active = sheet.ownerDocument.activeElement;
  if (event.shiftKey && (active === first || !sheet.contains(active))) {
    event.preventDefault();
    last.focus();
  } else if (!event.shiftKey && (active === last || !sheet.contains(active))) {
    event.preventDefault();
    first.focus();
  }
}

/**
 * @param {Document} doc
 * @param {() => void} onBackdrop
 * @returns {{ layer: HTMLElement, dialog: HTMLElement, content: HTMLElement }}
 */
function buildLayer(doc, onBackdrop) {
  const layer = el(doc, "div", "diag-layer");
  const backdrop = el(doc, "div", "diag-backdrop");
  backdrop.addEventListener("click", onBackdrop);
  const dialog = el(doc, "div", "diag-sheet");
  dialog.setAttribute("role", "dialog");
  dialog.setAttribute("aria-modal", "true");
  dialog.setAttribute("aria-label", "Connection diagnosis");
  const content = el(doc, "div", "diag-sheet-content");
  dialog.append(el(doc, "div", "diag-sheet-handle"), content);
  layer.append(backdrop, dialog);
  return { layer, dialog, content };
}

/**
 * @param {DiagnosisModalOptions} options
 * @returns {DiagnosisModal}
 */
export function createDiagnosisModal(options) {
  const doc = options.documentImpl ?? document;
  /** @type {HTMLElement | null} */
  let layer = null;
  /** @type {HTMLElement | null} */
  let dialog = null;
  /** @type {HTMLElement | null} */
  let content = null;
  /** @type {(() => void) | null} */
  let unsubscribe = null;
  /** @type {Element | null} */
  let returnFocus = null;

  const onKey = (/** @type {KeyboardEvent} */ event) => {
    if (event.key === "Escape") {
      event.preventDefault();
      close();
    } else if (event.key === "Tab" && dialog) {
      trapFocus(dialog, event);
    }
  };

  const render = (/** @type {Diagnosis} */ diagnosis) => {
    if (content) renderDiagnosisPanel(content, diagnosis, actions);
  };

  function close() {
    if (!layer) return;
    layer.remove();
    layer = null;
    dialog = null;
    content = null;
    unsubscribe?.();
    unsubscribe = null;
    doc.removeEventListener("keydown", onKey, true);
    const target = /** @type {HTMLElement | null} */ (returnFocus);
    returnFocus = null;
    target?.focus();
    options.onClose?.();
  }

  /** @type {DiagnosisActions} */
  const actions = { onRetry: options.onRetry, onCopy: options.onCopy, onClose: close };

  function open() {
    if (layer) return;
    ensureDiagnosisStyles(doc);
    returnFocus = doc.activeElement;
    ({ layer, dialog, content } = buildLayer(doc, close));
    doc.body.append(layer);
    render(options.getDiagnosis());
    unsubscribe = options.onDiagnosis?.(render) ?? null;
    doc.addEventListener("keydown", onKey, true);
    panels.get(content)?.close.focus({ preventScroll: true });
  }

  return { open, close, isOpen: () => layer !== null };
}
