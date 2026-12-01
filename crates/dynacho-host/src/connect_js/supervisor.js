import { buildDiagnosis } from "./diagnosis.js";
import { createRouteDriver } from "./driver.js";
import { mergeLearnedRoutes, reorderRoutesByIds, usableRoutes } from "./routes.js";

/**
 * @typedef {import("./routes.js").ConnectRoute} ConnectRoute
 * @typedef {import("./routes.js").ReportedEndpointLike} ReportedEndpointLike
 * @typedef {import("./driver.js").MachinePin} MachinePin
 * @typedef {import("./diagnosis.js").Diagnosis} Diagnosis
 * @typedef {import("./diagnosis.js").ConnectionPhase} ConnectionPhase
 * @typedef {import("./diagnosis.js").RouteHealthStatus} RouteHealthStatus
 *
 * @typedef {{
 *   routeLabel?: string,
 *   phase: ConnectionPhase,
 *   detail?: string,
 *   retry?: () => void,
 * }} RouteStatus
 *
 * @typedef {{
 *   routes: ConnectRoute[],
 *   allowInsecure?: boolean,
 *   issuedOverSecure?: boolean,
 *   pin?: MachinePin | null,
 *   machineName?: string | null,
 *   driver?: ReturnType<typeof createRouteDriver>,
 *   openSocket: (route: ConnectRoute, prefetchedTicket?: string) => Promise<{ ok: boolean, socket?: WebSocket, refused?: boolean, blocked?: boolean, reason?: string }>,
 *   mintTicket: (route: ConnectRoute) => Promise<{ ok: boolean, ticket?: string, refused?: boolean, reason?: string }>,
 *   isOnline?: () => boolean,
 *   now?: () => number,
 *   random?: () => number,
 *   setTimer?: (fn: () => void, ms: number) => unknown,
 *   clearTimer?: (handle: unknown) => void,
 *   setIntervalImpl?: (fn: () => void, ms: number) => unknown,
 *   clearIntervalImpl?: (handle: unknown) => void,
 *   onStatus?: (status: RouteStatus) => void,
 *   onDiagnosis?: (diagnosis: Diagnosis) => void,
 *   onActiveRouteChange?: (route: ConnectRoute) => void,
 *   onConnected?: (route: ConnectRoute) => void,
 *   onFrame?: (data: unknown) => void,
 *   onRoutesPersisted?: (routes: ConnectRoute[]) => void,
 * }} SupervisorOptions
 */

export const BACKOFF_BASE_MS = 1_000;
export const BACKOFF_MAX_MS = 300_000;
export const SESSION_LOSS_RETRY_DELAY_MS = 250;
export const BACKOFF_RESET_AFTER_MS = 30_000;
export const BETTER_ROUTE_CHECK_INTERVAL_MS = 60_000;
export const BETTER_ROUTE_COOLDOWN_MS = 300_000;
export const SILENT_ROUTE_BACKOFF_BASE_MS = 60_000;
export const SILENT_ROUTE_BACKOFF_MAX_MS = 1_800_000;
export const SILENT_SOCKET_NEARBY_MS = 500;
export const SILENT_SOCKET_REMOTE_MS = 2_500;
export const SILENT_SOCKET_POLL_MS = 1_000;

/**
 * @param {number} backoffFailures
 * @param {() => number} [random]
 * @returns {number}
 */
export function computeBackoffDelayMs(backoffFailures, random = Math.random) {
  const ceiling = Math.min(BACKOFF_MAX_MS, BACKOFF_BASE_MS * Math.pow(2, Math.max(0, backoffFailures)));
  const half = ceiling / 2;
  return Math.round(half + half * random());
}

/**
 * @param {() => number} [random]
 * @returns {number}
 */
export function computeSessionLossDelayMs(random = Math.random) {
  const half = SESSION_LOSS_RETRY_DELAY_MS / 2;
  return Math.round(half + half * random());
}

/**
 * @param {number} failures
 * @returns {number}
 */
export function computeSilentRouteBackoffMs(failures) {
  return Math.min(
    SILENT_ROUTE_BACKOFF_MAX_MS,
    SILENT_ROUTE_BACKOFF_BASE_MS * Math.pow(2, Math.max(0, failures)),
  );
}

export class EnvironmentSupervisor {
  /** @type {SupervisorOptions} */
  #opts;
  #driver;
  /** @type {ConnectRoute[]} */
  #routes;
  /** @type {ConnectRoute | null} */
  #activeRoute = null;
  /** @type {WebSocket | null} */
  #socket = null;
  /** @type {ConnectionPhase} */
  #phase = "connecting";
  /** @type {string | null} */
  #reason = null;
  #running = false;
  #connecting = false;
  #checkingBetter = false;
  #backoffFailures = 0;
  #hadEstablishedSession = false;
  #silentResetGen = 0;
  #lastFrameAt = 0;
  /** @type {Map<string, { failures: number, until: number }>} */
  #silentRoutes = new Map();
  /** @type {Map<string, number>} */
  #cooldownRoutes = new Map();
  /** @type {Set<string>} */
  #refusedRoutes = new Set();
  /** @type {Record<string, string>} */
  #routeErrors = {};
  /** @type {unknown} */
  #retryTimer = null;
  /** @type {unknown} */
  #stabilityTimer = null;
  /** @type {unknown} */
  #betterRouteInterval = null;
  /** @type {unknown} */
  #probeDelayTimer = null;
  /** @type {unknown} */
  #probePollTimer = null;
  /** @type {Diagnosis} */
  #diagnosis;

  /** @param {SupervisorOptions} options */
  constructor(options) {
    this.#opts = options;
    this.#routes = options.routes.slice();
    this.#activeRoute = this.#routes[0] ?? null;
    this.#driver =
      options.driver ??
      createRouteDriver({
        now: options.now,
        setTimer: options.setTimer,
        clearTimer: options.clearTimer,
      });
    this.#diagnosis = this.#computeDiagnosis();
  }

  #now() {
    return (this.#opts.now ?? Date.now)();
  }

  #random() {
    return (this.#opts.random ?? Math.random)();
  }

  #isOnline() {
    return this.#opts.isOnline ? this.#opts.isOnline() : true;
  }

  /** @param {() => void} fn @param {number} ms */
  #setTimer(fn, ms) {
    return (this.#opts.setTimer ?? setTimeout)(fn, ms);
  }

  /** @param {unknown} h */
  #clearTimer(h) {
    if (h === null || h === undefined) return;
    (this.#opts.clearTimer ?? ((id) => clearTimeout(/** @type {ReturnType<typeof setTimeout>} */ (id))))(h);
  }

  /** @param {() => void} fn @param {number} ms */
  #setInterval(fn, ms) {
    return (this.#opts.setIntervalImpl ?? setInterval)(fn, ms);
  }

  /** @param {unknown} h */
  #clearInterval(h) {
    if (h === null || h === undefined) return;
    (
      this.#opts.clearIntervalImpl ??
      ((id) => clearInterval(/** @type {ReturnType<typeof setInterval>} */ (id)))
    )(h);
  }

  /** @returns {ConnectRoute | null} */
  activeRoute() {
    return this.#activeRoute;
  }

  /** @returns {ConnectRoute[]} */
  routes() {
    return this.#routes.slice();
  }

  /** @returns {Diagnosis} */
  getDiagnosis() {
    return this.#diagnosis;
  }

  /** @param {MachinePin | null} pin */
  setPin(pin) {
    this.#opts.pin = pin;
  }

  start() {
    if (this.#running) return;
    this.#running = true;
    this.#betterRouteInterval = this.#setInterval(() => {
      void this.checkBetterRoutes();
    }, BETTER_ROUTE_CHECK_INTERVAL_MS);
    void this.#connectLoop();
  }

  stop() {
    this.#running = false;
    this.#clearAllTimers();
    this.#closeSocket();
  }

  retryNow() {
    if (!this.#running) return;
    this.#backoffFailures = 0;
    this.#hadEstablishedSession = false;
    this.#clearTimer(this.#retryTimer);
    this.#retryTimer = null;
    if (this.#socket && this.#phase === "connected") {
      this.probeLiveSocket("retry");
      return;
    }
    void this.#connectLoop();
  }

  onOffline() {
    this.#clearTimer(this.#retryTimer);
    this.#retryTimer = null;
    this.#clearProbeTimers();
    this.#setPhase("offline", "offline");
  }

  onOnline() {
    this.#backoffFailures = 0;
    this.forgetSilentRoutes();
    if (!this.#running) return;
    if (this.#socket && this.#phase === "connected") {
      this.probeLiveSocket("network-changed");
      void this.checkBetterRoutes();
      return;
    }
    this.#clearTimer(this.#retryTimer);
    this.#retryTimer = null;
    void this.#connectLoop();
  }

  /** @param {boolean} [longResume] */
  onForeground(longResume = false) {
    if (!this.#running) return;
    if (longResume) {
      this.#backoffFailures = 0;
      this.forgetSilentRoutes();
    }
    if (this.#socket && this.#phase === "connected") {
      this.probeLiveSocket(longResume ? "application-active-long" : "application-active");
      if (longResume) void this.checkBetterRoutes();
      return;
    }
    this.#clearTimer(this.#retryTimer);
    this.#retryTimer = null;
    void this.#connectLoop();
  }

  forgetSilentRoutes() {
    this.#silentResetGen += 1;
    this.#silentRoutes.clear();
  }

  /**
   * @param {ReportedEndpointLike[]} reported
   * @returns {ConnectRoute[]}
   */
  learnRoutes(reported) {
    const merged = mergeLearnedRoutes({
      entry: { routes: this.#routes, issuedOverSecure: this.#opts.issuedOverSecure },
      activeRoute: this.#activeRoute,
      reported,
      allowInsecure: this.#opts.allowInsecure ?? false,
      issuedOverSecure: this.#opts.issuedOverSecure,
    });
    const changed =
      merged.length !== this.#routes.length ||
      merged.some((r, i) => r.origin !== this.#routes[i]?.origin || r.kind !== this.#routes[i]?.kind);
    this.#routes = merged;
    if (changed) {
      this.#opts.onRoutesPersisted?.(this.#routes.slice());
      this.#emitState();
      if (this.#phase === "connected") {
        void this.checkBetterRoutes();
      }
    }
    return this.#routes.slice();
  }

  /** @param {string[]} orderedIds */
  reorderRoutes(orderedIds) {
    this.#routes = reorderRoutesByIds(this.#routes, orderedIds);
    this.#opts.onRoutesPersisted?.(this.#routes.slice());
    this.#emitState();
    if (this.#phase === "connected") {
      void this.checkBetterRoutes();
    }
  }

  /** @param {string} trigger */
  probeLiveSocket(trigger) {
    if (!this.#running || !this.#socket || !this.#activeRoute || this.#phase !== "connected") return;
    this.#clearProbeTimers();
    const probeStartedAt = this.#now();
    const route = this.#activeRoute;
    const isNearby = route.kind === "loopback" || route.kind === "lan" || route.kind === "tailnet";
    const threshold =
      isNearby || trigger === "application-active-long"
        ? SILENT_SOCKET_NEARBY_MS
        : SILENT_SOCKET_REMOTE_MS;

    const pollHttp = async () => {
      if (!this.#running || !this.#socket || this.#activeRoute?.id !== route.id) {
        this.#clearProbeTimers();
        return;
      }
      if (this.#lastFrameAt > probeStartedAt) {
        this.#clearProbeTimers();
        return;
      }
      const checked = await this.#driver.checkRoute(route, this.#opts.pin, { bypassCache: true });
      if (!this.#running || !this.#socket || this.#activeRoute?.id !== route.id) {
        this.#clearProbeTimers();
        return;
      }
      if (this.#lastFrameAt > probeStartedAt) {
        this.#clearProbeTimers();
        return;
      }
      if (checked.status === "ok" || checked.status === "unchecked") {
        this.#clearProbeTimers();
        this.#replaceDeadSocket();
        return;
      }
      this.#probePollTimer = this.#setTimer(() => void pollHttp(), SILENT_SOCKET_POLL_MS);
    };

    this.#probeDelayTimer = this.#setTimer(() => {
      this.#probeDelayTimer = null;
      if (this.#lastFrameAt > probeStartedAt) return;
      void pollHttp();
    }, threshold);
  }

  async checkBetterRoutes() {
    if (!this.#running || this.#checkingBetter || this.#phase !== "connected" || !this.#activeRoute) {
      return false;
    }
    const activeIdx = this.#routes.findIndex((r) => r.id === this.#activeRoute?.id);
    if (activeIdx <= 0) return false;

    const nowMs = this.#now();
    const candidates = usableRoutes(this.#routes.slice(0, activeIdx), {
      issuedOverSecure: this.#opts.issuedOverSecure ?? true,
      allowInsecure: this.#opts.allowInsecure ?? false,
    }).filter((route) => {
      const cool = this.#cooldownRoutes.get(route.id) ?? 0;
      if (cool > nowMs) return false;
      const silent = this.#silentRoutes.get(route.id);
      if (silent && silent.until > nowMs) return false;
      return true;
    });
    if (candidates.length === 0) return false;

    this.#checkingBetter = true;
    const gen = this.#silentResetGen;
    try {
      const results = await Promise.all(
        candidates.map(async (route) => ({
          route,
          res: await this.#driver.preflight(route, {
            pin: this.#opts.pin,
            issuedOverSecure: this.#opts.issuedOverSecure ?? true,
            mintTicket: this.#opts.mintTicket,
          }),
        })),
      );
      if (!this.#running || this.#phase !== "connected") return false;
      for (const { route, res } of results) {
        if (res.ok && res.ticket) {
          this.#silentRoutes.delete(route.id);
          const switched = await this.#switchInPlace(route, res.ticket);
          if (switched) return true;
          this.#cooldownRoutes.set(route.id, this.#now() + BETTER_ROUTE_COOLDOWN_MS);
          this.#emitState();
        } else if (res.kind === "silent" && this.#silentResetGen === gen) {
          const prev = this.#silentRoutes.get(route.id);
          const failures = prev ? prev.failures + 1 : 0;
          const delay = computeSilentRouteBackoffMs(failures);
          this.#silentRoutes.set(route.id, { failures, until: this.#now() + delay });
          this.#emitState();
        } else if (res.kind === "refused") {
          this.#refusedRoutes.add(route.id);
          this.#emitState();
        }
      }
      return false;
    } finally {
      this.#checkingBetter = false;
    }
  }

  /**
   * @param {ConnectRoute} route
   * @param {string} ticket
   * @returns {Promise<boolean>}
   */
  async #switchInPlace(route, ticket) {
    const opened = await this.#opts.openSocket(route, ticket);
    if (!opened.ok || !opened.socket) {
      return false;
    }
    const previous = this.#socket;
    this.#clearProbeTimers();
    this.#attachSocket(route, opened.socket);
    if (previous) previous.close();
    return true;
  }

  async #connectLoop() {
    if (!this.#running || this.#connecting || this.#socket) return;
    if (!this.#isOnline()) {
      this.#setPhase("offline", "offline");
      return;
    }
    this.#connecting = true;
    this.#setPhase("connecting", null);
    try {
      const result = await this.#driver.connectOverRoutes(this.#routes, {
        pin: this.#opts.pin,
        issuedOverSecure: this.#opts.issuedOverSecure ?? true,
        allowInsecure: this.#opts.allowInsecure ?? false,
        attempt: (route) => this.#opts.openSocket(route),
      });
      if (!this.#running) {
        if (result.socket) result.socket.close();
        return;
      }
      this.#routeErrors = result.routeErrors ?? {};
      for (const id of result.refusedRouteIds ?? []) this.#refusedRoutes.add(id);

      if (result.ok && result.route && result.socket) {
        this.#attachSocket(result.route, result.socket);
        return;
      }
      if (result.kind === "blocked") {
        this.#setPhase("blocked", result.reason ?? "blocked");
        return;
      }
      this.#scheduleRetry(result.reason ?? "connect_failed");
    } finally {
      this.#connecting = false;
    }
  }

  /**
   * @param {ConnectRoute} route
   * @param {WebSocket} socket
   */
  #attachSocket(route, socket) {
    const changed = this.#activeRoute?.id !== route.id;
    this.#activeRoute = route;
    this.#socket = socket;
    if (changed) {
      this.#opts.onActiveRouteChange?.(route);
    }
    socket.onopen = () => {
      if (this.#socket !== socket) return;
      this.#lastFrameAt = this.#now();
      this.#hadEstablishedSession = true;
      this.#clearTimer(this.#stabilityTimer);
      this.#stabilityTimer = this.#setTimer(() => {
        this.#stabilityTimer = null;
        this.#backoffFailures = 0;
      }, BACKOFF_RESET_AFTER_MS);
      this.#setPhase("connected", null);
      this.#opts.onConnected?.(route);
    };
    socket.onmessage = (event) => {
      if (this.#socket !== socket) return;
      this.#lastFrameAt = this.#now();
      this.#opts.onFrame?.(event.data);
    };
    socket.onerror = () => {
      if (this.#socket === socket) socket.close();
    };
    socket.onclose = () => {
      if (this.#socket !== socket) return;
      this.#socket = null;
      this.#clearTimer(this.#stabilityTimer);
      this.#stabilityTimer = null;
      this.#clearProbeTimers();
      if (!this.#running) return;
      this.#scheduleRetry("socket_closed");
    };
  }

  #replaceDeadSocket() {
    const socket = this.#socket;
    this.#socket = null;
    this.#clearTimer(this.#stabilityTimer);
    this.#stabilityTimer = null;
    if (socket) socket.close();
    if (!this.#running) return;
    this.#backoffFailures = 0;
    void this.#connectLoop();
  }

  /** @param {string} reason */
  #scheduleRetry(reason) {
    if (!this.#running) return;
    if (!this.#isOnline()) {
      this.#setPhase("offline", "offline");
      return;
    }
    let delayMs;
    if (this.#hadEstablishedSession && this.#backoffFailures === 0) {
      this.#hadEstablishedSession = false;
      delayMs = computeSessionLossDelayMs(() => this.#random());
    } else {
      delayMs = computeBackoffDelayMs(this.#backoffFailures, () => this.#random());
      this.#backoffFailures += 1;
    }
    this.#setPhase("backoff", reason);
    this.#clearTimer(this.#retryTimer);
    this.#retryTimer = this.#setTimer(() => {
      this.#retryTimer = null;
      void this.#connectLoop();
    }, delayMs);
  }

  /**
   * @param {ConnectionPhase} phase
   * @param {string | null} reason
   */
  #setPhase(phase, reason) {
    this.#phase = phase;
    this.#reason = reason;
    this.#emitState();
  }

  /** @returns {Diagnosis} */
  #computeDiagnosis() {
    const nowMs = this.#now();
    /** @type {Record<string, { status: RouteHealthStatus, detail?: string }>} */
    const routeStates = {};
    for (const route of this.#routes) {
      const cool = this.#cooldownRoutes.get(route.id) ?? 0;
      const silent = this.#silentRoutes.get(route.id);
      if (this.#refusedRoutes.has(route.id)) {
        routeStates[route.id] = { status: "blocked", detail: "Credentials refused" };
      } else if (cool > nowMs) {
        routeStates[route.id] = { status: "cooldown", detail: "Cooling down" };
      } else if (silent && silent.until > nowMs) {
        routeStates[route.id] = { status: "silent", detail: "No response" };
      } else if (this.#routeErrors[route.id]) {
        routeStates[route.id] = { status: "silent", detail: this.#routeErrors[route.id] };
      } else {
        routeStates[route.id] = { status: "ready" };
      }
    }
    return buildDiagnosis({
      activeRoute: this.#activeRoute,
      routes: this.#routes,
      phase: this.#phase,
      reason: this.#reason,
      machineName: this.#opts.machineName,
      routeStates,
      now: nowMs,
    });
  }

  #emitState() {
    this.#diagnosis = this.#computeDiagnosis();
    this.#opts.onDiagnosis?.(this.#diagnosis);
    this.#opts.onStatus?.({
      routeLabel: this.#activeRoute?.label ?? "Connect",
      phase: this.#phase,
      ...(this.#reason && this.#phase !== "connected" ? { detail: this.#reason } : {}),
      ...(this.#phase !== "connected" ? { retry: () => this.retryNow() } : {}),
    });
  }

  #clearProbeTimers() {
    this.#clearTimer(this.#probeDelayTimer);
    this.#clearTimer(this.#probePollTimer);
    this.#probeDelayTimer = null;
    this.#probePollTimer = null;
  }

  #clearAllTimers() {
    this.#clearTimer(this.#retryTimer);
    this.#clearTimer(this.#stabilityTimer);
    this.#clearInterval(this.#betterRouteInterval);
    this.#clearProbeTimers();
    this.#retryTimer = null;
    this.#stabilityTimer = null;
    this.#betterRouteInterval = null;
  }

  #closeSocket() {
    const socket = this.#socket;
    this.#socket = null;
    if (socket) socket.close();
  }
}
