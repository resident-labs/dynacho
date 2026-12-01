import { describe, expect, it } from "vitest";
import { decryptSecret, encryptSecret, newSigningKeyJwk } from "../src/crypto";
import { base32Decode, base32Encode, formatBase32, hotp, newTotpSecret, otpauthUri, qrDataUrl, totpAt, verifyTotp } from "../src/totp";

const enc = new TextEncoder();

describe("totp crypto and RFC 6238", () => {
  it("matches RFC 6238 Appendix B SHA-1 test vectors", async () => {
    const secret = enc.encode("12345678901234567890");
    const vectors: [number, string, string][] = [
      [59, "94287082", "287082"],
      [1111111109, "07081804", "081804"],
      [1111111111, "14050471", "050471"],
      [1234567890, "89005924", "005924"],
      [2000000000, "69279037", "279037"],
      [20000000000, "65353130", "353130"],
    ];
    for (const [sec, expected8, expected6] of vectors) {
      expect(await totpAt(secret, sec * 1000, 30, 8)).toBe(expected8);
      expect(await totpAt(secret, sec * 1000, 30, 6)).toBe(expected6);
    }
  });

  it("round-trips RFC 4648 Base32 and formats secrets in 4-char groups", () => {
    // RFC 4648 Section 10 test vectors (without padding).
    expect(base32Encode(enc.encode(""))).toBe("");
    expect(base32Encode(enc.encode("f"))).toBe("MY");
    expect(base32Encode(enc.encode("fo"))).toBe("MZXQ");
    expect(base32Encode(enc.encode("foo"))).toBe("MZXW6");
    expect(base32Encode(enc.encode("foob"))).toBe("MZXW6YQ");
    expect(base32Encode(enc.encode("fooba"))).toBe("MZXW6YTB");
    expect(base32Encode(enc.encode("foobar"))).toBe("MZXW6YTBOI");

    const { bytes, base32 } = newTotpSecret();
    expect(bytes).toHaveLength(20);
    expect(base32).toHaveLength(32);
    expect(base32).toMatch(/^[A-Z2-7]{32}$/);
    expect(base32Decode(base32)).toEqual(bytes);
    expect(base32Decode(formatBase32(base32).toLowerCase() + "===")).toEqual(bytes);
    expect(formatBase32("ABCDEFGH")).toBe("ABCD EFGH");
    expect(() => base32Decode("INVALID!0189")).toThrow("bad base32");
  });

  it("builds otpauth URI and SVG QR data URL with white background", () => {
    const uri = otpauthUri("Resident Labs Connect", "Aria", "JBSWY3DPEHPK3PXP");
    expect(uri).toBe("otpauth://totp/Resident%20Labs%20Connect:Aria?secret=JBSWY3DPEHPK3PXP&issuer=Resident%20Labs%20Connect&algorithm=SHA1&digits=6&period=30");
    const url = qrDataUrl(uri);
    expect(url.startsWith("data:image/svg+xml;base64,")).toBe(true);
    const svg = atob(url.slice("data:image/svg+xml;base64,".length));
    expect(svg).toContain("<svg");
    expect(svg).toContain('fill="#ffffff"');
    expect(svg).toContain('fill="#000000"');
  });

  it("verifies within +/-1 step window, normalizes input, and rejects replay or older steps", async () => {
    const secret = enc.encode("12345678901234567890");
    const step = 1000;
    const nowMs = step * 30_000 + 5_000;
    const prev = await hotp(secret, step - 1);
    const curr = await hotp(secret, step);
    const next = await hotp(secret, step + 1);
    const tooOld = await hotp(secret, step - 2);

    expect(await verifyTotp(secret, `${prev.slice(0, 3)} ${prev.slice(3)}`, -1, nowMs)).toEqual({ ok: true, step: step - 1 });
    expect(await verifyTotp(secret, `${curr.slice(0, 3)}-${curr.slice(3)}`, step - 1, nowMs)).toEqual({ ok: true, step });
    expect(await verifyTotp(secret, next, step, nowMs)).toEqual({ ok: true, step: step + 1 });

    // Same step or older step is rejected.
    expect(await verifyTotp(secret, curr, step, nowMs)).toEqual({ ok: false });
    expect(await verifyTotp(secret, prev, step, nowMs)).toEqual({ ok: false });
    expect(await verifyTotp(secret, tooOld, -1, nowMs)).toEqual({ ok: false });
    expect(await verifyTotp(secret, "12345", -1, nowMs)).toEqual({ ok: false });
    expect(await verifyTotp(secret, "abcdef", -1, nowMs)).toEqual({ ok: false });
  });

  it("encrypts and decrypts secrets at rest and supports key rotation via kid", async () => {
    const k1 = await newSigningKeyJwk("k1");
    const k2 = await newSigningKeyJwk("k2");
    const keysV1 = JSON.stringify([k1]);
    const keysV2 = JSON.stringify([k2, k1]);

    const secret = newTotpSecret().bytes;
    const enc1 = await encryptSecret(keysV1, "totp:usr_1", secret);
    expect(enc1.kid).toBe("k1");
    expect(await decryptSecret(keysV1, enc1.kid, "totp:usr_1", enc1.ciphertext)).toEqual(secret);

    // After rotating to [k2, k1], old secret still decrypts via kid=k1, new secrets use kid=k2.
    expect(await decryptSecret(keysV2, enc1.kid, "totp:usr_1", enc1.ciphertext)).toEqual(secret);
    const enc2 = await encryptSecret(keysV2, "totp:usr_2", secret);
    expect(enc2.kid).toBe("k2");
    expect(await decryptSecret(keysV2, enc2.kid, "totp:usr_2", enc2.ciphertext)).toEqual(secret);

    // Wrong AAD or unknown kid fails decryption.
    await expect(decryptSecret(keysV2, enc1.kid, "totp:usr_other", enc1.ciphertext)).rejects.toThrow();
    await expect(decryptSecret(JSON.stringify([k2]), enc1.kid, "totp:usr_1", enc1.ciphertext)).rejects.toThrow();
  });
});
