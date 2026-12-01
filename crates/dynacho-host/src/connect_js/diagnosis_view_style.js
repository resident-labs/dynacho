export const DIAGNOSIS_STYLE_ID = "dyna-diagnosis-view-style";

export const DIAGNOSIS_VIEW_CSS = `
.diag-layer, .diag-panel {
  --diag-panel: var(--nacho-panel, #0e0f12);
  --diag-card: var(--nacho-card, #141519);
  --diag-hover: var(--nacho-hover, #1c1e24);
  --diag-pressed: var(--nacho-pressed, #24272f);
  --diag-border: var(--nacho-border, #22242b);
  --diag-border-strong: var(--nacho-border-strong, #343742);
  --diag-text: var(--nacho-text, #f4f5f7);
  --diag-muted: var(--nacho-muted, #9498a4);
  --diag-accent: var(--nacho-accent, #5b76ff);
  --diag-accent-soft: var(--nacho-accent-soft, rgba(91, 118, 255, 0.141));
  --diag-accent-hover: var(--nacho-accent-hover, #6f88ff);
  --diag-accent-ink: var(--nacho-accent-ink, #ffffff);
  --diag-success: var(--nacho-success, #34d399);
  --diag-success-bg: var(--nacho-success-bg, rgba(16, 185, 129, 0.118));
  --diag-warning: var(--nacho-warning, #fbbf24);
  --diag-warning-bg: var(--nacho-warning-bg, rgba(245, 158, 11, 0.118));
  --diag-danger: var(--nacho-danger, #f87171);
  --diag-danger-bg: var(--nacho-danger-bg, rgba(239, 68, 68, 0.133));
  --diag-font: var(--n-font, -apple-system, BlinkMacSystemFont, "Segoe UI", Inter, Roboto, "Helvetica Neue", sans-serif);
  --diag-mono: var(--n-mono, ui-monospace, "SF Mono", SFMono-Regular, "JetBrains Mono", Menlo, Consolas, monospace);
  --diag-ease: var(--n-ease, cubic-bezier(0.22, 1, 0.36, 1));
  --diag-shadow: var(--n-shadow-lg, 0 18px 40px -12px rgba(0, 0, 0, 0.65), 0 4px 10px -2px rgba(0, 0, 0, 0.35));
}

@media (prefers-color-scheme: light) {
  :root:not([data-theme]) .diag-layer, :root:not([data-theme]) .diag-panel {
    --diag-panel: var(--nacho-panel, #f4f4f6);
    --diag-card: var(--nacho-card, #ffffff);
    --diag-hover: var(--nacho-hover, #ececef);
    --diag-pressed: var(--nacho-pressed, #e2e2e8);
    --diag-border: var(--nacho-border, #e4e4e8);
    --diag-border-strong: var(--nacho-border-strong, #cfcfd8);
    --diag-text: var(--nacho-text, #18181b);
    --diag-muted: var(--nacho-muted, #6e6e78);
    --diag-accent: var(--nacho-accent, #3b5bdb);
    --diag-accent-soft: var(--nacho-accent-soft, rgba(59, 91, 219, 0.102));
    --diag-accent-hover: var(--nacho-accent-hover, #4c6ef5);
    --diag-success: var(--nacho-success, #059669);
    --diag-success-bg: var(--nacho-success-bg, rgba(16, 185, 129, 0.094));
    --diag-warning: var(--nacho-warning, #d97706);
    --diag-warning-bg: var(--nacho-warning-bg, rgba(245, 158, 11, 0.094));
    --diag-danger: var(--nacho-danger, #dc2626);
    --diag-danger-bg: var(--nacho-danger-bg, rgba(239, 68, 68, 0.102));
    --diag-shadow: var(--n-shadow-lg, 0 18px 40px -12px rgba(24, 24, 27, 0.2), 0 4px 10px -2px rgba(24, 24, 27, 0.08));
  }
}

.diag-layer {
  position: fixed;
  inset: 0;
  z-index: 500;
}

.diag-backdrop {
  position: absolute;
  inset: 0;
  background: rgba(0, 0, 0, 0.5);
  animation: diag-fade 0.2s ease both;
}

:root[data-theme="light"] .diag-backdrop {
  background: rgba(24, 24, 27, 0.32);
}

.diag-sheet {
  position: absolute;
  left: 0;
  right: 0;
  bottom: 0;
  display: flex;
  flex-direction: column;
  max-height: calc(var(--n-vvh, 100dvh) - 24px - env(safe-area-inset-top));
  border-top: 1px solid var(--diag-border);
  border-radius: 16px 16px 0 0;
  background: var(--diag-panel);
  box-shadow: var(--diag-shadow);
  animation: diag-sheet-in 0.28s var(--diag-ease) both;
}

.diag-sheet-handle {
  flex-shrink: 0;
  width: 36px;
  height: 4px;
  margin: 8px auto 0;
  border-radius: 2px;
  background: var(--diag-border-strong);
}

.diag-sheet-content {
  display: flex;
  flex: 1 1 auto;
  flex-direction: column;
  min-height: 0;
}

.diag-panel {
  display: flex;
  flex: 1 1 auto;
  flex-direction: column;
  min-width: 0;
  min-height: 0;
  color: var(--diag-text);
  font: 13px/1.45 var(--diag-font);
}

.diag-panel [hidden] {
  display: none !important;
}

:not(.diag-sheet-content) > .diag-panel {
  position: absolute;
  inset: 0;
  padding-top: env(safe-area-inset-top);
  background: var(--diag-panel);
}

.diag-icon {
  display: inline-flex;
  flex-shrink: 0;
}

.diag-icon svg {
  display: block;
}

.diag-head {
  display: flex;
  flex-shrink: 0;
  align-items: center;
  gap: 8px;
  min-height: 56px;
  padding: 4px 4px 4px 16px;
}

.diag-head-gap {
  flex: 1 1 auto;
}

.diag-route,
.diag-phase {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
  height: 24px;
  font-size: 12px;
  line-height: 16px;
  font-weight: 500;
  white-space: nowrap;
}

.diag-route {
  padding: 0 8px 0 7px;
  border: 1px solid var(--diag-border);
  border-radius: 7px;
  background: var(--diag-card);
  color: var(--diag-text);
}

.diag-route-glyph {
  display: inline-flex;
  color: var(--diag-muted);
}

.diag-route-label {
  overflow: hidden;
  text-overflow: ellipsis;
}

.diag-phase {
  --tone: var(--diag-muted);
  --tone-bg: var(--diag-hover);
  padding: 0 9px 0 8px;
  border-radius: 99px;
  background: var(--tone-bg);
  color: color-mix(in srgb, var(--tone) 82%, var(--diag-text));
}

.diag-phase.is-connected { --tone: var(--diag-success); --tone-bg: var(--diag-success-bg); }
.diag-phase.is-connecting { --tone: var(--diag-accent); --tone-bg: var(--diag-accent-soft); }
.diag-phase.is-backoff { --tone: var(--diag-warning); --tone-bg: var(--diag-warning-bg); }
.diag-phase.is-offline,
.diag-phase.is-blocked { --tone: var(--diag-danger); --tone-bg: var(--diag-danger-bg); }

.diag-phase-dot {
  width: 6px;
  height: 6px;
  border-radius: 99px;
  background: var(--tone);
}

.diag-phase.is-connecting .diag-phase-dot,
.diag-phase.is-backoff .diag-phase-dot {
  animation: diag-pulse 1.4s ease-in-out infinite;
}

.diag-close {
  display: inline-grid;
  flex-shrink: 0;
  place-items: center;
  width: 48px;
  height: 48px;
  padding: 0;
  border: 0;
  border-radius: 10px;
  background: transparent;
  color: var(--diag-muted);
  cursor: pointer;
  -webkit-tap-highlight-color: transparent;
  transition: background-color 0.12s ease, color 0.12s ease;
}

.diag-close:active {
  background: var(--diag-pressed);
}

.diag-body {
  display: grid;
  flex: 1 1 auto;
  align-content: start;
  gap: 22px;
  min-height: 0;
  padding: 6px 16px 22px;
  overflow-y: auto;
  overscroll-behavior: contain;
  scrollbar-width: thin;
  scrollbar-color: var(--diag-border-strong) transparent;
}

.diag-headline {
  margin: 0;
  font-size: 17px;
  line-height: 23px;
  font-weight: 600;
  letter-spacing: -0.01em;
  overflow-wrap: anywhere;
  text-wrap: balance;
}

.diag-summary {
  max-width: 62ch;
  margin: 6px 0 0;
  color: var(--diag-muted);
  font-size: 13px;
  line-height: 19px;
  overflow-wrap: anywhere;
  text-wrap: pretty;
}

.diag-section-head {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 12px;
  margin-bottom: 8px;
}

.diag-section-title {
  margin: 0;
  color: var(--diag-muted);
  font-size: 12px;
  line-height: 16px;
  font-weight: 600;
}

.diag-steps > .diag-section-title {
  margin-bottom: 10px;
}

.diag-checked {
  color: var(--diag-muted);
  font-size: 12px;
  line-height: 16px;
  font-variant-numeric: tabular-nums;
}

.diag-path {
  padding: 14px;
  border: 1px solid var(--diag-border);
  border-radius: 12px;
  background: var(--diag-card);
}

.diag-hops {
  display: grid;
  margin: 0;
  padding: 0;
  list-style: none;
}

.diag-hop {
  --link-c: var(--diag-border-strong);
  --link-gap: var(--link-c);
  position: relative;
  display: grid;
  grid-template-columns: 36px minmax(0, 1fr);
  column-gap: 12px;
  padding-bottom: 22px;
}

.diag-hop:last-child {
  padding-bottom: 0;
}

.diag-hop[data-link]::after {
  content: "";
  position: absolute;
  left: 17px;
  top: 42px;
  bottom: 2px;
  width: 2px;
  border-radius: 1px;
  background: repeating-linear-gradient(180deg, var(--link-c) 0 4px, var(--link-gap) 4px 8px);
}

.diag-hop[data-link="ok"] { --link-c: color-mix(in srgb, var(--diag-success) 55%, transparent); }
.diag-hop[data-link="degraded"] { --link-c: var(--diag-warning); --link-gap: transparent; }
.diag-hop[data-link="failed"] { --link-c: var(--diag-danger); --link-gap: transparent; }
.diag-hop[data-link="unknown"] { --link-c: var(--diag-border-strong); --link-gap: transparent; }

.diag-node {
  --tone: var(--diag-success);
  position: relative;
  display: grid;
  place-items: center;
  width: 36px;
  height: 36px;
  border: 1px solid var(--diag-border-strong);
  border-radius: 50%;
  background: var(--diag-panel);
  color: var(--diag-text);
}

.diag-hop.is-degraded .diag-node {
  --tone: var(--diag-warning);
  border-color: color-mix(in srgb, var(--diag-warning) 50%, transparent);
  background: var(--diag-warning-bg);
  color: var(--diag-warning);
}

.diag-hop.is-failed .diag-node {
  --tone: var(--diag-danger);
  border-color: color-mix(in srgb, var(--diag-danger) 50%, transparent);
  background: var(--diag-danger-bg);
  color: var(--diag-danger);
}

.diag-hop.is-unknown .diag-node {
  --tone: var(--diag-border-strong);
  border-style: dashed;
  color: var(--diag-muted);
}

.diag-node-badge {
  position: absolute;
  right: -3px;
  bottom: -3px;
  display: grid;
  place-items: center;
  width: 16px;
  height: 16px;
  border-radius: 50%;
  background: var(--tone);
  color: var(--diag-accent-ink);
  box-shadow: 0 0 0 2px var(--diag-card);
}

.diag-node-badge svg {
  stroke-width: 3.2;
}

.diag-hop.is-unknown .diag-node-badge {
  color: var(--diag-text);
}

.diag-hop-text {
  display: flex;
  flex-wrap: wrap;
  align-content: center;
  align-items: baseline;
  column-gap: 8px;
  row-gap: 1px;
  min-width: 0;
  min-height: 36px;
}

.diag-hop-label {
  font-size: 13px;
  line-height: 18px;
  font-weight: 600;
}

.diag-hop-status {
  color: color-mix(in srgb, var(--diag-success) 82%, var(--diag-text));
  font-size: 12px;
  line-height: 16px;
  font-weight: 500;
}

.diag-hop.is-degraded .diag-hop-status { color: color-mix(in srgb, var(--diag-warning) 82%, var(--diag-text)); }
.diag-hop.is-failed .diag-hop-status { color: color-mix(in srgb, var(--diag-danger) 82%, var(--diag-text)); }
.diag-hop.is-unknown .diag-hop-status { color: var(--diag-muted); }

.diag-hop-detail {
  flex-basis: 100%;
  color: var(--diag-muted);
  font-size: 12px;
  line-height: 17px;
  overflow-wrap: anywhere;
  text-wrap: pretty;
}

.diag-routes {
  margin: 0;
  padding: 0;
  overflow: hidden;
  border: 1px solid var(--diag-border);
  border-radius: 12px;
  background: var(--diag-card);
  list-style: none;
}

.diag-route-row {
  display: grid;
  grid-template-columns: 16px minmax(0, 1fr) auto;
  align-items: center;
  column-gap: 12px;
  row-gap: 1px;
  min-height: 56px;
  padding: 10px 14px;
  color: var(--diag-muted);
}

.diag-route-row > .diag-icon {
  grid-area: 1 / 1;
}

.diag-route-row > .diag-badge {
  grid-area: 1 / 3;
  justify-self: end;
}

.diag-route-name {
  grid-area: 1 / 2;
}

.diag-route-row + .diag-route-row {
  border-top: 1px solid var(--diag-border);
}

.diag-route-row.is-active > .diag-icon {
  color: var(--diag-accent);
}

.diag-route-text {
  display: contents;
}

.diag-route-origin,
.diag-route-detail {
  grid-column: 2 / -1;
}

.diag-route-name {
  color: var(--diag-text);
  font-size: 13px;
  line-height: 18px;
  font-weight: 600;
}

.diag-route-origin {
  font: 12px/16px var(--diag-mono);
  overflow-wrap: anywhere;
  word-break: break-all;
}

.diag-route-detail {
  font-size: 12px;
  line-height: 16px;
  overflow-wrap: anywhere;
  text-wrap: pretty;
}

.diag-badge {
  --tone: var(--diag-muted);
  --tone-bg: var(--diag-hover);
  display: inline-flex;
  align-items: center;
  height: 22px;
  padding: 0 8px;
  border-radius: 6px;
  background: var(--tone-bg);
  color: color-mix(in srgb, var(--tone) 82%, var(--diag-text));
  font-size: 12px;
  line-height: 16px;
  font-weight: 500;
  white-space: nowrap;
}

.diag-badge.is-active { --tone: var(--diag-accent); --tone-bg: var(--diag-accent-soft); }
.diag-badge.is-ready { --tone: var(--diag-success); --tone-bg: var(--diag-success-bg); }
.diag-badge.is-silent { --tone: var(--diag-warning); --tone-bg: var(--diag-warning-bg); }
.diag-badge.is-blocked { --tone: var(--diag-danger); --tone-bg: var(--diag-danger-bg); }
.diag-badge.is-cooldown,
.diag-badge.is-unusable { color: var(--diag-muted); }

.diag-steps-list {
  display: grid;
  gap: 10px;
  margin: 0;
  padding: 0;
  list-style: none;
  counter-reset: diag-step;
}

.diag-step {
  position: relative;
  min-height: 22px;
  padding: 2px 0 0 34px;
  font-size: 13px;
  line-height: 19px;
  overflow-wrap: anywhere;
  text-wrap: pretty;
  counter-increment: diag-step;
}

.diag-step::before {
  content: counter(diag-step);
  position: absolute;
  top: 0;
  left: 0;
  display: grid;
  place-items: center;
  width: 22px;
  height: 22px;
  border: 1px solid var(--diag-border-strong);
  border-radius: 50%;
  color: var(--diag-muted);
  font-size: 11.5px;
  line-height: 1;
  font-weight: 600;
  font-variant-numeric: tabular-nums;
}

.diag-foot {
  display: grid;
  flex-shrink: 0;
  grid-template-columns: 1fr 1fr;
  gap: 8px;
  padding: 12px 16px calc(12px + env(safe-area-inset-bottom));
  border-top: 1px solid var(--diag-border);
}

.diag-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 8px;
  min-width: 0;
  height: 48px;
  padding: 0 14px;
  border: 1px solid transparent;
  border-radius: 10px;
  font: 600 14px/18px var(--diag-font);
  white-space: nowrap;
  cursor: pointer;
  user-select: none;
  -webkit-tap-highlight-color: transparent;
  transition: background-color 0.12s ease, border-color 0.12s ease, color 0.12s ease, opacity 0.12s ease;
}

.diag-btn-label {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
}

.diag-btn-glyph {
  display: inline-flex;
}

.diag-btn-primary {
  background: var(--diag-accent);
  color: var(--diag-accent-ink);
}

.diag-btn-secondary {
  border-color: var(--diag-border);
  background: var(--diag-card);
  color: var(--diag-text);
}

.diag-btn-secondary .diag-btn-glyph {
  color: var(--diag-muted);
}

.diag-btn-secondary:active {
  background: var(--diag-pressed);
}

.diag-btn-primary:active {
  opacity: 0.88;
}

.diag-btn:disabled {
  opacity: 0.55;
  cursor: default;
}

.diag-signin {
  grid-column: 1 / -1;
  text-decoration: none;
}

.diag-copy[data-state="copied"] .diag-btn-glyph { color: var(--diag-success); }
.diag-copy[data-state="failed"] .diag-btn-glyph { color: var(--diag-danger); }

.diag-retry.is-busy .diag-btn-glyph {
  animation: diag-spin 1s linear infinite;
}

.diag-btn:focus-visible,
.diag-close:focus-visible {
  outline: 2px solid color-mix(in srgb, var(--diag-accent) 72%, transparent);
  outline-offset: 2px;
}

.diag-copy-buffer {
  position: fixed;
  top: 0;
  left: -9999px;
  opacity: 0;
  pointer-events: none;
}

@media (hover: hover) {
  .diag-close:hover {
    background: var(--diag-hover);
    color: var(--diag-text);
  }

  .diag-btn-primary:hover:not(:disabled) {
    background: var(--diag-accent-hover);
  }

  .diag-btn-secondary:hover:not(:disabled) {
    border-color: var(--diag-border-strong);
    background: var(--diag-hover);
  }

  .diag-btn-secondary:hover:not(:disabled) .diag-btn-glyph {
    color: var(--diag-text);
  }
}

@media (min-width: 768px) {
  .diag-layer {
    display: grid;
    place-items: center;
    padding: 24px;
  }

  .diag-sheet {
    position: relative;
    left: auto;
    right: auto;
    bottom: auto;
    width: min(640px, 100%);
    max-height: min(820px, calc(var(--n-vvh, 100dvh) - 48px));
    border: 1px solid var(--diag-border);
    border-radius: 14px;
    animation: diag-rise 0.22s var(--diag-ease) both;
  }

  .diag-sheet-handle {
    display: none;
  }

  .diag-head {
    min-height: 52px;
    padding: 14px 14px 6px 20px;
  }

  :not(.diag-sheet-content) > .diag-panel {
    width: min(640px, calc(100% - 48px));
    height: fit-content;
    max-height: calc(100% - 48px);
    margin: auto;
    padding-top: 0;
    border: 1px solid var(--diag-border);
    border-radius: 14px;
    box-shadow: var(--diag-shadow);
    animation: diag-rise 0.22s var(--diag-ease) both;
  }

  .diag-close {
    width: 32px;
    height: 32px;
    border-radius: 8px;
  }

  .diag-body {
    gap: 24px;
    padding: 8px 20px 24px;
  }

  .diag-headline {
    font-size: 18px;
    line-height: 24px;
  }

  .diag-path {
    padding: 20px 12px 18px;
  }

  .diag-hops {
    grid-auto-columns: minmax(0, 1fr);
    grid-auto-flow: column;
  }

  .diag-hops[data-count="2"] {
    max-width: 400px;
    margin: 0 auto;
  }

  .diag-hop {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 10px;
    padding: 0 6px;
    text-align: center;
  }

  .diag-hop[data-link]::after {
    top: 17px;
    bottom: auto;
    left: calc(50% + 26px);
    right: calc(-50% + 26px);
    width: auto;
    height: 2px;
    background: repeating-linear-gradient(90deg, var(--link-c) 0 4px, var(--link-gap) 4px 8px);
  }

  .diag-hop-text {
    flex-direction: column;
    align-items: center;
    min-height: 0;
  }

  .diag-hop-detail {
    flex-basis: auto;
    margin-top: 2px;
  }

  .diag-route-row {
    min-height: 52px;
    padding: 9px 16px;
  }

  .diag-route-text {
    display: grid;
    gap: 1px;
    min-width: 0;
  }

  .diag-route-text {
    grid-area: 1 / 2;
  }

  .diag-route-name,
  .diag-route-origin,
  .diag-route-detail {
    grid-area: auto;
  }

  .diag-foot {
    display: flex;
    justify-content: flex-end;
    padding: 12px 20px 16px;
  }

  .diag-btn {
    height: 32px;
    padding: 0 12px;
    border-radius: 8px;
    font-size: 13px;
    font-weight: 500;
  }

  .diag-btn-glyph svg {
    width: 14px;
    height: 14px;
  }
}

@keyframes diag-fade {
  from { opacity: 0; }
}

@keyframes diag-sheet-in {
  from { transform: translateY(100%); }
}

@keyframes diag-rise {
  from { opacity: 0; transform: translateY(8px) scale(0.98); }
}

@keyframes diag-pulse {
  50% { opacity: 0.35; }
}

@keyframes diag-spin {
  to { transform: rotate(360deg); }
}

@media (prefers-reduced-motion: reduce) {
  .diag-backdrop,
  .diag-sheet,
  .diag-phase-dot,
  .diag-retry .diag-btn-glyph {
    animation: none !important;
  }
}
`;

/**
 * @param {Document} doc
 */
export function ensureDiagnosisStyles(doc) {
  if (doc.getElementById(DIAGNOSIS_STYLE_ID)) return;
  const style = doc.createElement("style");
  style.id = DIAGNOSIS_STYLE_ID;
  style.textContent = DIAGNOSIS_VIEW_CSS;
  doc.head.append(style);
}
