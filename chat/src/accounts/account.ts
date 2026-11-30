/**
 * One signed-in identity: a (server origin, bare JID) pair, the same model
 * Android (`Account.kt`) and Apple (`Account.swift`) use. The `key` is the
 * stable handle for storage names, URL segments, notification tags and push
 * routing, so nothing outside this module derives identity from a JID alone
 * (two servers can hold the same user or room JID text).
 *
 * The bearer session id is not part of this record: it lives in the
 * registry's credential store (see `registry-store.ts`).
 */
export interface Account {
  /** `hex(sha256(origin + "\n" + bareJid.toLowerCase()))[0..16]`. */
  readonly key: string;
  /** Normalized https origin (loopback may be http). */
  readonly origin: string;
  readonly bareJid: string;
  /** Tile name: the JID's domain (the tenant) unless renamed. */
  readonly label: string;
  /** Per-account XMPP resource, `waddle-web-<8 hex>`. */
  readonly resource: string;
  readonly addedAt: number;
  /** The server rejected the stored session: data is kept, sign-in is needed. */
  readonly needsSignIn: boolean;
}

const KEY_HEX_CHARS = 16;

const K = new Uint32Array([
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
]);

/**
 * Synchronous SHA-256: account keys are derived in computed properties and
 * storage-key builders, where `crypto.subtle`'s async digest cannot be awaited.
 */
function sha256Hex(text: string): string {
  const message = new TextEncoder().encode(text);
  const bitLength = message.length * 8;
  const padded = new Uint8Array(((message.length + 9 + 63) >> 6) << 6);
  padded.set(message);
  padded[message.length] = 0x80;
  const view = new DataView(padded.buffer);
  view.setUint32(padded.length - 8, Math.floor(bitLength / 2 ** 32));
  view.setUint32(padded.length - 4, bitLength >>> 0);
  const h = new Uint32Array([
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
  ]);
  const w = new Uint32Array(64);
  const rotr = (value: number, bits: number) => (value >>> bits) | (value << (32 - bits));
  for (let offset = 0; offset < padded.length; offset += 64) {
    for (let i = 0; i < 16; i += 1) w[i] = view.getUint32(offset + i * 4);
    for (let i = 16; i < 64; i += 1) {
      const s0 = rotr(w[i - 15]!, 7) ^ rotr(w[i - 15]!, 18) ^ (w[i - 15]! >>> 3);
      const s1 = rotr(w[i - 2]!, 17) ^ rotr(w[i - 2]!, 19) ^ (w[i - 2]! >>> 10);
      w[i] = (w[i - 16]! + s0 + w[i - 7]! + s1) >>> 0;
    }
    let a = h[0]!, b = h[1]!, c = h[2]!, d = h[3]!, e = h[4]!, f = h[5]!, g = h[6]!, hh = h[7]!;
    for (let i = 0; i < 64; i += 1) {
      const s1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25);
      const choice = (e & f) ^ (~e & g);
      const t1 = (hh + s1 + choice + K[i]! + w[i]!) >>> 0;
      const s0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22);
      const majority = (a & b) ^ (a & c) ^ (b & c);
      const t2 = (s0 + majority) >>> 0;
      hh = g; g = f; f = e; e = (d + t1) >>> 0;
      d = c; c = b; b = a; a = (t1 + t2) >>> 0;
    }
    h[0] = (h[0]! + a) >>> 0; h[1] = (h[1]! + b) >>> 0; h[2] = (h[2]! + c) >>> 0; h[3] = (h[3]! + d) >>> 0;
    h[4] = (h[4]! + e) >>> 0; h[5] = (h[5]! + f) >>> 0; h[6] = (h[6]! + g) >>> 0; h[7] = (h[7]! + hh) >>> 0;
  }
  return Array.from(h, (word) => word.toString(16).padStart(8, "0")).join("");
}

/** Bare JID without a resource, lower-cased: the account's identity half. */
function bareAccountJid(jid: string): string {
  const slash = jid.indexOf("/");
  return (slash === -1 ? jid : jid.slice(0, slash)).toLowerCase();
}

/** `hex(sha256(origin + "\n" + bareJid.toLowerCase()))[0..16]`, shared by every Waddle client. */
export function accountKey(origin: string, bareJid: string): string {
  return sha256Hex(`${origin}\n${bareAccountJid(bareJid)}`).slice(0, KEY_HEX_CHARS);
}

const ACCOUNT_KEY_PATTERN = /^[0-9a-f]{16}$/;

export function isAccountKey(value: unknown): value is string {
  return typeof value === "string" && ACCOUNT_KEY_PATTERN.test(value);
}

/** The tenant an account belongs to: its bare JID's domain. */
function accountLabel(bareJid: string): string {
  const bare = bareAccountJid(bareJid);
  return bare.slice(bare.indexOf("@") + 1);
}

function randomHex(bytes: number): string {
  const values = new Uint8Array(bytes);
  globalThis.crypto.getRandomValues(values);
  return Array.from(values, (value) => value.toString(16).padStart(2, "0")).join("");
}

export function createAccount(origin: string, jid: string, now: number = Date.now()): Account {
  const bareJid = bareAccountJid(jid);
  return {
    key: accountKey(origin, bareJid),
    origin,
    bareJid,
    label: accountLabel(bareJid),
    resource: `waddle-web-${randomHex(4)}`,
    addedAt: now,
    needsSignIn: false,
  };
}

export function isAccount(value: unknown): value is Account {
  if (!value || typeof value !== "object") return false;
  const item = value as Record<string, unknown>;
  return isAccountKey(item.key)
    && typeof item.origin === "string" && item.origin.length > 0
    && typeof item.bareJid === "string" && item.bareJid.length > 0
    && item.key === accountKey(item.origin, item.bareJid)
    && typeof item.label === "string"
    && typeof item.resource === "string" && item.resource.length > 0
    && typeof item.addedAt === "number"
    && typeof item.needsSignIn === "boolean";
}
