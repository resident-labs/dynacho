// RFC 6238 / RFC 4226 TOTP (HMAC-SHA1, 6 digits, 30-second step) and
// RFC 4648 Base32, plus server-side SVG QR data URL generation via uqr.

import { renderSVG } from "uqr";
import { timingSafeEqual } from "./crypto";

export const TOTP_PERIOD = 30;
export const TOTP_DIGITS = 6;
export const TOTP_SECRET_BYTES = 20;

const BASE32 = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

export function base32Encode(bytes: Uint8Array): string {
  let out = "";
  let bits = 0;
  let val = 0;
  for (const b of bytes) {
    val = (val << 8) | b;
    bits += 8;
    while (bits >= 5) {
      out += BASE32[(val >>> (bits - 5)) & 31];
      bits -= 5;
    }
  }
  if (bits > 0) out += BASE32[(val << (5 - bits)) & 31];
  return out;
}

export function base32Decode(s: string): Uint8Array<ArrayBuffer> {
  const clean = s.toUpperCase().replace(/[\s-]/g, "").replace(/=+$/, "");
  const out: number[] = [];
  let bits = 0;
  let val = 0;
  for (let i = 0; i < clean.length; i++) {
    const idx = BASE32.indexOf(clean[i]);
    if (idx < 0) throw new Error("bad base32");
    val = (val << 5) | idx;
    bits += 5;
    if (bits >= 8) {
      out.push((val >>> (bits - 8)) & 0xff);
      bits -= 8;
    }
  }
  return new Uint8Array(out);
}

export function formatBase32(secretBase32: string): string {
  return secretBase32.replace(/(.{4})(?=.)/g, "$1 ");
}

export function newTotpSecret(): { bytes: Uint8Array<ArrayBuffer>; base32: string } {
  const bytes = crypto.getRandomValues(new Uint8Array(TOTP_SECRET_BYTES));
  return { bytes, base32: base32Encode(bytes) };
}

export function otpauthUri(issuer: string, account: string, secretBase32: string): string {
  const iss = encodeURIComponent(issuer);
  const acc = encodeURIComponent(account);
  return `otpauth://totp/${iss}:${acc}?secret=${secretBase32}&issuer=${iss}&algorithm=SHA1&digits=${TOTP_DIGITS}&period=${TOTP_PERIOD}`;
}

export function qrDataUrl(uri: string): string {
  const svg = renderSVG(uri, { border: 4, ecc: "M", whiteColor: "#ffffff", blackColor: "#000000" });
  return "data:image/svg+xml;base64," + btoa(svg);
}

export async function hotp(secretBytes: Uint8Array<ArrayBuffer>, counter: number, digits = TOTP_DIGITS): Promise<string> {
  const buf = new ArrayBuffer(8);
  const view = new DataView(buf);
  view.setUint32(0, Math.floor(counter / 0x1_0000_0000), false);
  view.setUint32(4, counter >>> 0, false);
  const key = await crypto.subtle.importKey("raw", secretBytes, { name: "HMAC", hash: "SHA-1" }, false, ["sign"]);
  const mac = new Uint8Array(await crypto.subtle.sign("HMAC", key, buf));
  const offset = mac[mac.length - 1] & 0x0f;
  const bin =
    ((mac[offset] & 0x7f) << 24) |
    ((mac[offset + 1] & 0xff) << 16) |
    ((mac[offset + 2] & 0xff) << 8) |
    (mac[offset + 3] & 0xff);
  return String(bin % 10 ** digits).padStart(digits, "0");
}

export async function totpAt(secretBytes: Uint8Array<ArrayBuffer>, nowMs = Date.now(), period = TOTP_PERIOD, digits = TOTP_DIGITS): Promise<string> {
  return hotp(secretBytes, Math.floor(nowMs / 1000 / period), digits);
}

export async function verifyTotp(
  secretBytes: Uint8Array<ArrayBuffer>,
  code: string,
  lastStep: number,
  nowMs = Date.now(),
): Promise<{ ok: true; step: number } | { ok: false }> {
  const clean = code.replace(/[\s-]/g, "");
  if (!/^\d{6}$/.test(clean)) return { ok: false };
  const step = Math.floor(nowMs / 1000 / TOTP_PERIOD);
  let matchedStep = -1;
  for (const s of [step - 1, step, step + 1]) {
    if (s < 0) continue;
    const expected = await hotp(secretBytes, s, TOTP_DIGITS);
    if (timingSafeEqual(clean, expected)) matchedStep = s;
  }
  if (matchedStep < 0 || matchedStep <= lastStep) return { ok: false };
  return { ok: true, step: matchedStep };
}
