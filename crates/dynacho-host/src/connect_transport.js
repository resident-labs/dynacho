/**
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
 * @typedef {Object} HostTransport
 * @property {() => Promise<UiSnapshot>} fetchSnapshot
 * @property {(req: UiActionReq) => Promise<UiActionRes>} dispatchAction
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
 *   fetchImpl?: typeof fetch,
 *   WebSocketImpl?: typeof WebSocket,
 *   loadDeviceKey?: () => Promise<CryptoKeyPair | null>,
 *   cryptoImpl?: Crypto,
 *   documentImpl?: DocumentLike,
 *   windowImpl?: WindowLike,
 *   navigatorImpl?: { onLine?: boolean },
 *   now?: () => number,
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
const POLL_AFTER_FAILURES = 3;
const IDB_NAME = "dyna-connect";
const IDB_VERSION = 1;
const IDB_KEY_STORE = "keys";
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
 * @param {ArrayBuffer | Uint8Array} bytes
 * @returns {string}
 */
function base64UrlEncode(bytes) {
  const input = bytes instanceof ArrayBuffer ? new Uint8Array(bytes) : bytes;
  let binary = "";
  for (let i = 0; i < input.length; i += 1) {
    binary += String.fromCharCode(input[i]);
  }
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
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
 * @param {number} failures
 * @returns {number}
 */
export function reconnectDelay(failures) {
  return RECONNECT_STEPS_MS[Math.min(Math.max(failures, 1), RECONNECT_STEPS_MS.length) - 1];
}

/**
 * @returns {Promise<CryptoKeyPair | null>}
 */
function loadDeviceKeyFromIdb() {
  if (typeof indexedDB === "undefined") return Promise.resolve(null);
  return new Promise((resolve, reject) => {
    const open = indexedDB.open(IDB_NAME, IDB_VERSION);
    open.onupgradeneeded = () => {
      const db = open.result;
      if (!db.objectStoreNames.contains(IDB_KEY_STORE)) db.createObjectStore(IDB_KEY_STORE);
      if (!db.objectStoreNames.contains("pins")) db.createObjectStore("pins");
    };
    open.onerror = () => reject(open.error);
    open.onsuccess = () => {
      const db = open.result;
      const tx = db.transaction(IDB_KEY_STORE, "readonly");
      const req = tx.objectStore(IDB_KEY_STORE).get(IDB_DEVICE_KEY);
      tx.oncomplete = () => {
        db.close();
        resolve(/** @type {CryptoKeyPair | null} */ (req.result ?? null));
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

/**
 * @param {Crypto} cryptoImpl
 * @param {CryptoKeyPair} pair
 * @param {string} htu
 * @param {number} nowMs
 * @returns {Promise<string>}
 */
async function buildDpopProof(cryptoImpl, pair, htu, nowMs) {
  const exported = await cryptoImpl.subtle.exportKey("jwk", pair.publicKey);
  const jwk = { crv: exported.crv, kty: exported.kty, x: exported.x, y: exported.y };
  const encodeJson = (/** @type {unknown} */ value) =>
    base64UrlEncode(textEncoder.encode(JSON.stringify(value)));
  const head = encodeJson({ typ: "dpop+jwt", alg: "ES256", jwk });
  const body = encodeJson({
    htm: "POST",
    htu,
    iat: Math.floor(nowMs / 1000),
    jti: randomJti(cryptoImpl),
  });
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
  /** @type {typeof fetch} */
  #fetch;
  /** @type {typeof WebSocket} */
  #WebSocket;
  /** @type {() => Promise<CryptoKeyPair | null>} */
  #loadDeviceKey;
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
  /** @type {WebSocket | null} */
  #socket = null;
  /** @type {unknown} */
  #retryTimer = null;
  /** @type {unknown} */
  #pollTimer = null;
  #failures = 0;
  #active = false;

  /** @param {ConnectTransportOptions} [options] */
  constructor(options = {}) {
    this.#location = options.location ?? window.location;
    this.#base = options.base ?? new URL(".", this.#location.href);
    this.#storage = options.storage ?? window.sessionStorage;
    this.#fetch = options.fetchImpl ?? ((input, init) => globalThis.fetch(input, init));
    this.#WebSocket = options.WebSocketImpl ?? globalThis.WebSocket;
    this.#loadDeviceKey = options.loadDeviceKey ?? loadDeviceKeyFromIdb;
    this.#crypto = options.cryptoImpl ?? globalThis.crypto;
    this.#document = options.documentImpl ?? (typeof document !== "undefined" ? document : null);
    this.#window = options.windowImpl ?? (typeof window !== "undefined" ? window : null);
    this.#navigator = options.navigatorImpl ?? (typeof navigator !== "undefined" ? navigator : null);
    this.#now = options.now ?? (() => Date.now());
    this.#setTimer = options.setTimer ?? ((fn, ms) => setTimeout(fn, ms));
    this.#clearTimer =
      options.clearTimer ?? ((handle) => clearTimeout(/** @type {ReturnType<typeof setTimeout>} */ (handle)));
    this.#setInterval = options.setIntervalImpl ?? ((fn, ms) => setInterval(fn, ms));
    this.#clearInterval =
      options.clearIntervalImpl ??
      ((handle) => clearInterval(/** @type {ReturnType<typeof setInterval>} */ (handle)));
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
    this.#clearTimers();
    this.#closeSocket();
    this.#redirectToConnect();
  }

  /**
   * @param {string} path
   * @param {RequestInit} [init]
   * @returns {Promise<Response>}
   */
  async #authedFetch(path, init = {}) {
    const doFetch = () =>
      this.#fetch(path, {
        ...init,
        credentials: "same-origin",
        cache: "no-store",
      });
    let response = await doFetch();
    if (response.status !== 401) return response;
    const body = /** @type {{ code?: unknown } | null} */ (
      await response.json().catch(() => null)
    );
    if (body !== null && typeof body === "object" && body.code === "renew") {
      const renewed = await this.renew();
      if (renewed) {
        response = await doFetch();
        if (response.status !== 401) return response;
      }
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
    let pair = null;
    try {
      pair = await this.#loadDeviceKey();
    } catch {
      pair = null;
    }
    if (!pair) return false;
    let proof = "";
    try {
      proof = await buildDpopProof(
        this.#crypto,
        pair,
        `${this.#location.origin}/api/connect/renew`,
        this.#now(),
      );
    } catch {
      return false;
    }
    let response;
    try {
      response = await this.#fetch("/api/connect/renew", {
        method: "POST",
        credentials: "same-origin",
        cache: "no-store",
        headers: { "Content-Type": "application/json", DPoP: proof },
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

  /** @param {number} [overrideMs] */
  #scheduleRenew(overrideMs) {
    if (this.#renewTimer !== null) {
      this.#clearTimer(this.#renewTimer);
      this.#renewTimer = null;
    }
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
    void this.#connect();
    return () => {
      this.#active = false;
      this.#document?.removeEventListener("visibilitychange", this.#onVisible);
      this.#window?.removeEventListener("online", this.#onOnline);
      this.#window?.removeEventListener("offline", this.#onOffline);
      this.#clearTimers();
      this.#closeSocket();
      this.#onEvent = null;
      this.#onStatus = null;
    };
  }

  #onVisible = () => {
    if (this.#document?.visibilityState !== "visible") return;
    if (this.#shouldRenewNow()) void this.renew();
    this.#onEvent?.();
    if (!this.#socket) this.#reconnectNow();
  };

  #onOnline = () => {
    if (this.#shouldRenewNow()) void this.renew();
    this.#reconnectNow();
    this.#onEvent?.();
  };

  #onOffline = () => {
    this.#onStatus?.({
      routeLabel: "Connect",
      phase: "offline",
      retry: () => this.#reconnectNow(),
    });
  };

  #clearTimers() {
    if (this.#retryTimer !== null) this.#clearTimer(this.#retryTimer);
    if (this.#pollTimer !== null) this.#clearInterval(this.#pollTimer);
    if (this.#renewTimer !== null) this.#clearTimer(this.#renewTimer);
    this.#retryTimer = null;
    this.#pollTimer = null;
    this.#renewTimer = null;
  }

  #closeSocket() {
    const socket = this.#socket;
    this.#socket = null;
    if (socket) socket.close();
  }

  #reconnectNow() {
    if (this.#retryTimer !== null) this.#clearTimer(this.#retryTimer);
    this.#retryTimer = null;
    this.#failures = 0;
    if (!this.#socket) void this.#connect();
  }

  /** @returns {URL} */
  #socketUrl() {
    const url = new URL("/ws", this.#base);
    url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
    return url;
  }

  /** @returns {Promise<string | null>} */
  async #mintWsTicket() {
    const response = await this.#authedFetch("/auth/ws-ticket", {
      method: "POST",
      headers: { accept: "application/json" },
    });
    if (!response.ok) return null;
    const body = /** @type {{ ticket?: unknown } | null} */ (await response.json().catch(() => null));
    return body !== null && typeof body === "object" && typeof body.ticket === "string"
      ? body.ticket
      : null;
  }

  async #connect() {
    if (!this.#active || this.#auth !== "ready" || this.#socket) return;
    this.#onStatus?.({ routeLabel: "Connect", phase: "connecting" });
    let ticket = null;
    try {
      ticket = await this.#mintWsTicket();
    } catch (error) {
      if (error instanceof TransportError && error.status === 401) return;
      ticket = null;
    }
    if (ticket === null) {
      this.#fail();
      return;
    }
    if (!this.#active || this.#auth !== "ready" || this.#socket) return;
    const url = this.#socketUrl();
    url.searchParams.set("ticket", ticket);
    const socket = new this.#WebSocket(url.href);
    this.#socket = socket;
    socket.onopen = () => {
      this.#failures = 0;
      if (this.#pollTimer !== null) this.#clearInterval(this.#pollTimer);
      this.#pollTimer = null;
      this.#onStatus?.({ routeLabel: "Connect", phase: "connected" });
      this.#onEvent?.();
    };
    socket.onmessage = (event) => {
      if (isUpdateFrame(event.data)) this.#onEvent?.();
    };
    socket.onerror = () => {
      if (this.#socket === socket) socket.close();
    };
    socket.onclose = () => {
      if (this.#socket !== socket) return;
      this.#socket = null;
      this.#fail();
    };
  }

  #fail() {
    if (!this.#active || this.#auth !== "ready") return;
    this.#failures += 1;
    const offline = this.#navigator?.onLine === false;
    this.#onStatus?.({
      routeLabel: "Connect",
      phase: offline ? "offline" : "backoff",
      retry: () => this.#reconnectNow(),
    });
    if (this.#failures >= POLL_AFTER_FAILURES && this.#pollTimer === null) {
      this.#pollTimer = this.#setInterval(() => this.#onEvent?.(), POLL_INTERVAL_MS);
    }
    this.#retryTimer = this.#setTimer(() => {
      this.#retryTimer = null;
      void this.#connect();
    }, reconnectDelay(this.#failures));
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
   * @param {AuthState} _state
   */
  renderAuthView(container, _state) {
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
    this.#clearTimers();
    this.#closeSocket();
    this.#redirected = true;
    this.#location.replace("/connect");
  }
}
