import { afterEach, describe, expect, mock, test } from "bun:test";
import {
  clearEncryptedAttachmentCache,
  decryptEncryptedAttachment,
  prepareEncryptedAttachmentUpload,
} from "../src/lib/xmpp/encrypted-attachments";

const originalFetch = globalThis.fetch;

afterEach(() => {
  clearEncryptedAttachmentCache();
  globalThis.fetch = originalFetch;
});

async function previewFixture(size = 16) {
  const prepared = await prepareEncryptedAttachmentUpload(new Blob([new Uint8Array(size)]));
  const ciphertext = await prepared.uploadFile.arrayBuffer();
  globalThis.fetch = mock(async () => new Response(ciphertext)) as typeof fetch;
  return { url: "https://files.example.com/photo.enc", encrypted: prepared.encrypted };
}

describe("encrypted attachment runtime", () => {
  test("shares pending and completed downloads until the account changes", async () => {
    const file = await previewFixture();
    const [first, second] = await Promise.all([decryptEncryptedAttachment(file), decryptEncryptedAttachment(file)]);
    expect(second).toBe(first);
    expect(await decryptEncryptedAttachment(file)).toBe(first);
    expect(globalThis.fetch).toHaveBeenCalledTimes(1);
    clearEncryptedAttachmentCache();
    expect(await decryptEncryptedAttachment(file)).not.toBe(first);
    expect(globalThis.fetch).toHaveBeenCalledTimes(2);
  });

  test("an old session cannot repopulate the cache after logout", async () => {
    const file = await previewFixture();
    const old = decryptEncryptedAttachment(file);
    clearEncryptedAttachmentCache();
    await old;
    await decryptEncryptedAttachment(file);
    expect(globalThis.fetch).toHaveBeenCalledTimes(2);
  });

  test("keeps the most recently viewed 64 previews", async () => {
    const file = await previewFixture();
    const load = (index: number) => decryptEncryptedAttachment({ ...file, url: file.url + index });
    const first = await load(0);
    const second = await load(1);
    for (let i = 2; i < 64; i++) await load(i);
    expect(await load(0)).toBe(first);
    await load(64);
    expect(await load(0)).toBe(first);
    expect(await load(1)).not.toBe(second);
  });

  test("evicts old previews when decrypted bytes exceed 32 MiB", async () => {
    const file = await previewFixture(8 * 1024 * 1024);
    await decryptEncryptedAttachment(file);
    for (let i = 1; i < 4; i++) await decryptEncryptedAttachment({ ...file, url: file.url + i });
    await decryptEncryptedAttachment({ ...file, url: file.url + 4, size: 1 });
    await decryptEncryptedAttachment(file);
    expect(globalThis.fetch).toHaveBeenCalledTimes(6);
  });

  test("encrypts uploads and decrypts them back into the original bytes", async () => {
    const original = new File(["hello encrypted world"], "note.txt", { type: "text/plain" });
    const prepared = await prepareEncryptedAttachmentUpload(original);
    const encryptedUrl = "https://files.example.com/note.txt.enc";
    const ciphertext = await prepared.uploadFile.arrayBuffer();

    globalThis.fetch = mock(async (input: RequestInfo | URL) => {
      expect(input.toString()).toBe(encryptedUrl);
      return new Response(ciphertext, {
        status: 200,
        headers: { "Content-Type": "application/octet-stream" },
      });
    }) as typeof fetch;

    const decrypted = await decryptEncryptedAttachment({
      url: encryptedUrl,
      mediaType: prepared.originalMediaType,
      encrypted: {
        ...prepared.encrypted,
        sources: [encryptedUrl],
      },
    });

    expect(await decrypted.text()).toBe("hello encrypted world");
    expect(decrypted.type).toStartWith("text/plain");
  });

  test("advertises the plaintext sha-256 for the XEP-0448 file metadata", async () => {
    const original = new File(["hello encrypted world"], "note.txt", { type: "text/plain" });
    const prepared = await prepareEncryptedAttachmentUpload(original);

    const digest = await crypto.subtle.digest("SHA-256", await original.arrayBuffer());
    const expectedB64 = btoa(String.fromCharCode(...new Uint8Array(digest)));

    // XEP-0448 §2.1: at least one plaintext <hash/> is REQUIRED in the
    // <file/> metadata; it must differ from the ciphertext hash inside
    // <encrypted/> (they digest different bytes).
    expect(prepared.plaintextHashes).toEqual([{ algo: "sha-256", valueB64: expectedB64 }]);
    expect(prepared.encrypted.hashes?.[0]?.valueB64).not.toBe(expectedB64);
  });

  test("rejects encrypted payloads that fail the advertised hash check", async () => {
    const original = new File(["hello encrypted world"], "note.txt", { type: "text/plain" });
    const prepared = await prepareEncryptedAttachmentUpload(original);
    const encryptedUrl = "https://files.example.com/note.txt.enc";
    const ciphertext = await prepared.uploadFile.arrayBuffer();

    globalThis.fetch = mock(async () => new Response(ciphertext, { status: 200 })) as typeof fetch;

    await expect(
      decryptEncryptedAttachment({
        url: encryptedUrl,
        mediaType: prepared.originalMediaType,
        encrypted: {
          ...prepared.encrypted,
          hashes: [{ algo: "sha-256", valueB64: "ZmFrZQ==" }],
          sources: [encryptedUrl],
        },
      }),
    ).rejects.toThrow("integrity check failed");
  });

  test("cuts decrypted bytes beyond the declared size", async () => {
    const original = new File(["hello encrypted world"], "note.txt", { type: "text/plain" });
    const prepared = await prepareEncryptedAttachmentUpload(original);
    const encryptedUrl = "https://files.example.com/note.txt.enc";
    const ciphertext = await prepared.uploadFile.arrayBuffer();
    globalThis.fetch = mock(async () => new Response(ciphertext, { status: 200 })) as typeof fetch;

    const decrypted = await decryptEncryptedAttachment({
      url: encryptedUrl,
      mediaType: prepared.originalMediaType,
      size: 5,
      encrypted: { ...prepared.encrypted, sources: [encryptedUrl] },
    });
    expect(await decrypted.text()).toBe("hello");
  });

  test("verifies the plaintext hash before presenting the file", async () => {
    const original = new File(["hello encrypted world"], "note.txt", { type: "text/plain" });
    const prepared = await prepareEncryptedAttachmentUpload(original);
    const encryptedUrl = "https://files.example.com/note.txt.enc";
    const ciphertext = await prepared.uploadFile.arrayBuffer();
    globalThis.fetch = mock(async () => new Response(ciphertext, { status: 200 })) as typeof fetch;
    const descriptor = {
      url: encryptedUrl,
      mediaType: prepared.originalMediaType,
      encrypted: { ...prepared.encrypted, sources: [encryptedUrl] },
    };

    const ok = await decryptEncryptedAttachment({ ...descriptor, hashes: prepared.plaintextHashes });
    expect(await ok.text()).toBe("hello encrypted world");

    // The same URL can have different advertised metadata.
    await decryptEncryptedAttachment(descriptor);
    expect((await decryptEncryptedAttachment({ ...descriptor, size: 3 })).size).toBe(3);
    expect((await decryptEncryptedAttachment({ ...descriptor, size: 3, mediaType: "image/png" })).type).toBe("image/png");
    await expect(
      decryptEncryptedAttachment({
        ...descriptor,
        hashes: [{ algo: "sha-256", valueB64: "ZmFrZQ==" }],
      }),
    ).rejects.toThrow("integrity check failed");
  });
});
