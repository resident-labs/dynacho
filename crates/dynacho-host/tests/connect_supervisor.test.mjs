import assert from "node:assert/strict";
import test from "node:test";

import { buildDiagnosis } from "../src/connect_js/diagnosis.js";
import { createRouteFromOrigin } from "../src/connect_js/routes.js";
import {
  BACKOFF_MAX_MS,
  BACKOFF_RESET_AFTER_MS,
  BETTER_ROUTE_CHECK_INTERVAL_MS,
  BETTER_ROUTE_COOLDOWN_MS,
  EnvironmentSupervisor,
  SILENT_ROUTE_BACKOFF_BASE_MS,
  SILENT_ROUTE_BACKOFF_MAX_MS,
  SILENT_SOCKET_NEARBY_MS,
  computeBackoffDelayMs,
  computeSessionLossDelayMs,
  computeSilentRouteBackoffMs,
} from "../src/connect_js/supervisor.js";

function createFakeTimers() {
  let nextId = 1;
  /** @type {Map<number, { fn: () => void, ms: number, interval: boolean }>} */
  const timers = new Map();
  return {
    timers,
    setTimer: (fn, ms) => {
      const id = nextId++;
      timers.set(id, { fn, ms, interval: false });
      return id;
    },
    clearTimer: (id) => timers.delete(/** @type {number} */ (id)),
    setIntervalImpl: (fn, ms) => {
      const id = nextId++;
      timers.set(id, { fn, ms, interval: true });
      return id;
    },
    clearIntervalImpl: (id) => timers.delete(/** @type {number} */ (id)),
  };
}

class FakeSocket {
  /** @param {string} origin */
  constructor(origin) {
    this.origin = origin;
    this.closed = false;
    this.onopen = null;
    this.onmessage = null;
    this.onerror = null;
    this.onclose = null;
  }
  open() {
    this.onopen?.();
  }
  close() {
    if (this.closed) return;
    this.closed = true;
    this.onclose?.();
  }
}

test("backoff curve, first session-loss delay, and silent-route backoff math", () => {
  assert.equal(computeBackoffDelayMs(0, () => 0), 500);
  assert.equal(computeBackoffDelayMs(0, () => 1), 1_000);
  assert.equal(computeBackoffDelayMs(1, () => 1), 2_000);
  assert.equal(computeBackoffDelayMs(20, () => 1), BACKOFF_MAX_MS);

  assert.equal(computeSessionLossDelayMs(() => 0), 125);
  assert.equal(computeSessionLossDelayMs(() => 1), 250);

  assert.equal(computeSilentRouteBackoffMs(0), SILENT_ROUTE_BACKOFF_BASE_MS);
  assert.equal(computeSilentRouteBackoffMs(1), 120_000);
  assert.equal(computeSilentRouteBackoffMs(10), SILENT_ROUTE_BACKOFF_MAX_MS);
});

test("supervisor switches back on 60s tick, cools down flaky routes for 5m, and backs off silent routes", async () => {
  const timers = createFakeTimers();
  let nowMs = 1_700_000_000_000;
  const tsRoute = createRouteFromOrigin("https://box.tail.ts.net", { network: "tailscale" });
  const relayRoute = createRouteFromOrigin("https://m-1.residentlabs.dev", { kind: "relay" });

  let preflightMode = "silent";
  let tsOpenShouldFail = false;
  /** @type {FakeSocket[]} */
  const sockets = [];
  let preflightCalls = 0;

  const fakeDriver = {
    checkRoute: async () => ({ status: "ok" }),
    preflight: async (route) => {
      preflightCalls += 1;
      if (preflightMode === "silent") return { ok: false, kind: "silent", reason: "timeout" };
      return { ok: true, route, ticket: "ws-better" };
    },
    connectOverRoutes: async (routes, opts) => {
      const target = routes.find((r) => r.origin === relayRoute.origin) ?? routes[0];
      const opened = await opts.attempt(target);
      return { ok: opened.ok, route: target, socket: opened.socket };
    },
    clearCache() {},
  };

  const sup = new EnvironmentSupervisor({
    routes: [tsRoute, relayRoute],
    driver: /** @type {any} */ (fakeDriver),
    now: () => nowMs,
    random: () => 1,
    setTimer: timers.setTimer,
    clearTimer: timers.clearTimer,
    setIntervalImpl: timers.setIntervalImpl,
    clearIntervalImpl: timers.clearIntervalImpl,
    mintTicket: async () => ({ ok: true, ticket: "tkt" }),
    openSocket: async (route) => {
      if (route.origin === tsRoute.origin && tsOpenShouldFail) {
        return { ok: false, reason: "ws_failed" };
      }
      const sock = new FakeSocket(route.origin);
      sockets.push(sock);
      return { ok: true, socket: /** @type {any} */ (sock) };
    },
  });

  sup.start();
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(sockets.length, 1);
  assert.equal(sup.activeRoute()?.origin, relayRoute.origin);
  sockets[0].open();

  const stability = [...timers.timers.entries()].find(([, t]) => !t.interval && t.ms === BACKOFF_RESET_AFTER_MS);
  assert.ok(stability, "30s stability reset timer should be scheduled");
  const betterTick = [...timers.timers.entries()].find(
    ([, t]) => t.interval && t.ms === BETTER_ROUTE_CHECK_INTERVAL_MS,
  );
  assert.ok(betterTick, "60s better-route interval should be scheduled");

  await sup.checkBetterRoutes();
  assert.equal(preflightCalls, 1);
  await sup.checkBetterRoutes();
  assert.equal(preflightCalls, 1, "silent route must back off for 60s");

  sup.onOnline();
  preflightMode = "ok";
  tsOpenShouldFail = true;
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(preflightCalls, 2, "network recovery resets silent backoff");
  assert.equal(sup.activeRoute()?.origin, relayRoute.origin, "flaky switch keeps relay active");

  await sup.checkBetterRoutes();
  assert.equal(preflightCalls, 2, "flaky route must stay in 5m cooldown");

  nowMs += BETTER_ROUTE_COOLDOWN_MS + 1;
  tsOpenShouldFail = false;
  const switched = await sup.checkBetterRoutes();
  assert.equal(switched, true);
  assert.equal(sup.activeRoute()?.origin, tsRoute.origin);
  assert.equal(sockets[0].closed, true, "old relay socket closed after in-place switch");

  sup.stop();
  assert.equal(timers.timers.size, 0, "stop() must clear all timers");
});

test("silent-socket detection replaces dead WS when HTTP checkRoute responds", async () => {
  const timers = createFakeTimers();
  let nowMs = 1_700_000_000_000;
  const tsRoute = createRouteFromOrigin("https://box.tail.ts.net", { network: "tailscale" });
  /** @type {FakeSocket[]} */
  const sockets = [];
  let checkCalls = 0;

  const fakeDriver = {
    checkRoute: async () => {
      checkCalls += 1;
      return { status: "ok" };
    },
    preflight: async () => ({ ok: false, kind: "silent" }),
    connectOverRoutes: async (routes, opts) => {
      const opened = await opts.attempt(routes[0]);
      return { ok: opened.ok, route: routes[0], socket: opened.socket };
    },
    clearCache() {},
  };

  const sup = new EnvironmentSupervisor({
    routes: [tsRoute],
    driver: /** @type {any} */ (fakeDriver),
    now: () => nowMs,
    setTimer: timers.setTimer,
    clearTimer: timers.clearTimer,
    setIntervalImpl: timers.setIntervalImpl,
    clearIntervalImpl: timers.clearIntervalImpl,
    mintTicket: async () => ({ ok: true, ticket: "tkt" }),
    openSocket: async (route) => {
      const sock = new FakeSocket(route.origin);
      sockets.push(sock);
      return { ok: true, socket: /** @type {any} */ (sock) };
    },
  });

  sup.start();
  await new Promise((r) => setTimeout(r, 0));
  sockets[0].open();

  sup.probeLiveSocket("application-active");
  const probeTimer = [...timers.timers.entries()].find(
    ([, t]) => !t.interval && t.ms === SILENT_SOCKET_NEARBY_MS,
  );
  assert.ok(probeTimer, "nearby silent-socket probe should fire after 500ms");
  timers.timers.delete(probeTimer[0]);
  probeTimer[1].fn();
  await new Promise((r) => setTimeout(r, 10));

  assert.equal(checkCalls, 1);
  assert.equal(sockets[0].closed, true, "dead socket must be replaced when HTTP answers");
  assert.equal(sockets.length, 2, "replacement socket should open immediately");

  sup.stop();
  assert.equal(timers.timers.size, 0);
});

test("buildDiagnosis produces exact hops and copyText for relay, tailnet, tunnel-down, and pin-mismatch", () => {
  const relay = createRouteFromOrigin("https://m-1.residentlabs.dev", { kind: "relay" });
  const ts = createRouteFromOrigin("https://box.tail.ts.net", { network: "tailscale" });

  const dRelay = buildDiagnosis({
    activeRoute: relay,
    routes: [ts, relay],
    phase: "connected",
    machineName: "hermeslab",
    now: 1_700_000_000_000,
  });
  assert.equal(dRelay.headline, "Connected via Connect");
  assert.deepEqual(
    dRelay.hops.map((h) => h.id),
    ["device", "relay", "tunnel", "server"],
  );
  assert.ok(dRelay.hops.every((h) => h.status === "ok"));
  assert.ok(dRelay.copyText.includes("Connected via Connect"));

  const dTs = buildDiagnosis({
    activeRoute: ts,
    routes: [ts, relay],
    phase: "connected",
    machineName: "hermeslab",
    now: 1_700_000_000_000,
  });
  assert.equal(dTs.headline, "Connected via Tailscale HTTPS");
  assert.deepEqual(
    dTs.hops.map((h) => h.id),
    ["device", "server"],
  );

  const dDown = buildDiagnosis({
    activeRoute: relay,
    routes: [relay],
    phase: "backoff",
    reason: "tunnel_down",
    machineName: "hermeslab",
    now: 1_700_000_000_000,
  });
  assert.equal(dDown.headline, "Cannot reach hermeslab through Connect");
  assert.equal(dDown.hops.find((h) => h.id === "tunnel")?.status, "failed");
  assert.ok(dDown.steps.length > 0);

  const dPin = buildDiagnosis({
    activeRoute: ts,
    routes: [ts],
    phase: "blocked",
    reason: "pin_mismatch",
    machineName: "hermeslab",
    now: 1_700_000_000_000,
  });
  assert.equal(dPin.headline, "Machine identity mismatch");
  assert.equal(dPin.hops.find((h) => h.id === "server")?.status, "failed");
  assert.equal(dPin.hops.find((h) => h.id === "server")?.statusLabel, "Wrong key");
  assert.ok(dPin.steps.every((step) => !step.includes("/connect")));
  assert.ok(!dPin.copyText.toLowerCase().includes("dynacho"));
});
