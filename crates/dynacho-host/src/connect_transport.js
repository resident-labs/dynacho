import { base64UrlEncode, createRouteDriver } from "./connect_js/driver.js";
import {
  createRouteFromOrigin,
  loadRouteCatalog,
  saveRouteCatalog,
} from "./connect_js/routes.js";
import { EnvironmentSupervisor } from "./connect_js/supervisor.js";
import { createDiagnosisModal, renderDiagnosisPanel } from "./connect_js/diagnosis_view.js";

/**
 * @typedef {import("./connect_js/diagnosis.js").Diagnosis} Diagnosis
 * @typedef {import("./connect_js/driver.js").MachinePin} MachinePin
 * @typedef {import("./connect_js/routes.js").ConnectRoute} ConnectRoute
 * @typedef {import("./connect_js/routes.js").ReportedEndpointLike} ReportedEndpointLike
 *
 * @typedef {{
 *   routeLabel?: string,
 *   phase: "connecting" | "connected" | "backoff" | "offline" | "blocked",
 *   detail?: string,
 *   retry?: () => void
 * }} RouteStatus
 *
 * @typedef {"ready" | "unauthenticated" | "approval-pending" | "blocked"} AuthState
 *
 * @typedef {{
 *   root?: unknown,
 *   surfaces?: unknown[],
 *   theme?: unknown,
 *   layout?: unknown,
 *   keybindings?: unknown[],
 * }} UiSnapshot
 *
 * @typedef {{
 *   surface_id: string,
 *   plugin_id: string,
 *   service: string,
 *   action_id: string,
 *   payload: unknown,
 * }} UiActionReq
 *
 * @typedef {{ ok: boolean, message?: string | null, data?: unknown }} UiActionRes
 *
 * @typedef {{
 *   id: string,
 *   name: string,
 *   mime_type: string,
 *   size_bytes: number,
 * }} AttachmentRef
 *
 * @typedef {Object} HostTransport
 * @property {() => Promise<UiSnapshot>} fetchSnapshot
 * @property {(req: UiActionReq) => Promise<UiActionRes>} dispatchAction
 * @property {(path: string, init?: RequestInit) => Promise<Response>} fetchFile
 * @property {(file: File | Blob & { name: string, type?: string }, scopeId: string) => Promise<AttachmentRef>} uploadFile
 * @property {(onEvent: () => void, onStatus: (s: RouteStatus) => void) => () => void} subscribe
 * @property {(path: string) => string} assetUrl
 * @property {() => AuthState} authState
 * @property {(container: HTMLElement, state: AuthState) => void} renderAuthView
 * @property {() => Promise<void>} signOut
 *
 * @typedef {{
 *   origin: string,
 *   pathname: string,
 *   search: string,
 *   href: string,
 *   replace: (url: string) => void,
 * }} LocationLike
 *
 * @typedef {{
 *   visibilityState: string,
 *   addEventListener: (type: string, listener: EventListenerOrEventListenerObject) => void,
 *   removeEventListener: (type: string, listener: EventListenerOrEventListenerObject) => void,
 *   createElement: (tag: string) => HTMLElement,
 * }} DocumentLike
 *
 * @typedef {{
 *   addEventListener: (type: string, listener: EventListenerOrEventListenerObject) => void,
 *   removeEventListener: (type: string, listener: EventListenerOrEventListenerObject) => void,
 * }} WindowLike
 *
 * @typedef {{
 *   base?: URL,
 *   location?: LocationLike,
 *   storage?: Pick<Storage, "getItem" | "setItem" | "removeItem">,
 *   routeStorage?: Pick<Storage, "getItem" | "setItem" | "removeItem">,
 *   fetchImpl?: typeof fetch,
 *   WebSocketImpl?: typeof WebSocket,
 *   loadDeviceKey?: () => Promise<CryptoKeyPair | null>,
 *   loadMachinePin?: () => Promise<MachinePin | null>,
 *   cryptoImpl?: Crypto,
 *   documentImpl?: DocumentLike,
 *   windowImpl?: WindowLike,
 *   navigatorImpl?: { onLine?: boolean },
 *   now?: () => number,
 *   random?: () => number,
 *   setTimer?: (fn: () => void, ms: number) => unknown,
 *   clearTimer?: (handle: unknown) => void,
 *   setIntervalImpl?: (fn: () => void, ms: number) => unknown,
 *   clearIntervalImpl?: (handle: unknown) => void,
 * }} ConnectTransportOptions
 *
 * @typedef {{
 *   session?: string,
 *   access_token?: string,
 *   expires?: number,
 *   grant_end?: number,
 * }} StoredSession
 */

export const SESSION_STORAGE_KEY = "dyna-connect-session";
export const RECONNECT_STEPS_MS = [500, 1000, 2000, 5000];
export const POLL_INTERVAL_MS = 2000;
export const RENEW_LEAD_MS = 120_000;
export const MIN_RENEW_DELAY_MS = 5_000;
export const FALLBACK_RENEW_MS = 12 * 60 * 1000;
export const RENEW_RETRY_MS = 30_000;
const LONG_RESUME_THRESHOLD_MS = 60_000;
const IDB_NAME = "dyna-connect";
const IDB_VERSION = 1;
const IDB_KEY_STORE = "keys";
const IDB_PIN_STORE = "pins";
const IDB_DEVICE_KEY = "device";

const textEncoder = new TextEncoder();

export class TransportError extends Error {
  /**
   * @param {string} message
   * @param {number} status
   */
  constructor(message, status) {
    super(message);
    this.status = status;
  }
}

/**
 * @param {Crypto} cryptoImpl
 * @returns {string}
 */
function randomJti(cryptoImpl) {
  return base64UrlEncode(cryptoImpl.getRandomValues(new Uint8Array(16)));
}

/**
 * @param {unknown} value
 * @returns {value is string}
 */
export function isSafeReturnPath(value) {
  return (
    typeof value === "string" &&
    value.startsWith("/") &&
    !value.startsWith("//") &&
    !value.startsWith("/\\")
  );
}

/**
 * @param {unknown} raw
 * @returns {boolean}
 */
export function isUpdateFrame(raw) {
  if (typeof raw !== "string") return false;
  if (/"method"\s*:\s*"session\/update"/.test(raw)) return true;
  try {
    const parsed = /** @type {{ method?: unknown } | null} */ (JSON.parse(raw));
    return parsed !== null && typeof parsed === "object" && typeof parsed.method === "string";
  } catch {
    return false;
  }
}

/**
 * @param {unknown} raw
 * @returns {boolean}
 */
function isRoutesUpdatedFrame(raw) {
  if (typeof raw !== "string") return false;
  return raw.includes("connect.routes_updated");
}

/**
 * @param {number} failures
 * @returns {number}
 */
export function reconnectDelay(failures) {
  return RECONNECT_STEPS_MS[Math.min(Math.max(failures, 1), RECONNECT_STEPS_MS.length) - 1];
}

/**
 * @param {string} storeName
 * @param {IDBValidKey} key
 * @param {IDBFactory} [idb]
 * @returns {Promise<unknown>}
 */
function readIdbKey(storeName, key, idb = typeof indexedDB !== "undefined" ? indexedDB : undefined) {
  if (!idb) return Promise.resolve(null);
  return new Promise((resolve, reject) => {
    const open = idb.open(IDB_NAME, IDB_VERSION);
    open.onupgradeneeded = () => {
      const db = open.result;
      if (!db.objectStoreNames.contains(IDB_KEY_STORE)) db.createObjectStore(IDB_KEY_STORE);
      if (!db.objectStoreNames.contains(IDB_PIN_STORE)) db.createObjectStore(IDB_PIN_STORE);
    };
    open.onerror = () => reject(open.error);
    open.onsuccess = () => {
      const db = open.result;
      const tx = db.transaction(storeName, "readonly");
      const req = tx.objectStore(storeName).get(key);
      tx.oncomplete = () => {
        db.close();
        resolve(req.result ?? null);
      };
      tx.onerror = () => {
        db.close();
        reject(tx.error);
      };
      tx.onabort = () => {
        db.close();
        reject(tx.error);
      };
    };
  });
}

/** @returns {Promise<CryptoKeyPair | null>} */
function loadDeviceKeyFromIdb() {
  return /** @type {Promise<CryptoKeyPair | null>} */ (readIdbKey(IDB_KEY_STORE, IDB_DEVICE_KEY));
}

/**
 * @param {string} origin
 * @param {IDBFactory} [idb]
 * @returns {Promise<MachinePin | null>}
 */
export async function loadPinFromIdb(
  origin,
  idb = typeof indexedDB !== "undefined" ? indexedDB : undefined,
) {
  const byOrigin = await readIdbKey(IDB_PIN_STORE, ["origin", origin], idb);
  if (byOrigin) return /** @type {MachinePin} */ (byOrigin);
  const legacy = await readIdbKey(IDB_PIN_STORE, origin, idb);
  return /** @type {MachinePin | null} */ (legacy ?? null);
}

/**
 * @param {Crypto} cryptoImpl
 * @param {CryptoKeyPair} pair
 * @param {string} htm
 * @param {string} htu
 * @param {number} nowMs
 * @param {string | null} [accessToken]
 * @returns {Promise<string>}
 */
async function buildDpopProof(cryptoImpl, pair, htm, htu, nowMs, accessToken = null) {
  const exported = await cryptoImpl.subtle.exportKey("jwk", pair.publicKey);
  const jwk = { crv: exported.crv, kty: exported.kty, x: exported.x, y: exported.y };
  const encodeJson = (/** @type {unknown} */ value) =>
    base64UrlEncode(textEncoder.encode(JSON.stringify(value)));
  const head = encodeJson({ typ: "dpop+jwt", alg: "ES256", jwk });
  /** @type {Record<string, unknown>} */
  const claims = {
    htm,
    htu,
    iat: Math.floor(nowMs / 1000),
    jti: randomJti(cryptoImpl),
  };
  if (accessToken) {
    const hash = await cryptoImpl.subtle.digest("SHA-256", textEncoder.encode(accessToken));
    claims.ath = base64UrlEncode(hash);
  }
  const body = encodeJson(claims);
  const sig = await cryptoImpl.subtle.sign(
    { name: "ECDSA", hash: "SHA-256" },
    pair.privateKey,
    textEncoder.encode(`${head}.${body}`),
  );
  return `${head}.${body}.${base64UrlEncode(sig)}`;
}

/** @implements {HostTransport} */
export class ConnectTransport {
  /** @type {LocationLike} */
  #location;
  /** @type {URL} */
  #base;
  /** @type {Pick<Storage, "getItem" | "setItem" | "removeItem">} */
  #storage;
  /** @type {Pick<Storage, "getItem" | "setItem" | "removeItem"> | null} */
  #routeStorage;
  /** @type {typeof fetch} */
  #fetch;
  /** @type {typeof WebSocket} */
  #WebSocket;
  /** @type {() => Promise<CryptoKeyPair | null>} */
  #loadDeviceKey;
  /** @type {() => Promise<MachinePin | null>} */
  #loadMachinePin;
  /** @type {Crypto} */
  #crypto;
  /** @type {DocumentLike | null} */
  #document;
  /** @type {WindowLike | null} */
  #window;
  /** @type {{ onLine?: boolean } | null} */
  #navigator;
  /** @type {() => number} */
  #now;
  /** @type {() => number} */
  #random;
  /** @type {(fn: () => void, ms: number) => unknown} */
  #setTimer;
  /** @type {(handle: unknown) => void} */
  #clearTimer;
  /** @type {(fn: () => void, ms: number) => unknown} */
  #setInterval;
  /** @type {(handle: unknown) => void} */
  #clearInterval;
  /** @type {AuthState} */
  #auth = "ready";
  #redirected = false;
  /** @type {Promise<boolean> | null} */
  #renewPromise = null;
  /** @type {unknown} */
  #renewTimer = null;
  /** @type {(() => void) | null} */
  #onEvent = null;
  /** @type {((status: RouteStatus) => void) | null} */
  #onStatus = null;
  /** @type {Set<(diagnosis: Diagnosis) => void>} */
  #diagnosisListeners = new Set();
  /** @type {import("./connect_js/diagnosis_view.js").DiagnosisModal | null} */
  #diagnosisModal = null;
  #blockedViewFollowsDiagnosis = false;
  /** @type {EnvironmentSupervisor} */
  #supervisor;
  #active = false;
  #hiddenAt = 0;

  /** @param {ConnectTransportOptions} [options] */
  constructor(options = {}) {
    this.#location = options.location ?? window.location;
    this.#base = options.base ?? new URL(".", this.#location.href);
    this.#storage = options.storage ?? window.sessionStorage;
    this.#routeStorage =
      options.routeStorage ?? (typeof localStorage !== "undefined" ? localStorage : null);
    this.#fetch = options.fetchImpl ?? ((input, init) => globalThis.fetch(input, init));
    this.#WebSocket = options.WebSocketImpl ?? globalThis.WebSocket;
    this.#loadDeviceKey = options.loadDeviceKey ?? loadDeviceKeyFromIdb;
    this.#loadMachinePin = options.loadMachinePin ?? (() => loadPinFromIdb(this.#location.origin));
    this.#crypto = options.cryptoImpl ?? globalThis.crypto;
    this.#document = options.documentImpl ?? (typeof document !== "undefined" ? document : null);
    this.#window = options.windowImpl ?? (typeof window !== "undefined" ? window : null);
    this.#navigator = options.navigatorImpl ?? (typeof navigator !== "undefined" ? navigator : null);
    this.#now = options.now ?? (() => Date.now());
    this.#random = options.random ?? (() => Math.random());
    this.#setTimer = options.setTimer ?? ((fn, ms) => setTimeout(fn, ms));
    this.#clearTimer =
      options.clearTimer ?? ((handle) => clearTimeout(/** @type {ReturnType<typeof setTimeout>} */ (handle)));
    this.#setInterval = options.setIntervalImpl ?? ((fn, ms) => setInterval(fn, ms));
    this.#clearInterval =
      options.clearIntervalImpl ??
      ((handle) => clearInterval(/** @type {ReturnType<typeof setInterval>} */ (handle)));

    const initialRoutes = this.#initRoutes();
    const allowInsecure = this.#allowInsecure();
    const driver = createRouteDriver({
      fetchImpl: this.#fetch,
      cryptoImpl: this.#crypto,
      now: this.#now,
      setTimer: this.#setTimer,
      clearTimer: this.#clearTimer,
    });
    this.#supervisor = new EnvironmentSupervisor({
      routes: initialRoutes,
      allowInsecure,
      issuedOverSecure: !allowInsecure,
      driver,
      openSocket: (route, ticket) => this.#openRouteSocket(route, ticket),
      mintTicket: (route) => this.#mintTicketForRoute(route, true),
      isOnline: () => this.#navigator?.onLine !== false,
      now: this.#now,
      random: this.#random,
      setTimer: this.#setTimer,
      clearTimer: this.#clearTimer,
      setIntervalImpl: this.#setInterval,
      clearIntervalImpl: this.#clearInterval,
      onStatus: (status) => {
        if (this.#active && this.#auth === "ready") this.#onStatus?.(status);
      },
      onDiagnosis: (diag) => {
        for (const cb of this.#diagnosisListeners) cb(diag);
      },
      onConnected: () => {
        this.#onEvent?.();
        void this.#refreshRoutes().catch(() => {});
      },
      onFrame: (data) => {
        if (isRoutesUpdatedFrame(data)) {
          void this.#refreshRoutes().catch(() => {});
        }
        if (isUpdateFrame(data)) this.#onEvent?.();
      },
      onRoutesPersisted: (routes) => saveRouteCatalog(this.#routeStorage, routes),
    });
  }

  /** @returns {boolean} */
  #allowInsecure() {
    try {
      return new URL(this.#location.origin).protocol !== "https:";
    } catch {
      return false;
    }
  }

  /** @returns {ConnectRoute[]} */
  #initRoutes() {
    const saved = loadRouteCatalog(this.#routeStorage);
    const entry = createRouteFromOrigin(this.#location.origin, { treatPublicAsRelay: true });
    if (!entry) return saved;
    if (saved.some((r) => r.origin === entry.origin)) return saved;
    return [entry, ...saved];
  }

  /** @returns {string} */
  #activeOrigin() {
    return this.#supervisor.activeRoute()?.origin ?? this.#location.origin;
  }

  /** @returns {StoredSession | null} */
  #readSession() {
    const raw = this.#storage.getItem(SESSION_STORAGE_KEY);
    if (!raw) return null;
    try {
      const parsed = /** @type {StoredSession | null} */ (JSON.parse(raw));
      return parsed !== null && typeof parsed === "object" ? parsed : null;
    } catch {
      return null;
    }
  }

  /** @returns {string} */
  #connectRedirectUrl() {
    const candidate = `${this.#location.pathname || "/"}${this.#location.search || ""}`;
    const returnPath = isSafeReturnPath(candidate) ? candidate : "/";
    return `/connect?return=${encodeURIComponent(returnPath)}`;
  }

  #redirectToConnect() {
    if (this.#redirected) return;
    this.#redirected = true;
    this.#location.replace(this.#connectRedirectUrl());
  }

  #handleUnauthenticated() {
    this.#auth = "unauthenticated";
    this.#clearRenewTimer();
    this.#supervisor.stop();
    this.#redirectToConnect();
  }

  /**
   * @param {string} origin
   * @param {string} path
   * @param {RequestInit} [init]
   * @returns {Promise<Response>}
   */
  async #requestOnOrigin(origin, path, init = {}) {
    const sameOrigin = origin === this.#location.origin;
    const url = sameOrigin ? path : `${origin}${path}`;
    const headers = /** @type {Record<string, string>} */ ({ ...(init.headers ?? {}) });
    if (!sameOrigin) {
      const session = this.#readSession();
      const pair = await this.#loadDeviceKey().catch(() => null);
      if (session?.access_token && pair) {
        const method = String(init.method ?? "GET").toUpperCase();
        const proof = await buildDpopProof(
          this.#crypto,
          pair,
          method,
          `${origin}${path}`,
          this.#now(),
          session.access_token,
        );
        headers.Authorization = `DPoP ${session.access_token}`;
        headers.DPoP = proof;
      }
    }
    return this.#fetch(url, {
      ...init,
      headers,
      credentials: sameOrigin ? "same-origin" : "omit",
      cache: "no-store",
    });
  }

  /**
   * @param {string} path
   * @param {RequestInit} [init]
   * @param {{ origin?: string, redirectOn401?: boolean }} [opts]
   * @returns {Promise<Response>}
   */
  async #authedFetch(path, init = {}, opts = {}) {
    const origin = opts.origin ?? this.#activeOrigin();
    const redirectOn401 = opts.redirectOn401 ?? true;
    let response = await this.#requestOnOrigin(origin, path, init);
    if (response.status !== 401) return response;
    const body = /** @type {{ code?: unknown } | null} */ (
      await response.json().catch(() => null)
    );
    if (body !== null && typeof body === "object" && body.code === "renew") {
      const renewed = await this.renew();
      if (renewed) {
        response = await this.#requestOnOrigin(origin, path, init);
        if (response.status !== 401) return response;
      }
    }
    if (!redirectOn401) {
      return response;
    }
    this.#handleUnauthenticated();
    throw new TransportError("Authentication required.", 401);
  }

  /** @returns {Promise<boolean>} */
  renew() {
    if (this.#renewPromise !== null) return this.#renewPromise;
    this.#renewPromise = this.#doRenew().finally(() => {
      this.#renewPromise = null;
    });
    return this.#renewPromise;
  }

  /** @returns {Promise<boolean>} */
  async #doRenew() {
    const pair = await this.#loadDeviceKey().catch(() => null);
    if (!pair) return false;
    const origin = this.#activeOrigin();
    const sameOrigin = origin === this.#location.origin;
    const session = this.#readSession();
    let proof = "";
    try {
      proof = await buildDpopProof(
        this.#crypto,
        pair,
        "POST",
        `${origin}/api/connect/renew`,
        this.#now(),
        sameOrigin ? null : (session?.access_token ?? null),
      );
    } catch {
      return false;
    }
    /** @type {Record<string, string>} */
    const headers = { "Content-Type": "application/json", DPoP: proof };
    if (!sameOrigin && session?.access_token) {
      headers.Authorization = `DPoP ${session.access_token}`;
    }
    let response;
    try {
      response = await this.#fetch(sameOrigin ? "/api/connect/renew" : `${origin}/api/connect/renew`, {
        method: "POST",
        credentials: sameOrigin ? "same-origin" : "omit",
        cache: "no-store",
        headers,
        body: JSON.stringify({ proof }),
      });
    } catch {
      this.#scheduleRenew(RENEW_RETRY_MS);
      return false;
    }
    if (response.ok) {
      const data = /** @type {StoredSession | null} */ (await response.json().catch(() => null));
      if (data !== null && typeof data === "object") {
        const previous = this.#readSession();
        /** @type {StoredSession} */
        const updated = {
          ...(previous?.session ? { session: previous.session } : {}),
          access_token: data.access_token,
          expires: data.expires,
          grant_end: data.grant_end,
        };
        this.#storage.setItem(SESSION_STORAGE_KEY, JSON.stringify(updated));
      }
      this.#auth = "ready";
      this.#redirected = false;
      this.#scheduleRenew();
      return true;
    }
    if (response.status === 401) {
      this.#handleUnauthenticated();
      return false;
    }
    this.#scheduleRenew(RENEW_RETRY_MS);
    return false;
  }

  /** @returns {boolean} */
  #shouldRenewNow() {
    const stored = this.#readSession();
    if (!stored || typeof stored.expires !== "number" || !Number.isFinite(stored.expires)) {
      return false;
    }
    return this.#now() >= stored.expires * 1000 - RENEW_LEAD_MS;
  }

  #clearRenewTimer() {
    if (this.#renewTimer !== null) {
      this.#clearTimer(this.#renewTimer);
      this.#renewTimer = null;
    }
  }

  /** @param {number} [overrideMs] */
  #scheduleRenew(overrideMs) {
    this.#clearRenewTimer();
    if (!this.#active || this.#auth !== "ready") return;
    let delay = overrideMs;
    if (delay === undefined) {
      const stored = this.#readSession();
      if (stored && typeof stored.expires === "number" && Number.isFinite(stored.expires)) {
        delay = Math.max(MIN_RENEW_DELAY_MS, stored.expires * 1000 - this.#now() - RENEW_LEAD_MS);
      } else {
        delay = FALLBACK_RENEW_MS;
      }
    }
    this.#renewTimer = this.#setTimer(() => {
      this.#renewTimer = null;
      void this.renew();
    }, delay);
  }

  async #refreshRoutes() {
    const response = await this.#requestOnOrigin(this.#activeOrigin(), "/api/connect/routes", {
      method: "GET",
      headers: { accept: "application/json" },
    });
    if (!response.ok) return;
    const body = /** @type {{ routes?: ReportedEndpointLike[] } | null} */ (
      await response.json().catch(() => null)
    );
    if (body && Array.isArray(body.routes)) {
      this.#supervisor.learnRoutes(body.routes);
    }
  }

  /**
   * @param {ConnectRoute} route
   * @param {boolean} [isCandidate]
   * @returns {Promise<{ ok: boolean, ticket?: string, refused?: boolean, reason?: string }>}
   */
  async #mintTicketForRoute(route, isCandidate = false) {
    const redirectOn401 = !isCandidate && route.origin === this.#location.origin;
    try {
      const response = await this.#authedFetch(
        "/auth/ws-ticket",
        { method: "POST", headers: { accept: "application/json" } },
        { origin: route.origin, redirectOn401 },
      );
      if (response.status === 401 || response.status === 403) {
        return { ok: false, refused: true, reason: `http_${response.status}` };
      }
      if (!response.ok) return { ok: false, reason: `http_${response.status}` };
      const body = /** @type {{ ticket?: unknown } | null} */ (
        await response.json().catch(() => null)
      );
      if (body && typeof body.ticket === "string" && body.ticket.length > 0) {
        return { ok: true, ticket: body.ticket };
      }
      return { ok: false, reason: "invalid_ticket" };
    } catch (err) {
      if (err instanceof TransportError && err.status === 401) {
        return { ok: false, refused: true, reason: "unauthorized" };
      }
      return { ok: false, reason: err instanceof Error ? err.message : "network_error" };
    }
  }

  /**
   * @param {ConnectRoute} route
   * @param {string} [prefetchedTicket]
   */
  async #openRouteSocket(route, prefetchedTicket) {
    let ticket = prefetchedTicket ?? null;
    if (!ticket) {
      const minted = await this.#mintTicketForRoute(route);
      if (!minted.ok || !minted.ticket) {
        return { ok: false, refused: minted.refused, reason: minted.reason };
      }
      ticket = minted.ticket;
    }
    if (!this.#active || this.#auth !== "ready") {
      return { ok: false, reason: "stopped" };
    }
    const url = new URL("/ws", route.origin);
    url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
    url.searchParams.set("ticket", ticket);
    const socket = new this.#WebSocket(url.href);
    return { ok: true, socket };
  }

  /** @returns {Promise<UiSnapshot>} */
  async fetchSnapshot() {
    const response = await this.#authedFetch("/ui", {
      method: "GET",
      headers: { accept: "application/json" },
    });
    if (!response.ok) {
      const detail = await response.text().catch(() => "");
      throw new TransportError(detail.trim() || `The host answered ${response.status}.`, response.status);
    }
    this.#auth = "ready";
    return /** @type {UiSnapshot} */ (await response.json());
  }

  /**
   * @param {UiActionReq} req
   * @returns {Promise<UiActionRes>}
   */
  async dispatchAction(req) {
    const response = await this.#authedFetch("/ui/action", {
      method: "POST",
      headers: { accept: "application/json", "Content-Type": "application/json" },
      body: JSON.stringify(req),
    });
    if (!response.ok) {
      const detail = await response.text().catch(() => "");
      throw new TransportError(detail.trim() || `The host answered ${response.status}.`, response.status);
    }
    this.#auth = "ready";
    return /** @type {UiActionRes} */ (await response.json());
  }

  /**
   * @param {string} path
   * @param {RequestInit} [init]
   * @returns {Promise<Response>}
   */
  async fetchFile(path, init = {}) {
    if (!isSafeReturnPath(path)) {
      throw new TransportError("File path must be a relative path starting with '/'.", 400);
    }
    return this.#authedFetch(path, {
      method: "GET",
      ...init,
    });
  }

  /**
   * @param {File | (Blob & { name: string, type?: string })} file
   * @param {string} scopeId
   * @returns {Promise<AttachmentRef>}
   */
  async uploadFile(file, scopeId) {
    const response = await this.#authedFetch("/files", {
      method: "POST",
      headers: {
        "X-File-Name": encodeURIComponent(file.name),
        "X-Scope-Id": scopeId,
        "Content-Type": file.type || "application/octet-stream",
      },
      body: file,
    });
    if (!response.ok) {
      const detail = await response.text().catch(() => "");
      throw new TransportError(
        detail.trim() || `The host answered ${response.status}.`,
        response.status,
      );
    }
    this.#auth = "ready";
    return /** @type {AttachmentRef} */ (await response.json());
  }

  /**
   * @param {() => void} onEvent
   * @param {(status: RouteStatus) => void} onStatus
   * @returns {() => void}
   */
  subscribe(onEvent, onStatus) {
    this.#onEvent = onEvent;
    this.#onStatus = onStatus;
    this.#active = true;
    this.#document?.addEventListener("visibilitychange", this.#onVisible);
    this.#window?.addEventListener("online", this.#onOnline);
    this.#window?.addEventListener("offline", this.#onOffline);
    this.#scheduleRenew();
    void this.#loadMachinePin()
      .then((pin) => {
        if (pin) this.#supervisor.setPin(pin);
      })
      .catch(() => {})
      .finally(() => {
        if (this.#active && this.#auth === "ready") {
          this.#supervisor.start();
        }
      });
    return () => {
      this.#active = false;
      this.#document?.removeEventListener("visibilitychange", this.#onVisible);
      this.#window?.removeEventListener("online", this.#onOnline);
      this.#window?.removeEventListener("offline", this.#onOffline);
      this.#clearRenewTimer();
      this.#supervisor.stop();
      this.#onEvent = null;
      this.#onStatus = null;
    };
  }

  #onVisible = () => {
    if (this.#document?.visibilityState === "hidden") {
      this.#hiddenAt = this.#now();
      return;
    }
    if (this.#document?.visibilityState !== "visible") return;
    const longResume = this.#hiddenAt > 0 && this.#now() - this.#hiddenAt >= LONG_RESUME_THRESHOLD_MS;
    this.#hiddenAt = 0;
    if (this.#shouldRenewNow()) void this.renew();
    this.#onEvent?.();
    this.#supervisor.onForeground(longResume);
  };

  #onOnline = () => {
    if (this.#shouldRenewNow()) void this.renew();
    this.#supervisor.onOnline();
    this.#onEvent?.();
  };

  #onOffline = () => {
    this.#supervisor.onOffline();
  };

  /** @returns {Diagnosis} */
  getDiagnosis() {
    return this.#supervisor.getDiagnosis();
  }

  /**
   * @param {(diagnosis: Diagnosis) => void} cb
   * @returns {() => void}
   */
  onDiagnosis(cb) {
    this.#diagnosisListeners.add(cb);
    return () => {
      this.#diagnosisListeners.delete(cb);
    };
  }

  retryNow() {
    this.#supervisor.retryNow();
  }

  /** @param {string[]} ids */
  reorderRoutes(ids) {
    this.#supervisor.reorderRoutes(ids);
  }

  openDiagnosis() {
    if (!this.#document) return;
    this.#diagnosisModal ??= createDiagnosisModal({
      documentImpl: /** @type {Document} */ (/** @type {unknown} */ (this.#document)),
      getDiagnosis: () => this.getDiagnosis(),
      onDiagnosis: (cb) => this.onDiagnosis(cb),
      onRetry: () => this.retryNow(),
    });
    this.#diagnosisModal.open();
  }

  /**
   * @param {string} path
   * @returns {string}
   */
  assetUrl(path) {
    return new URL(`web/${path.replace(/^\/+/, "")}`, this.#base).href;
  }

  /** @returns {AuthState} */
  authState() {
    return this.#auth;
  }

  /**
   * @param {HTMLElement} container
   * @param {AuthState} state
   */
  renderAuthView(container, state) {
    if (state === "blocked") {
      const render = (/** @type {Diagnosis} */ diagnosis) =>
        renderDiagnosisPanel(container, diagnosis, { onRetry: () => this.retryNow() });
      render(this.getDiagnosis());
      if (!this.#blockedViewFollowsDiagnosis) this.onDiagnosis(render);
      this.#blockedViewFollowsDiagnosis = true;
      return;
    }
    this.#redirectToConnect();
    const doc = container.ownerDocument ?? this.#document;
    if (!doc) return;
    const link = doc.createElement("a");
    link.setAttribute("href", "/connect");
    link.textContent = "Sign in with Resident Labs";
    container.replaceChildren(link);
  }

  /** @returns {Promise<void>} */
  async signOut() {
    await this.#fetch("/api/connect/logout", {
      method: "POST",
      credentials: "same-origin",
      cache: "no-store",
    }).catch(() => undefined);
    this.#storage.removeItem(SESSION_STORAGE_KEY);
    this.#auth = "unauthenticated";
    this.#clearRenewTimer();
    this.#supervisor.stop();
    this.#redirected = true;
    this.#location.replace("/connect");
  }
}
