/**
 * @typedef {"loopback" | "lan" | "tailnet" | "vpn" | "public" | "relay"} RouteKind
 */

/**
 * @param {string} rawHost
 * @returns {string}
 */
export function normalizeHostname(rawHost) {
  let host = String(rawHost || "").trim().toLowerCase();
  if (host.startsWith("[") && host.endsWith("]")) {
    host = host.slice(1, -1);
  }
  return host.replace(/\.+$/, "");
}

/**
 * @param {string} host
 * @returns {number[] | null}
 */
function parseIpv4(host) {
  const parts = host.split(".");
  if (parts.length !== 4) return null;
  /** @type {number[]} */
  const octets = [];
  for (const part of parts) {
    if (!/^\d{1,3}$/.test(part)) return null;
    const n = Number(part);
    if (!Number.isInteger(n) || n < 0 || n > 255) return null;
    octets.push(n);
  }
  return octets;
}

/**
 * @param {string} host
 * @returns {boolean}
 */
export function isLocalLoopbackHost(host) {
  const h = normalizeHostname(host);
  if (h === "localhost" || h.endsWith(".localhost") || h === "::1") return true;
  const v4 = parseIpv4(h);
  return v4 !== null && v4[0] === 127;
}

/**
 * @param {string} host
 * @returns {boolean}
 */
export function isTailscaleIpv6Host(host) {
  const h = normalizeHostname(host);
  if (!h.includes(":")) return false;
  const first = h.split(":");
  if (first.length < 3) return false;
  return (
    parseInt(first[0], 16) === 0xfd7a &&
    parseInt(first[1], 16) === 0x115c &&
    parseInt(first[2], 16) === 0xa1e0
  );
}

/**
 * @param {string} host
 * @returns {boolean}
 */
export function isTailnetHost(host) {
  const h = normalizeHostname(host);
  return h.endsWith(".ts.net") || isTailscaleIpv6Host(h);
}

/**
 * @param {string} host
 * @returns {boolean}
 */
export function isSharedAddressSpaceHost(host) {
  const v4 = parseIpv4(normalizeHostname(host));
  return v4 !== null && v4[0] === 100 && v4[1] >= 64 && v4[1] <= 127;
}

/**
 * @param {string} host
 * @returns {boolean}
 */
export function isPrivateNetworkHost(host) {
  const h = normalizeHostname(host);
  if (!h) return false;
  const v4 = parseIpv4(h);
  if (v4 !== null) {
    if (v4[0] === 10) return true;
    if (v4[0] === 172 && v4[1] >= 16 && v4[1] <= 31) return true;
    if (v4[0] === 192 && v4[1] === 168) return true;
    if (v4[0] === 169 && v4[1] === 254) return true;
    if (v4[0] === 198 && (v4[1] === 18 || v4[1] === 19)) return true;
    return false;
  }
  if (h.includes(":")) {
    const firstHex = parseInt(h.split(":")[0], 16);
    if (!Number.isNaN(firstHex)) {
      if ((firstHex & 0xfe00) === 0xfc00) return true;
      if ((firstHex & 0xffc0) === 0xfe80) return true;
    }
    return false;
  }
  if (h.endsWith(".local") || h === "home.arpa" || h.endsWith(".home.arpa")) return true;
  return !h.includes(".");
}

/**
 * @param {string} hostname
 * @param {string | null | undefined} [network]
 * @returns {RouteKind}
 */
export function directAddressKind(hostname, network) {
  const h = normalizeHostname(hostname);
  if (isLocalLoopbackHost(h)) return "loopback";
  if (network === "tailscale" || isTailnetHost(h)) return "tailnet";
  if (isSharedAddressSpaceHost(h)) return "vpn";
  if (isPrivateNetworkHost(h)) return "lan";
  return "public";
}
