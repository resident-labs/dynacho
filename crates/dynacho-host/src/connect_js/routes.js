import { directAddressKind, normalizeHostname } from "./host_classification.js";

/**
 * @typedef {import("./host_classification.js").RouteKind} RouteKind
 *
 * @typedef {{
 *   id: string,
 *   origin: string,
 *   kind: RouteKind,
 *   label: string,
 *   network?: string | null,
 * }} ConnectRoute
 *
 * @typedef {{
 *   kind?: string,
 *   httpBaseUrl?: string,
 *   http_base_url?: string,
 *   network?: string | null,
 * }} ReportedEndpointLike
 *
 * @typedef {{
 *   routes: ConnectRoute[],
 *   issuedOverSecure?: boolean,
 * }} RouteCatalogEntry
 */

export const ROUTES_STORAGE_KEY = "dyna-connect-routes-v1";

/** @type {Record<RouteKind, number>} */
export const ROUTE_RANK = {
  loopback: 0,
  lan: 1,
  tailnet: 2,
  vpn: 2,
  public: 3,
  relay: 5,
};

/**
 * @param {RouteKind} kind
 * @returns {number}
 */
export function routeRank(kind) {
  return ROUTE_RANK[kind] ?? 4;
}

/**
 * @param {string} origin
 * @param {RouteKind} kind
 * @returns {string}
 */
export function routeLabelFor(origin, kind) {
  let parsed;
  try {
    parsed = new URL(origin);
  } catch {
    return kind === "relay" ? "Connect" : origin;
  }
  if (kind === "loopback") return "This device";
  if (kind === "lan") return "LAN";
  if (kind === "tailnet") return parsed.protocol === "https:" ? "Tailscale HTTPS" : "Tailscale";
  if (kind === "vpn") return "VPN";
  if (kind === "relay") return "Connect";
  return normalizeHostname(parsed.hostname) || origin;
}

/**
 * @param {ConnectRoute} route
 * @returns {boolean}
 */
export function routeKeepsItsHost(route) {
  if (route.kind === "loopback") return true;
  try {
    return new URL(route.origin).protocol === "https:";
  } catch {
    return false;
  }
}

/**
 * @param {ConnectRoute} route
 * @param {boolean} issuedOverSecure
 * @returns {boolean}
 */
export function sendsTokenInClear(route, issuedOverSecure) {
  if (!issuedOverSecure) return false;
  try {
    const parsed = new URL(route.origin);
    if (parsed.protocol !== "http:") return false;
    return route.kind !== "loopback" && route.kind !== "tailnet";
  } catch {
    return true;
  }
}

/**
 * @param {ConnectRoute[]} routes
 * @param {{ issuedOverSecure?: boolean, allowInsecure?: boolean }} [opts]
 * @returns {ConnectRoute[]}
 */
export function usableRoutes(routes, opts = {}) {
  const issuedOverSecure = opts.issuedOverSecure ?? true;
  const allowInsecure = opts.allowInsecure ?? false;
  return routes.filter((route) => {
    if (sendsTokenInClear(route, issuedOverSecure)) return false;
    if (!allowInsecure) {
      try {
        const parsed = new URL(route.origin);
        if (parsed.protocol !== "https:" && route.kind !== "loopback") return false;
      } catch {
        return false;
      }
    }
    return true;
  });
}

/**
 * @param {string} rawOrigin
 * @param {{ kind?: string, network?: string | null, treatPublicAsRelay?: boolean }} [opts]
 * @returns {ConnectRoute | null}
 */
export function createRouteFromOrigin(rawOrigin, opts = {}) {
  let parsed;
  try {
    parsed = new URL(rawOrigin);
  } catch {
    return null;
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
  const origin = parsed.origin;
  const network = opts.network ?? null;
  /** @type {RouteKind} */
  let kind;
  if (opts.kind === "relay") {
    kind = "relay";
  } else {
    kind = directAddressKind(parsed.hostname, network);
    if (kind === "public" && opts.treatPublicAsRelay) {
      kind = "relay";
    }
  }
  return {
    id: origin,
    origin,
    kind,
    label: routeLabelFor(origin, kind),
    network,
  };
}

/**
 * @param {ConnectRoute[]} list
 * @param {ConnectRoute} candidate
 * @returns {ConnectRoute[]}
 */
export function insertRouteByRank(list, candidate) {
  const existingIdx = list.findIndex((r) => r.origin === candidate.origin);
  if (existingIdx >= 0) {
    const next = list.slice();
    next[existingIdx] = candidate;
    return next;
  }
  const candRank = routeRank(candidate.kind);
  const insertAt = list.findIndex((r) => routeRank(r.kind) > candRank);
  const next = list.slice();
  if (insertAt < 0) {
    next.push(candidate);
  } else {
    next.splice(insertAt, 0, candidate);
  }
  return next;
}

/**
 * @param {{
 *   entry?: RouteCatalogEntry | null,
 *   activeRoute?: ConnectRoute | null,
 *   reported: ReportedEndpointLike[],
 *   allowInsecure: boolean,
 *   issuedOverSecure?: boolean,
 * }} args
 * @returns {ConnectRoute[]}
 */
export function mergeLearnedRoutes(args) {
  const allowInsecure = args.allowInsecure;
  const issuedOverSecure = args.issuedOverSecure ?? !allowInsecure;
  /** @type {ConnectRoute[]} */
  let catalog = Array.isArray(args.entry?.routes) ? args.entry.routes.slice() : [];
  if (args.activeRoute && !catalog.some((r) => r.origin === args.activeRoute?.origin)) {
    catalog = insertRouteByRank(catalog, args.activeRoute);
  }
  for (const raw of args.reported ?? []) {
    const urlStr = raw.httpBaseUrl ?? raw.http_base_url ?? "";
    if (!urlStr) continue;
    const candidate = createRouteFromOrigin(urlStr, {
      kind: raw.kind,
      network: raw.network ?? null,
    });
    if (!candidate) continue;
    if (candidate.kind === "loopback") continue;
    const protocol = new URL(candidate.origin).protocol;
    if (!allowInsecure && protocol !== "https:") continue;
    if (sendsTokenInClear(candidate, issuedOverSecure)) continue;
    catalog = insertRouteByRank(catalog, candidate);
  }
  return catalog;
}

/**
 * @param {ConnectRoute[]} routes
 * @param {string[]} orderedIds
 * @returns {ConnectRoute[]}
 */
export function reorderRoutesByIds(routes, orderedIds) {
  const byId = new Map(routes.map((r) => [r.id, r]));
  /** @type {ConnectRoute[]} */
  const next = [];
  for (const id of orderedIds) {
    const found = byId.get(id);
    if (found) {
      next.push(found);
      byId.delete(id);
    }
  }
  for (const rest of byId.values()) {
    next.push(rest);
  }
  return next;
}

/**
 * @param {Pick<Storage, "getItem"> | null | undefined} storage
 * @returns {ConnectRoute[]}
 */
export function loadRouteCatalog(storage) {
  if (!storage) return [];
  try {
    const raw = storage.getItem(ROUTES_STORAGE_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.filter(
      (r) => r && typeof r.id === "string" && typeof r.origin === "string" && typeof r.kind === "string",
    );
  } catch {
    return [];
  }
}

/**
 * @param {Pick<Storage, "setItem"> | null | undefined} storage
 * @param {ConnectRoute[]} routes
 */
export function saveRouteCatalog(storage, routes) {
  if (!storage) return;
  try {
    storage.setItem(ROUTES_STORAGE_KEY, JSON.stringify(routes));
  } catch {
    return;
  }
}
