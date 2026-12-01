/**
 * @typedef {"ok" | "degraded" | "failed" | "unknown"} HopStatus
 * @typedef {{ id: "device" | "relay" | "tunnel" | "server", label: string, status: HopStatus, statusLabel?: string, detail?: string }} DiagnosisHop
 * @typedef {"loopback" | "lan" | "tailnet" | "vpn" | "public" | "relay"} RouteKind
 * @typedef {"connecting" | "connected" | "backoff" | "offline" | "blocked"} ConnectionPhase
 * @typedef {"active" | "ready" | "silent" | "cooldown" | "blocked" | "unusable"} RouteHealthStatus
 *
 * @typedef {{
 *   id: string,
 *   label: string,
 *   kind: string,
 *   origin: string,
 *   active: boolean,
 *   status: RouteHealthStatus,
 *   detail?: string,
 * }} DiagnosisRouteEntry
 *
 * @typedef {{
 *   routeId: string,
 *   routeLabel: string,
 *   routeKind: RouteKind,
 *   origin: string,
 *   phase: ConnectionPhase,
 *   headline: string,
 *   summary: string,
 *   hops: DiagnosisHop[],
 *   steps: string[],
 *   routes: DiagnosisRouteEntry[],
 *   copyText: string,
 *   updatedAt: number,
 * }} Diagnosis
 *
 * @typedef {{
 *   activeRoute: import("./routes.js").ConnectRoute | null,
 *   routes: import("./routes.js").ConnectRoute[],
 *   phase: ConnectionPhase,
 *   reason?: string | null,
 *   machineName?: string | null,
 *   routeStates?: Record<string, { status: RouteHealthStatus, detail?: string }>,
 *   now?: number,
 * }} DiagnosisInput
 */

/**
 * @param {DiagnosisInput} input
 * @returns {Diagnosis}
 */
export function buildDiagnosis(input) {
  const now = input.now ?? Date.now();
  const active = input.activeRoute ?? input.routes[0] ?? null;
  const routeId = active?.id ?? "";
  const routeLabel = active?.label ?? "Connect";
  /** @type {RouteKind} */
  const routeKind = active?.kind ?? "relay";
  const origin = active?.origin ?? "";
  const phase = input.phase;
  const reason = input.reason ?? "";
  const target = input.machineName || "this host";
  const routeStates = input.routeStates ?? {};

  const hops = buildHops(routeKind, phase, reason, routeLabel);
  const { headline, summary, steps } = buildCopy(routeLabel, routeKind, phase, reason, target);

  /** @type {DiagnosisRouteEntry[]} */
  const routes = input.routes.map((route) => {
    const isActive = active !== null && route.id === active.id;
    const tracked = routeStates[route.id];
    /** @type {RouteHealthStatus} */
    const status = isActive && phase === "connected" ? "active" : (tracked?.status ?? "ready");
    return {
      id: route.id,
      label: route.label,
      kind: route.kind,
      origin: route.origin,
      active: isActive,
      status,
      ...(tracked?.detail ? { detail: tracked.detail } : {}),
    };
  });

  const copyText = formatCopyText({
    headline,
    summary,
    phase,
    routeLabel,
    routeKind,
    origin,
    reason,
    hops,
    routes,
    updatedAt: now,
  });

  return {
    routeId,
    routeLabel,
    routeKind,
    origin,
    phase,
    headline,
    summary,
    hops,
    steps,
    routes,
    copyText,
    updatedAt: now,
  };
}

/**
 * @param {RouteKind} routeKind
 * @param {ConnectionPhase} phase
 * @param {string} reason
 * @param {string} routeLabel
 * @returns {DiagnosisHop[]}
 */
function buildHops(routeKind, phase, reason, routeLabel) {
  const isRelay = routeKind === "relay";
  const isPinMismatch = reason === "pin_mismatch";
  const isTunnelDown = reason === "http_502" || reason === "http_503" || reason === "http_530" || reason === "tunnel_down";

  if (phase === "connected") {
    if (isRelay) {
      return [
        { id: "device", label: "This device", status: "ok", detail: "Online" },
        { id: "relay", label: "Relay", status: "ok", detail: "Reachable" },
        { id: "tunnel", label: "Tunnel", status: "ok", detail: "Connected" },
        { id: "server", label: "Server", status: "ok", detail: "Responding" },
      ];
    }
    return [
      { id: "device", label: "This device", status: "ok", detail: "Online" },
      { id: "server", label: "Server", status: "ok", detail: `Direct via ${routeLabel}` },
    ];
  }

  if (phase === "offline") {
    if (isRelay) {
      return [
        { id: "device", label: "This device", status: "failed", detail: "Offline" },
        { id: "relay", label: "Relay", status: "unknown" },
        { id: "tunnel", label: "Tunnel", status: "unknown" },
        { id: "server", label: "Server", status: "unknown" },
      ];
    }
    return [
      { id: "device", label: "This device", status: "failed", detail: "Offline" },
      { id: "server", label: "Server", status: "unknown" },
    ];
  }

  if (phase === "blocked") {
    /** @type {DiagnosisHop} */
    const server = isPinMismatch
      ? { id: "server", label: "Server", status: "failed", statusLabel: "Wrong key", detail: "Machine key mismatch" }
      : { id: "server", label: "Server", status: "failed", detail: reason || "Blocked" };
    if (isRelay) {
      return [
        { id: "device", label: "This device", status: "ok", detail: "Online" },
        { id: "relay", label: "Relay", status: "ok" },
        { id: "tunnel", label: "Tunnel", status: "ok" },
        server,
      ];
    }
    return [{ id: "device", label: "This device", status: "ok", detail: "Online" }, server];
  }

  if (phase === "connecting") {
    if (isRelay) {
      return [
        { id: "device", label: "This device", status: "ok", detail: "Online" },
        { id: "relay", label: "Relay", status: "degraded", detail: "Connecting" },
        { id: "tunnel", label: "Tunnel", status: "unknown" },
        { id: "server", label: "Server", status: "unknown" },
      ];
    }
    return [
      { id: "device", label: "This device", status: "ok", detail: "Online" },
      { id: "server", label: "Server", status: "degraded", detail: "Connecting" },
    ];
  }

  if (isRelay) {
    if (isTunnelDown) {
      return [
        { id: "device", label: "This device", status: "ok", detail: "Online" },
        { id: "relay", label: "Relay", status: "ok", detail: "Reachable" },
        { id: "tunnel", label: "Tunnel", status: "failed", detail: "Tunnel unreachable" },
        { id: "server", label: "Server", status: "unknown" },
      ];
    }
    return [
      { id: "device", label: "This device", status: "ok", detail: "Online" },
      { id: "relay", label: "Relay", status: "degraded", detail: "Retrying" },
      { id: "tunnel", label: "Tunnel", status: "degraded", detail: reason || "Interrupted" },
      { id: "server", label: "Server", status: "unknown" },
    ];
  }

  return [
    { id: "device", label: "This device", status: "ok", detail: "Online" },
    { id: "server", label: "Server", status: "failed", detail: reason || "Unreachable" },
  ];
}

/**
 * @param {string} routeLabel
 * @param {RouteKind} routeKind
 * @param {ConnectionPhase} phase
 * @param {string} reason
 * @param {string} target
 * @returns {{ headline: string, summary: string, steps: string[] }}
 */
function buildCopy(routeLabel, routeKind, phase, reason, target) {
  if (phase === "connected") {
    return {
      headline: `Connected via ${routeLabel}`,
      summary:
        routeKind === "relay"
          ? `Connected to ${target} through Resident Labs Connect.`
          : `Connected directly to ${target} over ${routeLabel}.`,
      steps: [],
    };
  }
  if (phase === "offline") {
    return {
      headline: "This device is offline",
      summary: "Waiting for network connectivity before reconnecting.",
      steps: [
        "Check Wi-Fi or cellular data on this device.",
        "Tap Try now once your connection is back.",
      ],
    };
  }
  if (phase === "blocked") {
    if (reason === "pin_mismatch") {
      return {
        headline: "Machine identity mismatch",
        summary: `The host at this address did not match the pinned key for ${target}.`,
        steps: [
          "Verify you are connecting to the expected machine.",
          "If the host was re-linked, sign in again to trust its new key.",
        ],
      };
    }
    return {
      headline: "Connection blocked",
      summary: `Cannot connect to ${target} over any usable route.`,
      steps: [
        "Check that the host is linked and reachable.",
        "If your access was revoked, sign in again.",
      ],
    };
  }
  if (phase === "connecting") {
    return {
      headline: `Connecting via ${routeLabel}…`,
      summary: `Establishing a live session with ${target}.`,
      steps: [],
    };
  }
  if (routeKind === "relay" && (reason === "http_502" || reason === "http_503" || reason === "http_530" || reason === "tunnel_down")) {
    return {
      headline: `Cannot reach ${target} through Connect`,
      summary: "The Connect relay is reachable, but the tunnel to the host is down.",
      steps: [
        "Check that Dyna and the Dyna tunnel service are running on the host.",
        "If Tailscale HTTPS is enabled, ensure Tailscale is connected on this device.",
      ],
    };
  }
  return {
    headline: "Reconnecting…",
    summary: `Connection to ${target} over ${routeLabel} was interrupted; retrying automatically.`,
    steps: [
      "Check that the host is awake and online.",
      "Tap Try now to retry immediately.",
    ],
  };
}

/**
 * @param {{
 *   headline: string,
 *   summary: string,
 *   phase: ConnectionPhase,
 *   routeLabel: string,
 *   routeKind: RouteKind,
 *   origin: string,
 *   reason: string,
 *   hops: DiagnosisHop[],
 *   routes: DiagnosisRouteEntry[],
 *   updatedAt: number,
 * }} data
 * @returns {string}
 */
function formatCopyText(data) {
  const lines = [
    `Dyna Connect diagnostics (${new Date(data.updatedAt).toISOString()})`,
    `Status: ${data.headline} [${data.phase}]`,
    `Active route: ${data.routeLabel} (${data.routeKind}) ${data.origin}`.trim(),
  ];
  if (data.reason) lines.push(`Reason: ${data.reason}`);
  lines.push("Hops:");
  for (const hop of data.hops) {
    lines.push(`  - ${hop.label}: ${hop.status}${hop.detail ? ` (${hop.detail})` : ""}`);
  }
  if (data.routes.length > 0) {
    lines.push("Routes:");
    for (const r of data.routes) {
      const tag = r.active ? " [active]" : "";
      lines.push(`  - ${r.label} (${r.kind}) ${r.origin}: ${r.status}${tag}`);
    }
  }
  return lines.join("\n");
}
