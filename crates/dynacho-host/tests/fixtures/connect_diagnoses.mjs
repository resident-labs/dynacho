const UPDATED_AT = Date.UTC(2026, 11, 1, 9, 41, 0);

const TAILNET = {
  id: "tailnet:https://hermeslab.tail9c3e.ts.net",
  label: "Tailscale HTTPS",
  kind: "tailnet",
  origin: "https://hermeslab.tail9c3e.ts.net",
};

const RELAY = {
  id: "relay:https://m-7qx2hermeslab.residentlabs.dev",
  label: "Connect",
  kind: "relay",
  origin: "https://m-7qx2hermeslab.residentlabs.dev",
};

/**
 * @param {string} headline
 * @param {Array<{ label: string, status: string, origin: string }>} routes
 * @returns {string}
 */
function copyText(headline, routes) {
  return [
    `Dyna connection diagnosis · ${new Date(UPDATED_AT).toISOString()}`,
    headline,
    ...routes.map((route) => `${route.label} (${route.origin}): ${route.status}`),
  ].join("\n");
}

const connectedTailscaleRoutes = [
  { ...TAILNET, active: true, status: "active" },
  { ...RELAY, active: false, status: "ready" },
];

const connectedRelayRoutes = [
  { ...TAILNET, active: false, status: "silent", detail: "No answer within 2.5 s. Checking again in 2 min." },
  { ...RELAY, active: true, status: "active" },
];

const tunnelDownRoutes = [
  { ...TAILNET, active: false, status: "cooldown", detail: "Answered but would not open a socket. Trying again in 4 min." },
  { ...RELAY, active: false, status: "silent", detail: "Relay answered; the tunnel behind it did not." },
];

const backoffRoutes = [
  { ...TAILNET, active: true, status: "active" },
  { ...RELAY, active: false, status: "ready" },
];

/** @type {Record<string, import("../../src/connect_js/diagnosis_view.js").Diagnosis>} */
export const DIAGNOSES = {
  "connected-tailscale": {
    routeId: TAILNET.id,
    routeLabel: TAILNET.label,
    routeKind: "tailnet",
    origin: TAILNET.origin,
    phase: "connected",
    headline: "Connected via Tailscale HTTPS",
    summary: "This device reaches hermeslab directly over your tailnet. Connect stays ready if Tailscale drops.",
    hops: [
      { id: "device", label: "This device", status: "ok", detail: "Online, Tailscale running" },
      { id: "server", label: "hermeslab", status: "ok", detail: "Answered in 38 ms, key matches" },
    ],
    steps: [],
    routes: connectedTailscaleRoutes,
    copyText: copyText("Connected via Tailscale HTTPS", connectedTailscaleRoutes),
    updatedAt: UPDATED_AT,
  },
  "connected-relay": {
    routeId: RELAY.id,
    routeLabel: RELAY.label,
    routeKind: "relay",
    origin: RELAY.origin,
    phase: "connected",
    headline: "Connected through Connect",
    summary:
      "Traffic goes through the Resident Labs relay and hermeslab's tunnel. Dyna switches back to Tailscale as soon as it answers.",
    hops: [
      { id: "device", label: "This device", status: "ok", detail: "Online" },
      { id: "relay", label: "Relay", status: "ok", detail: "residentlabs.dev answered in 84 ms" },
      { id: "tunnel", label: "Tunnel", status: "ok", detail: "Connected via Amsterdam" },
      { id: "server", label: "hermeslab", status: "ok", detail: "Key matches the pinned key" },
    ],
    steps: [],
    routes: connectedRelayRoutes,
    copyText: copyText("Connected through Connect", connectedRelayRoutes),
    updatedAt: UPDATED_AT,
  },
  "failed-tunnel-down": {
    routeId: RELAY.id,
    routeLabel: RELAY.label,
    routeKind: "relay",
    origin: RELAY.origin,
    phase: "offline",
    headline: "Cannot reach hermeslab through Connect",
    summary: "The relay is up, but hermeslab's tunnel is not connected, so requests stop at the relay.",
    hops: [
      { id: "device", label: "This device", status: "ok", detail: "Online" },
      { id: "relay", label: "Relay", status: "ok", detail: "residentlabs.dev answered in 91 ms" },
      { id: "tunnel", label: "Tunnel", status: "failed", detail: "hermeslab's tunnel is not connected" },
      { id: "server", label: "hermeslab", status: "unknown", detail: "Unreachable while the tunnel is down" },
    ],
    steps: [
      "Check that hermeslab is powered on and connected to the internet.",
      "On hermeslab, check that the dynacho-tunnel service is running, and restart it if it stopped.",
      "If this device is on hermeslab's network or tailnet, choose Try now to use a direct route.",
    ],
    routes: tunnelDownRoutes,
    copyText: copyText("Cannot reach hermeslab through Connect", tunnelDownRoutes),
    updatedAt: UPDATED_AT,
  },
  "backoff-reconnecting": {
    routeId: TAILNET.id,
    routeLabel: TAILNET.label,
    routeKind: "tailnet",
    origin: TAILNET.origin,
    phase: "backoff",
    headline: "Reconnecting…",
    summary: "The connection to hermeslab dropped. Dyna tries again in 8 s and keeps trying with longer waits.",
    hops: [
      { id: "device", label: "This device", status: "ok", detail: "Online" },
      { id: "server", label: "hermeslab", status: "degraded", detail: "No reply for 12 s" },
    ],
    steps: [
      "Wait a moment: Dyna retries on its own.",
      "If you just changed networks, choose Try now to reconnect at once.",
    ],
    routes: backoffRoutes,
    copyText: copyText("Reconnecting…", backoffRoutes),
    updatedAt: UPDATED_AT,
  },
};
