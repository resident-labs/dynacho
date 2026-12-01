import assert from "node:assert/strict";
import { webcrypto } from "node:crypto";
import test from "node:test";

import { directAddressKind } from "../src/connect_js/host_classification.js";
import {
  ROUTES_STORAGE_KEY,
  createRouteFromOrigin,
  loadRouteCatalog,
  mergeLearnedRoutes,
  reorderRoutesByIds,
  routeKeepsItsHost,
  routeLabelFor,
  routeRank,
  saveRouteCatalog,
  sendsTokenInClear,
  usableRoutes,
} from "../src/connect_js/routes.js";
import { base64UrlEncode, createRouteDriver } from "../src/connect_js/driver.js";

function createMemoryStorage() {
  const map = new Map();
  return {
    getItem: (k) => (map.has(k) ? map.get(k) : null),
    setItem: (k, v) => map.set(k, String(v)),
    removeItem: (k) => map.delete(k),
  };
}

async function createEd25519Fixture(machineId) {
  const pair = await webcrypto.subtle.generateKey("Ed25519", true, ["sign", "verify"]);
  const rawPub = new Uint8Array(await webcrypto.subtle.exportKey("raw", pair.publicKey));
  const keyB64 = base64UrlEncode(rawPub);
  return {
    pin: { machine: machineId, key: keyB64 },
    async signHello(origin, nonce) {
      const msg = new TextEncoder().encode(`dyna-connect-hello.v1\n${machineId}\n${origin}\n${nonce}`);
      const sig = new Uint8Array(await webcrypto.subtle.sign("Ed25519", pair.privateKey, msg));
      return {
        machine: machineId,
        origin,
        nonce,
        sig: base64UrlEncode(sig),
        relay: "https://connect.residentlabs.dev",
        key: keyB64,
      };
    },
  };
}

test("host classification, priority ranks, and route labels match T3 rules", () => {
  assert.equal(directAddressKind("127.0.0.1"), "loopback");
  assert.equal(directAddressKind("localhost"), "loopback");
  assert.equal(directAddressKind("::1"), "loopback");
  assert.equal(directAddressKind("hermeslab.tail123.ts.net"), "tailnet");
  assert.equal(directAddressKind("fd7a:115c:a1e0::1"), "tailnet");
  assert.equal(directAddressKind("100.100.1.5", "tailscale"), "tailnet");
  assert.equal(directAddressKind("100.64.0.10"), "vpn");
  assert.equal(directAddressKind("192.168.1.42"), "lan");
  assert.equal(directAddressKind("10.0.0.9"), "lan");
  assert.equal(directAddressKind("172.16.4.2"), "lan");
  assert.equal(directAddressKind("mybox.local"), "lan");
  assert.equal(directAddressKind("hermeslab"), "lan");
  assert.equal(directAddressKind("app.example.com"), "public");

  assert.ok(routeRank("loopback") < routeRank("lan"));
  assert.ok(routeRank("lan") < routeRank("tailnet"));
  assert.equal(routeRank("tailnet"), routeRank("vpn"));
  assert.ok(routeRank("tailnet") < routeRank("public"));
  assert.ok(routeRank("public") < routeRank("relay"));

  assert.equal(routeLabelFor("http://127.0.0.1:7431", "loopback"), "This device");
  assert.equal(routeLabelFor("http://192.168.1.42:7431", "lan"), "LAN");
  assert.equal(routeLabelFor("https://box.tail.ts.net", "tailnet"), "Tailscale HTTPS");
  assert.equal(routeLabelFor("http://100.100.1.5:7431", "tailnet"), "Tailscale");
  assert.equal(routeLabelFor("http://100.64.0.10:7431", "vpn"), "VPN");
  assert.equal(routeLabelFor("https://custom.example.com", "public"), "custom.example.com");
  assert.equal(routeLabelFor("https://m-1.residentlabs.dev", "relay"), "Connect");
});

test("routeKeepsItsHost, sendsTokenInClear, mergeLearnedRoutes, and user order persistence", () => {
  const relay = createRouteFromOrigin("https://m-1.residentlabs.dev", { kind: "relay" });
  const tsHttps = createRouteFromOrigin("https://box.tail.ts.net", { network: "tailscale" });
  const lanHttp = createRouteFromOrigin("http://192.168.1.42:7431");
  const loop = createRouteFromOrigin("http://127.0.0.1:7431");

  assert.equal(routeKeepsItsHost(relay), true);
  assert.equal(routeKeepsItsHost(tsHttps), true);
  assert.equal(routeKeepsItsHost(loop), true);
  assert.equal(routeKeepsItsHost(lanHttp), false);

  assert.equal(sendsTokenInClear(lanHttp, true), true);
  assert.equal(sendsTokenInClear(lanHttp, false), false);
  assert.equal(sendsTokenInClear(tsHttps, true), false);
  assert.equal(sendsTokenInClear(loop, true), false);

  const mergedHttps = mergeLearnedRoutes({
    activeRoute: relay,
    reported: [
      { kind: "loopback", httpBaseUrl: "http://127.0.0.1:7431" },
      { kind: "lan", httpBaseUrl: "http://192.168.1.42:7431" },
      { kind: "tailnet", httpBaseUrl: "https://box.tail.ts.net", network: "tailscale" },
      { kind: "relay", httpBaseUrl: "https://m-1.residentlabs.dev" },
    ],
    allowInsecure: false,
  });
  assert.deepEqual(
    mergedHttps.map((r) => r.origin),
    ["https://box.tail.ts.net", "https://m-1.residentlabs.dev"],
  );

  const reordered = reorderRoutesByIds(mergedHttps, [
    "https://m-1.residentlabs.dev",
    "https://box.tail.ts.net",
  ]);
  const storage = createMemoryStorage();
  saveRouteCatalog(storage, reordered);
  assert.ok(storage.getItem(ROUTES_STORAGE_KEY));
  const reloaded = loadRouteCatalog(storage);
  assert.deepEqual(
    reloaded.map((r) => r.origin),
    ["https://m-1.residentlabs.dev", "https://box.tail.ts.net"],
  );

  const afterNewRoute = mergeLearnedRoutes({
    entry: { routes: reloaded },
    reported: [{ kind: "public", httpBaseUrl: "https://custom.example.com" }],
    allowInsecure: false,
  });
  assert.deepEqual(
    afterNewRoute.map((r) => r.origin),
    ["https://custom.example.com", "https://m-1.residentlabs.dev", "https://box.tail.ts.net"],
  );

  const usable = usableRoutes([lanHttp, tsHttps, relay], {
    issuedOverSecure: true,
    allowInsecure: false,
  });
  assert.deepEqual(
    usable.map((r) => r.origin),
    ["https://box.tail.ts.net", "https://m-1.residentlabs.dev"],
  );
});

test("checkRoute caches verified HTTPS routes for 5s and never caches plain HTTP LAN routes", async () => {
  const fixture = await createEd25519Fixture("mach_1");
  let nowMs = 1_700_000_000_000;
  let fetchCount = 0;

  const driver = createRouteDriver({
    cryptoImpl: /** @type {Crypto} */ (/** @type {unknown} */ (webcrypto)),
    now: () => nowMs,
    fetchImpl: async (input) => {
      fetchCount += 1;
      const url = new URL(String(input));
      const nonce = url.searchParams.get("nonce") ?? "";
      const hello = await fixture.signHello(url.origin, nonce);
      return new Response(JSON.stringify(hello), { status: 200 });
    },
  });

  const tsRoute = createRouteFromOrigin("https://box.tail.ts.net", { network: "tailscale" });
  const lanRoute = createRouteFromOrigin("http://192.168.1.42:7431");

  const r1 = await driver.checkRoute(tsRoute, fixture.pin);
  const r2 = await driver.checkRoute(tsRoute, fixture.pin);
  assert.equal(r1.status, "ok");
  assert.equal(r2.status, "ok");
  assert.equal(r2.cached, true);
  assert.equal(fetchCount, 1);

  nowMs += 5_001;
  const r3 = await driver.checkRoute(tsRoute, fixture.pin);
  assert.equal(r3.status, "ok");
  assert.equal(fetchCount, 2);

  await driver.checkRoute(lanRoute, fixture.pin);
  await driver.checkRoute(lanRoute, fixture.pin);
  assert.equal(fetchCount, 4, "plain HTTP LAN route must never be cached across checks");
});

test("connectOverRoutes uses 500ms head-start race and preflight verifies ticket before switch", async () => {
  const fixture = await createEd25519Fixture("mach_1");
  const tsRoute = createRouteFromOrigin("https://box.tail.ts.net", { network: "tailscale" });
  const relayRoute = createRouteFromOrigin("https://m-1.residentlabs.dev", { kind: "relay" });

  const driver = createRouteDriver({
    cryptoImpl: /** @type {Crypto} */ (/** @type {unknown} */ (webcrypto)),
    headStartMs: 40,
    checkTimeoutMs: 200,
    fetchImpl: async (input) => {
      const url = new URL(String(input));
      const nonce = url.searchParams.get("nonce") ?? "";
      if (url.origin === tsRoute.origin) {
        await new Promise((resolve) => setTimeout(resolve, 120));
      }
      const hello = await fixture.signHello(url.origin, nonce);
      return new Response(JSON.stringify(hello), { status: 200 });
    },
  });

  /** @type {string[]} */
  const attempted = [];
  const res = await driver.connectOverRoutes([tsRoute, relayRoute], {
    pin: fixture.pin,
    allowInsecure: false,
    issuedOverSecure: true,
    attempt: async (route) => {
      attempted.push(route.origin);
      return { ok: true, socket: /** @type {any} */ ({ id: route.origin }) };
    },
  });
  assert.equal(res.ok, true);
  assert.equal(res.route?.origin, relayRoute.origin);
  assert.deepEqual(attempted, [relayRoute.origin]);

  const pfRefused = await driver.preflight(tsRoute, {
    pin: fixture.pin,
    issuedOverSecure: true,
    mintTicket: async () => ({ ok: false, refused: true, reason: "http_401" }),
  });
  assert.equal(pfRefused.ok, false);
  assert.equal(pfRefused.kind, "refused");

  const pfOk = await driver.preflight(tsRoute, {
    pin: fixture.pin,
    issuedOverSecure: true,
    mintTicket: async () => ({ ok: true, ticket: "ws-tkt-9" }),
  });
  assert.equal(pfOk.ok, true);
  assert.equal(pfOk.ticket, "ws-tkt-9");
});
