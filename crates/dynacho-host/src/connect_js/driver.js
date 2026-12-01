import { routeKeepsItsHost, sendsTokenInClear, usableRoutes } from "./routes.js";

/**
 * @typedef {import("./routes.js").ConnectRoute} ConnectRoute
 *
 * @typedef {{ machine: string, key: string, relay?: string }} MachinePin
 *
 * @typedef {{
 *   status: "ok" | "unchecked" | "silent" | "failed" | "blocked",
 *   cached?: boolean,
 *   reason?: string,
 *   hello?: unknown,
 * }} RouteCheckResult
 *
 * @typedef {{
 *   ok: boolean,
 *   route?: ConnectRoute,
 *   ticket?: string,
 *   socket?: WebSocket,
 *   kind?: "transient" | "blocked" | "refused" | "silent" | "failed" | "unusable",
 *   reason?: string,
 *   refusedRouteIds?: string[],
 *   routeErrors?: Record<string, string>,
 * }} ConnectOverRoutesResult
 *
 * @typedef {{
 *   fetchImpl?: typeof fetch,
 *   cryptoImpl?: Crypto,
 *   now?: () => number,
 *   setTimer?: (fn: () => void, ms: number) => unknown,
 *   clearTimer?: (handle: unknown) => void,
 *   headStartMs?: number,
 *   checkTimeoutMs?: number,
 *   directVerifyTimeoutMs?: number,
 *   cacheTtlMs?: number,
 * }} RouteDriverOptions
 */

export const ROUTE_CHECK_TIMEOUT_MS = 2_500;
export const ROUTE_CHECK_HEAD_START_MS = 500;
export const VERIFIED_CACHE_TTL_MS = 5_000;
export const DIRECT_VERIFY_TIMEOUT_MS = 3_000;

const textEncoder = new TextEncoder();

/**
 * @param {ArrayBuffer | Uint8Array} bytes
 * @returns {string}
 */
export function base64UrlEncode(bytes) {
  const input = bytes instanceof ArrayBuffer ? new Uint8Array(bytes) : bytes;
  let binary = "";
  for (let i = 0; i < input.length; i += 1) {
    binary += String.fromCharCode(input[i]);
  }
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

/**
 * @param {string} value
 * @returns {Uint8Array}
 */
export function base64UrlDecode(value) {
  const normalized = value.replace(/-/g, "+").replace(/_/g, "/");
  const padded = normalized + "=".repeat((4 - (normalized.length % 4)) % 4);
  return Uint8Array.from(atob(padded), (ch) => ch.charCodeAt(0));
}

/**
 * @param {Crypto} cryptoImpl
 * @param {Record<string, unknown>} hello
 * @param {MachinePin} pin
 * @param {string} expectedOrigin
 * @param {string} expectedNonce
 * @returns {Promise<{ ok: boolean, reason?: string }>}
 */
export async function verifyHelloSignature(cryptoImpl, hello, pin, expectedOrigin, expectedNonce) {
  if (!hello || typeof hello !== "object") {
    return { ok: false, reason: "invalid_hello" };
  }
  const machine = typeof hello.machine === "string" ? hello.machine : "";
  const origin = typeof hello.origin === "string" ? hello.origin : "";
  const nonce = typeof hello.nonce === "string" ? hello.nonce : "";
  const sig = typeof hello.sig === "string" ? hello.sig : "";
  if (machine !== pin.machine) {
    return { ok: false, reason: "pin_mismatch" };
  }
  if (nonce !== expectedNonce) {
    return { ok: false, reason: "nonce_mismatch" };
  }
  if (origin.replace(/\/+$/, "") !== expectedOrigin.replace(/\/+$/, "")) {
    return { ok: false, reason: "origin_mismatch" };
  }
  try {
    const pubBytes = base64UrlDecode(pin.key);
    const sigBytes = base64UrlDecode(sig);
    const pubKey = await cryptoImpl.subtle.importKey(
      "raw",
      pubBytes,
      { name: "Ed25519" },
      false,
      ["verify"],
    );
    const message = textEncoder.encode(`dyna-connect-hello.v1\n${machine}\n${origin}\n${nonce}`);
    const valid = await cryptoImpl.subtle.verify("Ed25519", pubKey, sigBytes, message);
    return valid ? { ok: true } : { ok: false, reason: "pin_mismatch" };
  } catch {
    return { ok: false, reason: "pin_mismatch" };
  }
}

/**
 * @param {RouteDriverOptions} [options]
 */
export function createRouteDriver(options = {}) {
  const fetchImpl = options.fetchImpl ?? ((input, init) => globalThis.fetch(input, init));
  const cryptoImpl = options.cryptoImpl ?? globalThis.crypto;
  const now = options.now ?? (() => Date.now());
  const setTimer = options.setTimer ?? ((fn, ms) => setTimeout(fn, ms));
  const clearTimer =
    options.clearTimer ?? ((h) => clearTimeout(/** @type {ReturnType<typeof setTimeout>} */ (h)));
  const headStartMs = options.headStartMs ?? ROUTE_CHECK_HEAD_START_MS;
  const defaultCheckTimeoutMs = options.checkTimeoutMs ?? ROUTE_CHECK_TIMEOUT_MS;
  const directVerifyTimeoutMs = options.directVerifyTimeoutMs ?? DIRECT_VERIFY_TIMEOUT_MS;
  const cacheTtlMs = options.cacheTtlMs ?? VERIFIED_CACHE_TTL_MS;

  /** @type {Map<string, number>} */
  const verifiedCache = new Map();

  /**
   * @param {ConnectRoute} route
   * @param {MachinePin | null | undefined} pin
   * @param {{ timeoutMs?: number, bypassCache?: boolean }} [opts]
   * @returns {Promise<RouteCheckResult>}
   */
  async function checkRoute(route, pin, opts = {}) {
    if (!pin || !pin.key || !pin.machine) {
      return { status: "unchecked" };
    }
    const keepsHost = routeKeepsItsHost(route);
    if (keepsHost && !opts.bypassCache) {
      const cachedAt = verifiedCache.get(route.origin);
      if (cachedAt !== undefined && now() - cachedAt < cacheTtlMs) {
        return { status: "ok", cached: true };
      }
    }
    const timeoutMs =
      opts.timeoutMs ??
      (route.kind === "lan" || route.kind === "loopback"
        ? directVerifyTimeoutMs
        : defaultCheckTimeoutMs);
    const nonce = base64UrlEncode(cryptoImpl.getRandomValues(new Uint8Array(16)));
    const url = `${route.origin}/connect/v1/hello?nonce=${encodeURIComponent(nonce)}`;
    const controller = typeof AbortController !== "undefined" ? new AbortController() : null;
    let timedOut = false;
    /** @type {unknown} */
    let timer = null;
    const timeoutPromise = new Promise((resolve) => {
      timer = setTimer(() => {
        timedOut = true;
        controller?.abort();
        resolve(/** @type {RouteCheckResult} */ ({ status: "silent", reason: "timeout" }));
      }, timeoutMs);
    });
    const fetchPromise = (async () => {
      try {
        const resp = await fetchImpl(url, {
          method: "GET",
          cache: "no-store",
          credentials: "omit",
          signal: controller?.signal,
        });
        if (!resp.ok) {
          return /** @type {RouteCheckResult} */ ({
            status: "failed",
            reason: `http_${resp.status}`,
          });
        }
        const hello = /** @type {Record<string, unknown>} */ (await resp.json());
        const verified = await verifyHelloSignature(cryptoImpl, hello, pin, route.origin, nonce);
        if (!verified.ok) {
          return /** @type {RouteCheckResult} */ ({
            status: verified.reason === "pin_mismatch" ? "blocked" : "failed",
            reason: verified.reason,
          });
        }
        if (keepsHost) {
          verifiedCache.set(route.origin, now());
        }
        return /** @type {RouteCheckResult} */ ({ status: "ok", hello });
      } catch (err) {
        if (timedOut) return /** @type {RouteCheckResult} */ ({ status: "silent", reason: "timeout" });
        const msg = err instanceof Error ? err.message : "network_error";
        return /** @type {RouteCheckResult} */ ({ status: "failed", reason: msg });
      }
    })();
    try {
      return /** @type {RouteCheckResult} */ (await Promise.race([fetchPromise, timeoutPromise]));
    } finally {
      if (timer !== null) clearTimer(timer);
    }
  }

  /**
   * @param {ConnectRoute} route
   * @param {{
   *   pin?: MachinePin | null,
   *   issuedOverSecure?: boolean,
   *   mintTicket: (route: ConnectRoute) => Promise<{ ok: boolean, ticket?: string, refused?: boolean, reason?: string }>,
   * }} opts
   * @returns {Promise<ConnectOverRoutesResult>}
   */
  async function preflight(route, opts) {
    if (sendsTokenInClear(route, opts.issuedOverSecure ?? true)) {
      return { ok: false, kind: "unusable", reason: "sends_token_in_clear" };
    }
    const checked = await checkRoute(route, opts.pin, { timeoutMs: defaultCheckTimeoutMs });
    if (checked.status === "silent") {
      return { ok: false, kind: "silent", reason: checked.reason ?? "timeout" };
    }
    if (checked.status === "blocked") {
      return { ok: false, kind: "blocked", reason: checked.reason ?? "pin_mismatch" };
    }
    if (checked.status === "failed") {
      return { ok: false, kind: "failed", reason: checked.reason ?? "hello_failed" };
    }
    const ticketRes = await opts.mintTicket(route);
    if (!ticketRes.ok || !ticketRes.ticket) {
      return {
        ok: false,
        kind: ticketRes.refused ? "refused" : "failed",
        reason: ticketRes.reason ?? "ticket_failed",
      };
    }
    return { ok: true, route, ticket: ticketRes.ticket };
  }

  /**
   * @param {ConnectRoute[]} routes
   * @param {{
   *   pin?: MachinePin | null,
   *   issuedOverSecure?: boolean,
   *   allowInsecure?: boolean,
   *   attempt: (route: ConnectRoute) => Promise<{ ok: boolean, socket?: WebSocket, refused?: boolean, blocked?: boolean, reason?: string }>,
   * }} opts
   * @returns {Promise<ConnectOverRoutesResult>}
   */
  async function connectOverRoutes(routes, opts) {
    const usable = usableRoutes(routes, {
      issuedOverSecure: opts.issuedOverSecure ?? true,
      allowInsecure: opts.allowInsecure ?? false,
    });
    if (usable.length === 0) {
      return {
        ok: false,
        kind: "blocked",
        reason: "no_usable_routes",
        refusedRouteIds: [],
        routeErrors: {},
      };
    }
    /** @type {string[]} */
    const refusedRouteIds = [];
    /** @type {Record<string, string>} */
    const routeErrors = {};
    /** @type {string | null} */
    let blockedReason = null;
    /** @type {string | null} */
    let firstTransient = null;

    /** @param {ConnectRoute} route */
    const tryAttempt = async (route) => {
      const res = await opts.attempt(route);
      if (res.ok) return { ok: true, route, socket: res.socket };
      if (res.refused) refusedRouteIds.push(route.id);
      if (res.blocked) blockedReason = blockedReason ?? res.reason ?? "blocked";
      else firstTransient = firstTransient ?? res.reason ?? "connect_failed";
      routeErrors[route.id] = res.reason ?? "connect_failed";
      return null;
    };

    if (usable.length === 1) {
      const only = usable[0];
      const checked = await checkRoute(only, opts.pin);
      if (checked.status === "blocked") {
        routeErrors[only.id] = checked.reason ?? "pin_mismatch";
        return {
          ok: false,
          kind: "blocked",
          reason: checked.reason ?? "pin_mismatch",
          refusedRouteIds,
          routeErrors,
        };
      }
      if (checked.status === "ok" || checked.status === "unchecked") {
        const hit = await tryAttempt(only);
        if (hit) return { ...hit, refusedRouteIds, routeErrors };
      } else {
        firstTransient = checked.reason ?? "hello_failed";
        routeErrors[only.id] = firstTransient;
      }
      return {
        ok: false,
        kind: firstTransient ? "transient" : "blocked",
        reason: firstTransient ?? blockedReason ?? "connect_failed",
        refusedRouteIds,
        routeErrors,
      };
    }

    const checks = usable.map((route) => ({
      route,
      promise: checkRoute(route, opts.pin),
    }));

    /** @type {unknown} */
    let headTimer = null;
    const headStartSentinel = Symbol("headStart");
    const headStartPromise = new Promise((resolve) => {
      headTimer = setTimer(() => resolve(headStartSentinel), headStartMs);
    });

    /** @type {Array<{ route: ConnectRoute, promise: Promise<RouteCheckResult> }>} */
    const silent = [];
    try {
      for (const entry of checks) {
        const raced = await Promise.race([entry.promise, headStartPromise]);
        if (raced === headStartSentinel) {
          silent.push(entry);
          continue;
        }
        const check = /** @type {RouteCheckResult} */ (raced);
        if (check.status === "ok" || check.status === "unchecked") {
          const hit = await tryAttempt(entry.route);
          if (hit) return { ...hit, refusedRouteIds, routeErrors };
        } else if (check.status === "blocked") {
          blockedReason = blockedReason ?? check.reason ?? "pin_mismatch";
          routeErrors[entry.route.id] = check.reason ?? "pin_mismatch";
        } else {
          firstTransient = firstTransient ?? check.reason ?? "hello_failed";
          routeErrors[entry.route.id] = check.reason ?? "hello_failed";
        }
      }
    } finally {
      if (headTimer !== null) clearTimer(headTimer);
    }

    /** @type {ConnectRoute[]} */
    const stillSilent = [];
    const pending = new Set(
      silent.map((entry) => {
        const wrapped = entry.promise.then((result) => ({ entry, result, wrapped }));
        return wrapped;
      }),
    );
    while (pending.size > 0) {
      const done = await Promise.race(pending);
      pending.delete(done.wrapped);
      const { entry, result } = done;
      if (result.status === "ok" || result.status === "unchecked") {
        const hit = await tryAttempt(entry.route);
        if (hit) return { ...hit, refusedRouteIds, routeErrors };
      } else if (result.status === "silent") {
        stillSilent.push(entry.route);
        routeErrors[entry.route.id] = "timeout";
      } else if (result.status === "blocked") {
        blockedReason = blockedReason ?? result.reason ?? "pin_mismatch";
        routeErrors[entry.route.id] = result.reason ?? "pin_mismatch";
      } else {
        firstTransient = firstTransient ?? result.reason ?? "hello_failed";
        routeErrors[entry.route.id] = result.reason ?? "hello_failed";
      }
    }

    if (!firstTransient && !blockedReason) {
      for (const route of stillSilent) {
        const hit = await tryAttempt(route);
        if (hit) return { ...hit, refusedRouteIds, routeErrors };
      }
    }

    return {
      ok: false,
      kind: firstTransient ? "transient" : "blocked",
      reason: firstTransient ?? blockedReason ?? "connect_failed",
      refusedRouteIds,
      routeErrors,
    };
  }

  return {
    checkRoute,
    preflight,
    connectOverRoutes,
    clearCache() {
      verifiedCache.clear();
    },
  };
}
