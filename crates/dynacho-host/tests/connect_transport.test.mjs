import assert from "node:assert/strict";
import { webcrypto } from "node:crypto";
import test from "node:test";

import {
  ConnectTransport,
  FALLBACK_RENEW_MS,
  RENEW_LEAD_MS,
  SESSION_STORAGE_KEY,
  TransportError,
  loadPinFromIdb,
} from "../src/connect_transport.js";
import { base64UrlEncode } from "../src/connect_js/driver.js";

/** @param {string} value */
function base64UrlDecode(value) {
  const normalized = value.replace(/-/g, "+").replace(/_/g, "/");
  const padded = normalized + "=".repeat((4 - (normalized.length % 4)) % 4);
  return Uint8Array.from(atob(padded), (ch) => ch.charCodeAt(0));
}

/**
 * @param {string} proof
 * @param {string} expectedHtu
 */
async function verifyDpopProof(proof, expectedHtu) {
  const parts = proof.split(".");
  assert.equal(parts.length, 3, "DPoP proof must be a 3-part JWS");
  const header = JSON.parse(new TextDecoder().decode(base64UrlDecode(parts[0])));
  const payload = JSON.parse(new TextDecoder().decode(base64UrlDecode(parts[1])));
  const signature = base64UrlDecode(parts[2]);

  assert.equal(header.typ, "dpop+jwt");
  assert.equal(header.alg, "ES256");
  assert.equal(header.jwk?.kty, "EC");
  assert.equal(header.jwk?.crv, "P-256");
  assert.equal(typeof header.jwk?.x, "string");
  assert.equal(typeof header.jwk?.y, "string");

  assert.equal(payload.htm, "POST");
  assert.equal(payload.htu, expectedHtu);
  assert.equal(typeof payload.iat, "number");
  assert.equal(typeof payload.jti, "string");
  assert.ok(payload.jti.length > 0);

  const pubKey = await webcrypto.subtle.importKey(
    "jwk",
    { ...header.jwk, ext: true },
    { name: "ECDSA", namedCurve: "P-256" },
    false,
    ["verify"],
  );
  const valid = await webcrypto.subtle.verify(
    { name: "ECDSA", hash: "SHA-256" },
    pubKey,
    signature,
    new TextEncoder().encode(`${parts[0]}.${parts[1]}`),
  );
  assert.equal(valid, true, "DPoP ES256 signature must verify");
  return { header, payload };
}

function createMemoryStorage() {
  const map = new Map();
  return {
    getItem: (key) => (map.has(key) ? map.get(key) : null),
    setItem: (key, value) => {
      map.set(key, String(value));
    },
    removeItem: (key) => {
      map.delete(key);
    },
  };
}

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
    clearTimer: (id) => {
      timers.delete(/** @type {number} */ (id));
    },
    setIntervalImpl: (fn, ms) => {
      const id = nextId++;
      timers.set(id, { fn, ms, interval: true });
      return id;
    },
    clearIntervalImpl: (id) => {
      timers.delete(/** @type {number} */ (id));
    },
  };
}

function createJsonResponse(status, body) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

function createEventTarget() {
  /** @type {Map<string, Set<Function>>} */
  const listeners = new Map();
  return {
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, new Set());
      listeners.get(type).add(fn);
    },
    removeEventListener(type, fn) {
      listeners.get(type)?.delete(fn);
    },
    dispatch(type) {
      for (const fn of listeners.get(type) ?? []) fn();
    },
  };
}

class FakeWebSocket {
  /** @type {FakeWebSocket[]} */
  static instances = [];
  /** @param {string} url */
  constructor(url) {
    this.url = url;
    this.closed = false;
    /** @type {(() => void) | null} */
    this.onopen = null;
    /** @type {((event: { data: unknown }) => void) | null} */
    this.onmessage = null;
    /** @type {(() => void) | null} */
    this.onerror = null;
    /** @type {(() => void) | null} */
    this.onclose = null;
    FakeWebSocket.instances.push(this);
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

async function generateDeviceKey() {
  return webcrypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, false, ["sign"]);
}

test("401 with connect-ended redirects to /connect?return=... via location.replace", async () => {
  const redirects = [];
  const storage = createMemoryStorage();
  const transport = new ConnectTransport({
    location: {
      origin: "https://box.example.com",
      pathname: "/rooms/alpha",
      search: "?tab=feed",
      href: "https://box.example.com/rooms/alpha?tab=feed",
      replace: (url) => redirects.push(url),
    },
    storage,
    cryptoImpl: /** @type {Crypto} */ (/** @type {unknown} */ (webcrypto)),
    fetchImpl: async (input, init) => {
      assert.equal(input, "/ui");
      assert.equal(init?.credentials, "same-origin");
      return createJsonResponse(401, { error: "session_ended", code: "connect-ended" });
    },
  });

  await assert.rejects(
    () => transport.fetchSnapshot(),
    (err) => err instanceof TransportError && err.status === 401,
  );
  assert.equal(transport.authState(), "unauthenticated");
  assert.deepEqual(redirects, ["/connect?return=%2Frooms%2Falpha%3Ftab%3Dfeed"]);
});

test("401 unauthenticated with unsafe return path falls back to /", async () => {
  const redirects = [];
  const transport = new ConnectTransport({
    location: {
      origin: "https://box.example.com",
      pathname: "//evil.example",
      search: "",
      href: "https://box.example.com/",
      replace: (url) => redirects.push(url),
    },
    storage: createMemoryStorage(),
    cryptoImpl: /** @type {Crypto} */ (/** @type {unknown} */ (webcrypto)),
    fetchImpl: async () => createJsonResponse(401, { error: "unauthorized" }),
  });

  await assert.rejects(() => transport.fetchSnapshot());
  assert.deepEqual(redirects, ["/connect?return=%2F"]);
});

test("401 with code renew runs deduplicated DPoP renew and retries concurrent requests", async () => {
  const pair = await generateDeviceKey();
  const storage = createMemoryStorage();
  const redirects = [];
  let renewed = false;
  let renewCalls = 0;
  let uiCalls = 0;
  /** @type {string | null} */
  let capturedHeaderProof = null;
  /** @type {string | null} */
  let capturedBodyProof = null;

  const transport = new ConnectTransport({
    location: {
      origin: "https://box.example.com",
      pathname: "/",
      search: "",
      href: "https://box.example.com/",
      replace: (url) => redirects.push(url),
    },
    storage,
    cryptoImpl: /** @type {Crypto} */ (/** @type {unknown} */ (webcrypto)),
    loadDeviceKey: async () => pair,
    now: () => 1_700_000_000_000,
    fetchImpl: async (input, init) => {
      assert.equal(init?.credentials, "same-origin");
      if (input === "/ui") {
        uiCalls += 1;
        if (!renewed) {
          return createJsonResponse(401, { error: "session_expired", code: "renew" });
        }
        return createJsonResponse(200, { root: { type: "box" } });
      }
      if (input === "/api/connect/renew") {
        renewCalls += 1;
        assert.equal(init?.method, "POST");
        const headers = /** @type {Record<string, string>} */ (init?.headers ?? {});
        capturedHeaderProof = headers.DPoP ?? null;
        const parsedBody = JSON.parse(String(init?.body ?? "{}"));
        capturedBodyProof = parsedBody.proof ?? null;
        await new Promise((resolve) => setTimeout(resolve, 10));
        renewed = true;
        return createJsonResponse(200, {
          access_token: "tok-new",
          expires: 1_700_000_900,
          grant_end: 1_700_086_400,
        });
      }
      throw new Error(`Unexpected fetch: ${String(input)}`);
    },
  });

  const [snapA, snapB] = await Promise.all([transport.fetchSnapshot(), transport.fetchSnapshot()]);
  assert.deepEqual(snapA, { root: { type: "box" } });
  assert.deepEqual(snapB, { root: { type: "box" } });
  assert.equal(renewCalls, 1, "concurrent 401s must share one in-flight renew");
  assert.equal(uiCalls, 4, "each concurrent /ui call retries once after renew");
  assert.equal(redirects.length, 0);
  assert.equal(transport.authState(), "ready");
  assert.ok(capturedHeaderProof);
  assert.equal(capturedHeaderProof, capturedBodyProof);
  await verifyDpopProof(capturedHeaderProof, "https://box.example.com/api/connect/renew");

  const stored = JSON.parse(storage.getItem(SESSION_STORAGE_KEY) ?? "null");
  assert.equal(stored.access_token, "tok-new");
  assert.equal(stored.expires, 1_700_000_900);
  assert.equal(stored.grant_end, 1_700_086_400);
});

test("proactive background renew schedules 2 minutes before expires and updates sessionStorage", async () => {
  FakeWebSocket.instances = [];
  const pair = await generateDeviceKey();
  const storage = createMemoryStorage();
  const fakeTimers = createFakeTimers();
  const docTarget = createEventTarget();
  const winTarget = createEventTarget();
  let nowMs = 1_700_000_000_000;
  const initialExpires = 1_700_000_900;
  const renewedExpires = 1_700_001_800;

  storage.setItem(
    SESSION_STORAGE_KEY,
    JSON.stringify({
      session: "sess-1",
      access_token: "tok-old",
      expires: initialExpires,
      grant_end: 1_700_086_400,
    }),
  );

  let renewCalls = 0;
  const statuses = [];
  const events = [];

  const transport = new ConnectTransport({
    location: {
      origin: "https://box.example.com",
      pathname: "/",
      search: "",
      href: "https://box.example.com/",
      replace: () => {
        throw new Error("should not redirect");
      },
    },
    storage,
    cryptoImpl: /** @type {Crypto} */ (/** @type {unknown} */ (webcrypto)),
    loadDeviceKey: async () => pair,
    WebSocketImpl: /** @type {typeof WebSocket} */ (/** @type {unknown} */ (FakeWebSocket)),
    documentImpl: /** @type {any} */ ({
      visibilityState: "visible",
      addEventListener: docTarget.addEventListener,
      removeEventListener: docTarget.removeEventListener,
      createElement: () => ({ setAttribute() {}, textContent: "" }),
    }),
    windowImpl: /** @type {any} */ (winTarget),
    navigatorImpl: { onLine: true },
    now: () => nowMs,
    setTimer: fakeTimers.setTimer,
    clearTimer: fakeTimers.clearTimer,
    setIntervalImpl: fakeTimers.setIntervalImpl,
    clearIntervalImpl: fakeTimers.clearIntervalImpl,
    fetchImpl: async (input, init) => {
      if (input === "/auth/ws-ticket") {
        return createJsonResponse(200, { ticket: "ws-tkt-1" });
      }
      if (input === "/api/connect/renew") {
        renewCalls += 1;
        const headers = /** @type {Record<string, string>} */ (init?.headers ?? {});
        await verifyDpopProof(headers.DPoP, "https://box.example.com/api/connect/renew");
        return createJsonResponse(200, {
          access_token: "tok-refreshed",
          expires: renewedExpires,
          grant_end: 1_700_086_400,
        });
      }
      throw new Error(`Unexpected fetch: ${String(input)}`);
    },
  });

  const cleanup = transport.subscribe(
    () => events.push("event"),
    (s) => statuses.push(s),
  );

  const expectedDelay = initialExpires * 1000 - nowMs - RENEW_LEAD_MS;
  assert.equal(expectedDelay, 780_000);
  const renewEntry = [...fakeTimers.timers.entries()].find(([, t]) => !t.interval && t.ms === expectedDelay);
  assert.ok(renewEntry, "proactive renew timer should be scheduled 120s before expires");

  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(FakeWebSocket.instances.length, 1);
  assert.equal(FakeWebSocket.instances[0].url, "wss://box.example.com/ws?ticket=ws-tkt-1");
  FakeWebSocket.instances[0].open();
  assert.equal(statuses.at(-1)?.routeLabel, "Connect");
  assert.equal(statuses.at(-1)?.phase, "connected");

  nowMs += expectedDelay;
  fakeTimers.timers.delete(renewEntry[0]);
  renewEntry[1].fn();
  await new Promise((resolve) => setTimeout(resolve, 20));

  assert.equal(renewCalls, 1);
  const updated = JSON.parse(storage.getItem(SESSION_STORAGE_KEY) ?? "null");
  assert.equal(updated.session, "sess-1");
  assert.equal(updated.access_token, "tok-refreshed");
  assert.equal(updated.expires, renewedExpires);

  const nextDelay = renewedExpires * 1000 - nowMs - RENEW_LEAD_MS;
  const nextEntry = [...fakeTimers.timers.entries()].find(([, t]) => !t.interval && t.ms === nextDelay);
  assert.ok(nextEntry, "next proactive renew timer should be scheduled after renewal");

  cleanup();
  assert.equal(FakeWebSocket.instances[0].closed, true);
  assert.equal(fakeTimers.timers.size, 0);
});

test("transient 503 during background renew keeps healthy WebSocket alive and schedules retry", async () => {
  FakeWebSocket.instances = [];
  const pair = await generateDeviceKey();
  const storage = createMemoryStorage();
  const fakeTimers = createFakeTimers();
  const redirects = [];

  const transport = new ConnectTransport({
    location: {
      origin: "https://box.example.com",
      pathname: "/",
      search: "",
      href: "https://box.example.com/",
      replace: (url) => redirects.push(url),
    },
    storage,
    cryptoImpl: /** @type {Crypto} */ (/** @type {unknown} */ (webcrypto)),
    loadDeviceKey: async () => pair,
    WebSocketImpl: /** @type {typeof WebSocket} */ (/** @type {unknown} */ (FakeWebSocket)),
    documentImpl: /** @type {any} */ ({
      visibilityState: "visible",
      addEventListener() {},
      removeEventListener() {},
      createElement: () => ({ setAttribute() {}, textContent: "" }),
    }),
    windowImpl: /** @type {any} */ ({ addEventListener() {}, removeEventListener() {} }),
    setTimer: fakeTimers.setTimer,
    clearTimer: fakeTimers.clearTimer,
    setIntervalImpl: fakeTimers.setIntervalImpl,
    clearIntervalImpl: fakeTimers.clearIntervalImpl,
    fetchImpl: async (input) => {
      if (input === "/auth/ws-ticket") return createJsonResponse(200, { ticket: "ws-tkt-2" });
      if (input === "/api/connect/renew") return createJsonResponse(503, { error: "relay_unavailable" });
      throw new Error(`Unexpected fetch: ${String(input)}`);
    },
  });

  const cleanup = transport.subscribe(
    () => {},
    () => {},
  );
  const fallbackEntry = [...fakeTimers.timers.entries()].find(
    ([, t]) => !t.interval && t.ms === FALLBACK_RENEW_MS,
  );
  assert.ok(fallbackEntry, "missing sessionStorage expires should fall back to 12 minute renew timer");

  await new Promise((resolve) => setTimeout(resolve, 0));
  FakeWebSocket.instances[0].open();

  const ok = await transport.renew();
  assert.equal(ok, false);
  assert.equal(FakeWebSocket.instances[0].closed, false, "healthy WebSocket must stay open on 503");
  assert.equal(redirects.length, 0);
  assert.equal(transport.authState(), "ready");

  cleanup();
});

test("signOut calls POST /api/connect/logout, clears sessionStorage, and redirects to /connect", async () => {
  const storage = createMemoryStorage();
  storage.setItem(SESSION_STORAGE_KEY, JSON.stringify({ access_token: "tok", expires: 123 }));
  const redirects = [];
  let logoutCalls = 0;

  const transport = new ConnectTransport({
    location: {
      origin: "https://box.example.com",
      pathname: "/rooms/demo",
      search: "",
      href: "https://box.example.com/rooms/demo",
      replace: (url) => redirects.push(url),
    },
    storage,
    cryptoImpl: /** @type {Crypto} */ (/** @type {unknown} */ (webcrypto)),
    fetchImpl: async (input, init) => {
      assert.equal(input, "/api/connect/logout");
      assert.equal(init?.method, "POST");
      assert.equal(init?.credentials, "same-origin");
      logoutCalls += 1;
      return createJsonResponse(200, { ok: true });
    },
  });

  await transport.signOut();
  assert.equal(logoutCalls, 1);
  assert.equal(storage.getItem(SESSION_STORAGE_KEY), null);
  assert.equal(transport.authState(), "unauthenticated");
  assert.deepEqual(redirects, ["/connect"]);
});

test("assetUrl matches DirectTransport web/ path resolution", () => {
  const transport = new ConnectTransport({
    location: {
      origin: "https://box.example.com",
      pathname: "/",
      search: "",
      href: "https://box.example.com/",
      replace() {},
    },
    storage: createMemoryStorage(),
    cryptoImpl: /** @type {Crypto} */ (/** @type {unknown} */ (webcrypto)),
  });
  assert.equal(
    transport.assetUrl("assets/nacho-logo.png"),
    "https://box.example.com/web/assets/nacho-logo.png",
  );
  assert.equal(
    transport.assetUrl("/assets/nacho-spinner.webp"),
    "https://box.example.com/web/assets/nacho-spinner.webp",
  );
});

test("loadPinFromIdb reads ['origin', origin] key and subscribe awaits pin before initial checkRoute", async () => {
  FakeWebSocket.instances = [];
  const edPair = await webcrypto.subtle.generateKey("Ed25519", true, ["sign", "verify"]);
  const rawPub = new Uint8Array(await webcrypto.subtle.exportKey("raw", edPair.publicKey));
  const pin = { machine: "mach_pin", key: base64UrlEncode(rawPub) };

  /** @type {unknown[]} */
  const requestedKeys = [];
  const fakeIdb = {
    open() {
      /** @type {any} */
      const openReq = {
        result: {
          objectStoreNames: { contains: () => true },
          transaction() {
            /** @type {any} */
            const tx = {
              objectStore() {
                return {
                  get(key) {
                    requestedKeys.push(key);
                    const hit = Array.isArray(key) && key[0] === "origin" && key[1] === "https://box.example.com";
                    const req = { result: hit ? pin : undefined };
                    queueMicrotask(() => tx.oncomplete?.());
                    return req;
                  },
                };
              },
              oncomplete: null,
              onerror: null,
              onabort: null,
            };
            return tx;
          },
          close() {},
        },
        onupgradeneeded: null,
        onsuccess: null,
        onerror: null,
      };
      queueMicrotask(() => openReq.onsuccess?.());
      return openReq;
    },
  };

  const loaded = await loadPinFromIdb("https://box.example.com", /** @type {any} */ (fakeIdb));
  assert.deepEqual(loaded, pin);
  assert.deepEqual(requestedKeys[0], ["origin", "https://box.example.com"]);

  const fakeTimers = createFakeTimers();
  let helloChecked = false;
  const transport = new ConnectTransport({
    location: {
      origin: "https://box.example.com",
      pathname: "/",
      search: "",
      href: "https://box.example.com/",
      replace: () => {
        throw new Error("should not redirect");
      },
    },
    storage: createMemoryStorage(),
    routeStorage: createMemoryStorage(),
    cryptoImpl: /** @type {Crypto} */ (/** @type {unknown} */ (webcrypto)),
    WebSocketImpl: /** @type {typeof WebSocket} */ (/** @type {unknown} */ (FakeWebSocket)),
    loadMachinePin: async () => {
      await new Promise((resolve) => setTimeout(resolve, 15));
      return pin;
    },
    setTimer: fakeTimers.setTimer,
    clearTimer: fakeTimers.clearTimer,
    setIntervalImpl: fakeTimers.setIntervalImpl,
    clearIntervalImpl: fakeTimers.clearIntervalImpl,
    fetchImpl: async (input) => {
      const url = String(input);
      if (url.includes("/connect/v1/hello")) {
        helloChecked = true;
        const parsed = new URL(url);
        const nonce = parsed.searchParams.get("nonce") ?? "";
        const msg = new TextEncoder().encode(`dyna-connect-hello.v1\n${pin.machine}\n${parsed.origin}\n${nonce}`);
        const sig = new Uint8Array(await webcrypto.subtle.sign("Ed25519", edPair.privateKey, msg));
        return createJsonResponse(200, {
          machine: pin.machine,
          origin: parsed.origin,
          nonce,
          sig: base64UrlEncode(sig),
          relay: "https://connect.residentlabs.dev",
          key: pin.key,
        });
      }
      if (url === "/auth/ws-ticket") {
        assert.equal(helloChecked, true, "checkRoute must run with loaded pin before minting WS ticket");
        return createJsonResponse(200, { ticket: "ws-pin-tkt" });
      }
      return createJsonResponse(404, {});
    },
  });

  const cleanup = transport.subscribe(
    () => {},
    () => {},
  );
  await new Promise((resolve) => setTimeout(resolve, 40));
  assert.equal(helloChecked, true);
  assert.equal(FakeWebSocket.instances.length, 1);
  cleanup();
});

test("candidate-route preflight 401 keeps active relay socket alive and does not redirect", async () => {
  FakeWebSocket.instances = [];
  const fakeTimers = createFakeTimers();
  const redirects = [];
  let candidateTicketCalls = 0;

  const transport = new ConnectTransport({
    location: {
      origin: "https://m-1.residentlabs.dev",
      pathname: "/",
      search: "",
      href: "https://m-1.residentlabs.dev/",
      replace: (url) => redirects.push(url),
    },
    storage: createMemoryStorage(),
    routeStorage: createMemoryStorage(),
    cryptoImpl: /** @type {Crypto} */ (/** @type {unknown} */ (webcrypto)),
    WebSocketImpl: /** @type {typeof WebSocket} */ (/** @type {unknown} */ (FakeWebSocket)),
    loadMachinePin: async () => null,
    setTimer: fakeTimers.setTimer,
    clearTimer: fakeTimers.clearTimer,
    setIntervalImpl: fakeTimers.setIntervalImpl,
    clearIntervalImpl: fakeTimers.clearIntervalImpl,
    fetchImpl: async (input) => {
      const url = String(input);
      if (url === "/auth/ws-ticket") {
        return createJsonResponse(200, { ticket: "ws-relay-tkt" });
      }
      if (url === "/api/connect/routes") {
        return createJsonResponse(200, {
          routes: [
            { kind: "tailnet", httpBaseUrl: "https://box.tail.ts.net", network: "tailscale" },
            { kind: "relay", httpBaseUrl: "https://m-1.residentlabs.dev" },
          ],
        });
      }
      if (url === "https://box.tail.ts.net/auth/ws-ticket") {
        candidateTicketCalls += 1;
        return createJsonResponse(401, { error: "unauthorized" });
      }
      throw new Error(`Unexpected fetch: ${url}`);
    },
  });

  const cleanup = transport.subscribe(
    () => {},
    () => {},
  );
  await new Promise((resolve) => setTimeout(resolve, 10));
  assert.equal(FakeWebSocket.instances.length, 1);
  FakeWebSocket.instances[0].open();
  await new Promise((resolve) => setTimeout(resolve, 25));

  assert.equal(candidateTicketCalls, 1, "preflight must probe candidate Tailscale route");
  assert.equal(FakeWebSocket.instances[0].closed, false, "active relay socket must stay open");
  assert.equal(redirects.length, 0, "candidate 401 must not redirect to /connect");
  assert.equal(transport.authState(), "ready");

  cleanup();
});

test("fetchFile forwards authenticated GET and optional Range header", async () => {
  /** @type {Array<{ input: unknown, init: RequestInit | undefined }>} */
  const calls = [];
  const transport = new ConnectTransport({
    location: {
      origin: "https://box.example.com",
      pathname: "/",
      search: "",
      href: "https://box.example.com/",
      replace() {},
    },
    storage: createMemoryStorage(),
    cryptoImpl: /** @type {Crypto} */ (/** @type {unknown} */ (webcrypto)),
    fetchImpl: async (input, init) => {
      calls.push({ input, init });
      return new Response("hello", { status: 206, headers: { "content-type": "text/plain" } });
    },
  });

  const res = await transport.fetchFile("/files/att_123", {
    headers: { Range: "bytes=0-4" },
  });
  assert.equal(res.status, 206);
  assert.equal(await res.text(), "hello");
  assert.equal(calls.length, 1);
  assert.equal(calls[0].input, "/files/att_123");
  assert.equal(calls[0].init?.method, "GET");
  assert.equal(calls[0].init?.credentials, "same-origin");
  assert.equal(
    /** @type {Record<string, string>} */ (calls[0].init?.headers)?.Range,
    "bytes=0-4",
  );
});

test("fetchFile rejects non-relative paths without calling fetch", async () => {
  let fetchCalls = 0;
  const transport = new ConnectTransport({
    location: {
      origin: "https://box.example.com",
      pathname: "/",
      search: "",
      href: "https://box.example.com/",
      replace() {},
    },
    storage: createMemoryStorage(),
    cryptoImpl: /** @type {Crypto} */ (/** @type {unknown} */ (webcrypto)),
    fetchImpl: async () => {
      fetchCalls += 1;
      return new Response("unexpected", { status: 200 });
    },
  });

  for (const badPath of [
    "https://evil.example/files/1",
    "//evil.example/files/1",
    "/\\evil.example/files/1",
    "files/1",
    "",
  ]) {
    await assert.rejects(
      () => transport.fetchFile(badPath),
      (err) => err instanceof TransportError && err.status === 400,
    );
  }
  assert.equal(fetchCalls, 0);
});

test("uploadFile posts raw file with encoded X-File-Name, X-Scope-Id, and Content-Type", async () => {
  /** @type {Array<{ input: unknown, init: RequestInit | undefined }>} */
  const calls = [];
  const transport = new ConnectTransport({
    location: {
      origin: "https://box.example.com",
      pathname: "/",
      search: "",
      href: "https://box.example.com/",
      replace() {},
    },
    storage: createMemoryStorage(),
    cryptoImpl: /** @type {Crypto} */ (/** @type {unknown} */ (webcrypto)),
    fetchImpl: async (input, init) => {
      calls.push({ input, init });
      return createJsonResponse(200, {
        id: "att_abc",
        name: "my report (1).pdf",
        mime_type: "application/octet-stream",
        size_bytes: 5,
      });
    },
  });

  const blob = Object.assign(new Blob(["12345"]), { name: "my report (1).pdf" });
  const ref = await transport.uploadFile(blob, "room_42");
  assert.equal(ref.id, "att_abc");
  assert.equal(calls.length, 1);
  assert.equal(calls[0].input, "/files");
  assert.equal(calls[0].init?.method, "POST");
  assert.equal(calls[0].init?.credentials, "same-origin");
  const headers = /** @type {Record<string, string>} */ (calls[0].init?.headers);
  assert.equal(headers["X-File-Name"], "my%20report%20(1).pdf");
  assert.equal(headers["X-Scope-Id"], "room_42");
  assert.equal(headers["Content-Type"], "application/octet-stream");
  assert.equal(calls[0].init?.body, blob);
});

test("a socket reopen fetches a fresh snapshot without a server frame", async (t) => {
  FakeWebSocket.instances = [];
  const pair = await generateDeviceKey();
  const storage = createMemoryStorage();
  const fakeTimers = createFakeTimers();
  const posts = ["p1", "p2"];
  const snapshots = [];
  let pending = Promise.resolve();

  const transport = new ConnectTransport({
    location: {
      origin: "https://box.example.com",
      pathname: "/",
      search: "",
      href: "https://box.example.com/",
      replace: () => {
        throw new Error("should not redirect");
      },
    },
    storage,
    cryptoImpl: /** @type {Crypto} */ (/** @type {unknown} */ (webcrypto)),
    loadDeviceKey: async () => pair,
    WebSocketImpl: /** @type {typeof WebSocket} */ (/** @type {unknown} */ (FakeWebSocket)),
    documentImpl: /** @type {any} */ ({
      visibilityState: "visible",
      addEventListener() {},
      removeEventListener() {},
      createElement: () => ({ setAttribute() {}, textContent: "" }),
    }),
    windowImpl: /** @type {any} */ ({ addEventListener() {}, removeEventListener() {} }),
    navigatorImpl: { onLine: true },
    setTimer: fakeTimers.setTimer,
    clearTimer: fakeTimers.clearTimer,
    setIntervalImpl: fakeTimers.setIntervalImpl,
    clearIntervalImpl: fakeTimers.clearIntervalImpl,
    fetchImpl: async (input) => {
      if (input === "/auth/ws-ticket") return createJsonResponse(200, { ticket: "ws-tkt" });
      if (input === "/ui") return createJsonResponse(200, { feed: [...posts] });
      return createJsonResponse(404, {});
    },
  });

  const cleanup = transport.subscribe(
    () => {
      pending = pending.then(async () => {
        snapshots.push((await transport.fetchSnapshot()).feed);
      });
    },
    () => {},
  );

  t.after(cleanup);

  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(FakeWebSocket.instances.length, 1);
  FakeWebSocket.instances[0].open();
  await pending;
  assert.deepEqual(snapshots, [["p1", "p2"]]);

  const timersBeforeClose = new Set(fakeTimers.timers.keys());
  FakeWebSocket.instances[0].close();
  posts.push("p3-during-disconnect", "p4-during-disconnect");
  const registered = [...fakeTimers.timers.entries()].filter(([id]) => !timersBeforeClose.has(id));
  assert.equal(registered.length, 1, "closing the socket registers exactly one new timer");
  const [retryId, retry] = registered[0];
  assert.equal(retry.interval, false);
  fakeTimers.timers.delete(retryId);
  retry.fn();
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(FakeWebSocket.instances.length, 2);
  assert.equal(snapshots.length, 1, "no refresh before the new socket opens");

  FakeWebSocket.instances[1].open();
  await pending;
  assert.equal(snapshots.length, 2);
  assert.deepEqual(snapshots[1], ["p1", "p2", "p3-during-disconnect", "p4-during-disconnect"]);
});
