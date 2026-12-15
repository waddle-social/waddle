import { readLimitedBody } from "@/lib/composer-paste/read-limited-body";
import { MAX_THUMBNAIL_BYTES } from "./attachment-thumbnails";
import { markSensitiveUrlForTelemetry } from "@/lib/telemetry";
import type { EncryptedFileHash, WaddleEncryptedFile } from "./extensions/encrypted-file";

const AES_GCM_NAME = "AES-GCM";
const AES_GCM_IV_BYTES = 12;
const AES_128_GCM_CIPHER = "urn:xmpp:ciphers:aes-128-gcm-nopadding:0";
const AES_256_GCM_CIPHER = "urn:xmpp:ciphers:aes-256-gcm-nopadding:0";
const SHA_256 = "sha-256";

interface PreparedEncryptedAttachmentUpload {
  uploadFile: File;
  encrypted: WaddleEncryptedFile;
  originalName: string;
  originalMediaType: string;
  originalSize: number;
  /**
   * XEP-0448-mandated plaintext content hashes for the `<file/>`
   * metadata (distinct from the ciphertext hash inside `<encrypted/>`).
   */
  plaintextHashes: EncryptedFileHash[];
}

interface EncryptedAttachmentDescriptor {
  url: string;
  name?: string;
  mediaType?: string;
  /** Declared `<size/>` of the plaintext file (XEP-0446). */
  size?: number;
  /** XEP-0300 plaintext `<hash/>` values from the file metadata. */
  hashes?: EncryptedFileHash[];
  encrypted?: WaddleEncryptedFile;
}

function requireSubtleCrypto(): SubtleCrypto {
  if (!globalThis.crypto?.subtle) {
    throw new Error("Encrypted attachments require Web Crypto support.");
  }
  return globalThis.crypto.subtle;
}

function fileName(file: File | Blob): string {
  return file instanceof File ? file.name : `image-${Date.now()}.png`;
}

function fileMediaType(file: File | Blob): string {
  return file.type || "application/octet-stream";
}

function encryptedUploadName(name: string): string {
  return name.endsWith(".enc") ? name : `${name}.enc`;
}

function bytesToBase64(bytes: Uint8Array): string {
  let binary = "";
  const chunkSize = 0x8000;
  for (let i = 0; i < bytes.length; i += chunkSize) {
    binary += String.fromCharCode(...bytes.subarray(i, i + chunkSize));
  }
  return btoa(binary);
}

function base64ToBytes(value: string): Uint8Array {
  const binary = atob(value);
  const out = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) {
    out[i] = binary.charCodeAt(i);
  }
  return out;
}

function toArrayBuffer(bytes: Uint8Array): ArrayBuffer {
  return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) as ArrayBuffer;
}

async function sha256Base64(data: BufferSource): Promise<string> {
  const subtle = requireSubtleCrypto();
  const digest = await subtle.digest("SHA-256", data);
  return bytesToBase64(new Uint8Array(digest));
}

function sourceUrls(descriptor: EncryptedAttachmentDescriptor): string[] {
  const encryptedSources = descriptor.encrypted?.sources?.filter((value) => value.length > 0) ?? [];
  return encryptedSources.length > 0 ? encryptedSources : [descriptor.url];
}

function encryptionCacheKey(descriptor: EncryptedAttachmentDescriptor): string {
  const encrypted = descriptor.encrypted;
  if (!encrypted) return descriptor.url;
  // Both the in-flight and completed result depend on the plaintext metadata.
  return JSON.stringify([
    descriptor.url,
    descriptor.mediaType,
    descriptor.size,
    descriptor.hashes,
    encrypted,
  ]);
}

function validateCipherKeyLength(cipher: string, keyBytes: Uint8Array): void {
  if (cipher === AES_128_GCM_CIPHER && keyBytes.byteLength !== 16) {
    throw new Error("Encrypted attachment metadata does not contain a valid AES-128 key.");
  }
  if (cipher === AES_256_GCM_CIPHER && keyBytes.byteLength !== 32) {
    throw new Error("Encrypted attachment metadata does not contain a valid AES-256 key.");
  }
}

export function hasEncryptedAttachmentMetadata(
  attachment: EncryptedAttachmentDescriptor,
): attachment is EncryptedAttachmentDescriptor & { encrypted: WaddleEncryptedFile } {
  return !!attachment.encrypted?.cipher && !!attachment.encrypted?.keyB64 && !!attachment.encrypted?.ivB64;
}

export function encryptedAttachmentKey(attachment: EncryptedAttachmentDescriptor, options?: { thumbnail?: boolean }): string {
  return (options?.thumbnail ? "thumbnail:" : "") + encryptionCacheKey(attachment);
}

export async function prepareEncryptedAttachmentUpload(
  file: File | Blob,
): Promise<PreparedEncryptedAttachmentUpload> {
  const subtle = requireSubtleCrypto();
  const originalName = fileName(file);
  const originalMediaType = fileMediaType(file);
  const originalSize = file.size;
  const clearBytes = await file.arrayBuffer();
  const iv = globalThis.crypto.getRandomValues(new Uint8Array(AES_GCM_IV_BYTES));
  const rawKey = globalThis.crypto.getRandomValues(new Uint8Array(32));
  const cryptoKey = await subtle.importKey("raw", toArrayBuffer(rawKey), { name: AES_GCM_NAME }, false, ["encrypt"]);
  const encryptedBytes = await subtle.encrypt({ name: AES_GCM_NAME, iv: toArrayBuffer(iv) }, cryptoKey, clearBytes);
  const encryptedBlob = new File(
    [encryptedBytes],
    encryptedUploadName(originalName),
    { type: "application/octet-stream" },
  );
  const hashB64 = await sha256Base64(encryptedBytes);
  const plaintextHashB64 = await sha256Base64(clearBytes);

  return {
    uploadFile: encryptedBlob,
    encrypted: {
      cipher: AES_256_GCM_CIPHER,
      keyB64: bytesToBase64(rawKey),
      ivB64: bytesToBase64(iv),
      hashes: [{ algo: SHA_256, valueB64: hashB64 }],
    },
    originalName,
    originalMediaType,
    originalSize,
    plaintextHashes: [{ algo: SHA_256, valueB64: plaintextHashB64 }],
  };
}

async function decryptCiphertext(
  ciphertext: ArrayBuffer,
  encrypted: WaddleEncryptedFile,
): Promise<ArrayBuffer> {
  const subtle = requireSubtleCrypto();
  const keyBytes = base64ToBytes(encrypted.keyB64);
  const ivBytes = base64ToBytes(encrypted.ivB64);
  validateCipherKeyLength(encrypted.cipher, keyBytes);

  const sha256Hashes = encrypted.hashes?.filter((hash) => hash.algo.toLowerCase() === SHA_256) ?? [];
  if (sha256Hashes.length > 0) {
    const actualHash = await sha256Base64(ciphertext);
    if (!sha256Hashes.some((hash) => hash.valueB64 === actualHash)) {
      throw new Error("Encrypted attachment integrity check failed.");
    }
  }

  const cryptoKey = await subtle.importKey("raw", toArrayBuffer(keyBytes), { name: AES_GCM_NAME }, false, ["decrypt"]);
  return subtle.decrypt({ name: AES_GCM_NAME, iv: toArrayBuffer(ivBytes) }, cryptoKey, ciphertext);
}

/**
 * XEP-0448: "If the resulting file is larger than the number of bytes
 * specified in the <size/> metadata element, the additional bytes are cut off."
 */
function truncateToDeclaredSize(plaintext: ArrayBuffer, size: number | undefined): ArrayBuffer {
  if (typeof size !== "number" || !Number.isSafeInteger(size) || size < 0) return plaintext;
  return plaintext.byteLength > size ? plaintext.slice(0, size) : plaintext;
}

/**
 * XEP-0447: the receiver SHOULD verify that the `<hash/>` of the announced
 * file matches the obtained file before presenting it. Only sha-256 is
 * supported; other algorithms are skipped, and the check applies when at
 * least one sha-256 hash is announced.
 */
async function verifyPlaintextHashes(
  plaintext: ArrayBuffer,
  hashes: EncryptedFileHash[] | undefined,
): Promise<void> {
  const sha256Hashes = hashes?.filter((hash) => hash.algo.toLowerCase() === SHA_256) ?? [];
  if (sha256Hashes.length === 0) return;
  const actualHash = await sha256Base64(plaintext);
  if (!sha256Hashes.some((hash) => hash.valueB64 === actualHash)) {
    throw new Error("Attachment integrity check failed.");
  }
}

const inFlightDecryptionCache = new Map<string, Promise<Blob>>();
// A row can disappear before its turn. Keep waiting subscribers separate
// from active work so unmount never aborts another row's shared download.
const MAX_ACTIVE_PREVIEWS = 4;
const waitingPreviews = new Map<string, Set<() => void>>();

export function scheduleEncryptedPreview(key: string, start: () => void): (() => void) | undefined {
  if (inFlightDecryptionCache.size < MAX_ACTIVE_PREVIEWS || inFlightDecryptionCache.has(key) || decryptedBlobs.has(key)) {
    start();
    return;
  }
  const subscribers = waitingPreviews.get(key) ?? new Set();
  subscribers.add(start);
  waitingPreviews.set(key, subscribers);
  return () => {
    subscribers.delete(start);
    if (!subscribers.size && waitingPreviews.get(key) === subscribers) waitingPreviews.delete(key);
  };
}

function resumePreviews(): void {
  for (const [key, subscribers] of waitingPreviews) {
    if (inFlightDecryptionCache.size >= MAX_ACTIVE_PREVIEWS) break;
    waitingPreviews.delete(key);
    for (const start of subscribers) start();
  }
}

// Rows own their object URLs. Only verified bytes survive a row unmount.
const decryptedBlobs = new Map<string, Blob>();
const MAX_CACHE_BYTES = 32 * 1024 * 1024;
const MAX_CACHE_ENTRIES = 64;
let cachedBytes = 0;

export function clearEncryptedAttachmentCache(): void {
  waitingPreviews.clear();
  inFlightDecryptionCache.clear();
  decryptedBlobs.clear();
  cachedBytes = 0;
}

function rememberBlob(key: string, blob: Blob): void {
  if (blob.size > MAX_CACHE_BYTES) return;
  decryptedBlobs.set(key, blob);
  cachedBytes += blob.size;
  for (const [oldest, entry] of decryptedBlobs) {
    if (cachedBytes <= MAX_CACHE_BYTES && decryptedBlobs.size <= MAX_CACHE_ENTRIES) break;
    decryptedBlobs.delete(oldest);
    cachedBytes -= entry.size;
  }
}

export async function decryptEncryptedAttachment(
  attachment: EncryptedAttachmentDescriptor & { encrypted: WaddleEncryptedFile },
  options?: { thumbnail?: boolean },
): Promise<Blob> {
  const cacheKey = encryptedAttachmentKey(attachment, options);
  const cached = decryptedBlobs.get(cacheKey);
  if (cached) {
    decryptedBlobs.delete(cacheKey);
    decryptedBlobs.set(cacheKey, cached);
    return cached;
  }
  const existing = inFlightDecryptionCache.get(cacheKey);
  if (existing) return existing;

  const task = (async () => {
    let lastError: unknown;
    for (const url of sourceUrls(attachment)) {
      try {
        markSensitiveUrlForTelemetry(url);
        const response = await fetch(url);
        if (!response.ok) {
          throw new Error(`Failed to fetch encrypted attachment with HTTP ${response.status}`);
        }
        const ciphertext = options?.thumbnail
          ? (await readLimitedBody(response, MAX_THUMBNAIL_BYTES + 16))?.buffer
          : await response.arrayBuffer();
        if (!ciphertext) throw new Error("Thumbnail exceeds the size limit");
        const decrypted = await decryptCiphertext(ciphertext, attachment.encrypted);
        const plaintext = truncateToDeclaredSize(decrypted, attachment.size);
        await verifyPlaintextHashes(plaintext, attachment.hashes);
        const blob = new Blob([plaintext], { type: attachment.mediaType || "application/octet-stream" });
        if (options?.thumbnail) {
          const image = await createImageBitmap(blob);
          const valid = image.width <= 1024 && image.height <= 1024;
          image.close();
          if (!valid) throw new Error("Invalid thumbnail dimensions");
        }
        return blob;
      } catch (error) {
        lastError = error;
      }
    }
    throw lastError ?? new Error("Unable to fetch encrypted attachment.");
  })();

  inFlightDecryptionCache.set(cacheKey, task);
  // A direct download bypassed the queue. Share it with waiting rows.
  const waiting = waitingPreviews.get(cacheKey);
  if (waiting) {
    waitingPreviews.delete(cacheKey);
    for (const start of waiting) start();
  }
  try {
    const blob = await task;
    // A previous account's request can finish after the cache was cleared.
    if (inFlightDecryptionCache.get(cacheKey) === task) rememberBlob(cacheKey, blob);
    return blob;
  } finally {
    if (inFlightDecryptionCache.get(cacheKey) === task) {
      inFlightDecryptionCache.delete(cacheKey);
      resumePreviews();
    }
  }
}
