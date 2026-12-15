import { afterEach, describe, expect, test } from "bun:test";
import { buildWasmSendOptions, dmMessageFromArchived, roomMessageFromArchived } from "@/lib/xmpp/wasm-message-codecs";
import { clearEncryptedAttachmentCache, decryptEncryptedAttachment, prepareEncryptedAttachmentUpload } from "@/lib/xmpp/encrypted-attachments";
import type { WasmArchivedMessage, WasmSharedFile } from "@/lib/xmpp/wasm-types";
import type { OutboundFileAttachment } from "@/lib/xmpp/send-types";
import { encryptedThumbnail, makeThumbnail, MAX_THUMBNAIL_BYTES } from "@/lib/xmpp/attachment-thumbnails";

const originalFetch = globalThis.fetch;
afterEach(() => {
  globalThis.fetch = originalFetch;
  clearEncryptedAttachmentCache();
});

async function encryptedFile(name: string) {
  const url = "https://files.example/" + name + ".enc";
  const prepared = await prepareEncryptedAttachmentUpload(new File([name], name, { type: "image/png" }));
  const file: OutboundFileAttachment = {
    name, url, mediaType: "image/png", size: prepared.originalSize, disposition: "inline",
    hashes: prepared.plaintextHashes, encrypted: { ...prepared.encrypted, sources: [url] },
  };
  return { file, ciphertext: prepared.uploadFile };
}

function stanza(files: WasmSharedFile[]) {
  return {
    mam_id: "archive", id: "m", from: "room@muc.example/bob", to: "alice@example",
    message_type: "groupchat", timestamp: "2026-03-01T10:00:00Z", body: "", shared_files: files,
    is_muc: true, markup_spans: [], reaction_emojis: [], mention_uris: [], references: [], is_sticker: false,
  } as WasmArchivedMessage;
}

test("a large preview is reduced without decoding the original again", async () => {
  const globals = globalThis as unknown as Record<string, unknown>;
  const { document, createImageBitmap } = globals;
  let decodes = 0;
  try {
    globals.createImageBitmap = async () => {
      decodes++;
      return { width: 1600, height: 1200, close() {} };
    };
    globals.document = {
      createElement: () => ({
        width: 0, height: 0,
        getContext: () => ({ drawImage() {} }),
        toBlob(send: (blob: Blob) => void, type: string) {
          send(new Blob([new Uint8Array(this.width * this.height)], { type }));
        },
      }),
    };
    const file = new Blob([new Uint8Array(100000)], { type: "image/png" });
    const result = await makeThumbnail(file);
    expect(decodes).toBe(1);
    expect(result?.previewWidth).toBe(240);
    expect(result?.previewHeight).toBe(180);
    expect(result?.thumbnail.size).toBeLessThan(file.size);
    expect(await makeThumbnail(new Blob(["tiny"], { type: "image/png" }))).toBeUndefined();
  } finally {
    Object.assign(globals, { document, createImageBitmap });
  }
});

describe("XEP-0264 thumbnail resolution", () => {
  test("one encrypted share carries the preview in metadata for live and archived messages", async () => {
    const { file } = await encryptedFile("original");
    const { file: preview, ciphertext } = await encryptedFile("thumb");
    const { keyB64, ivB64 } = preview.encrypted!;
    const url = preview.url + "?token=a%2Fb&expires=123";
    const thumbnail = encryptedThumbnail(url, preview.mediaType, 240, 180, keyB64, ivB64)!;
    const files = buildWasmSendOptions({ files: [{ ...file, thumbnail }] }, 0).shared_files!;
    expect(files).toHaveLength(1);
    expect(files[0]!.thumbnails).toHaveLength(1);
    const secret = Buffer.concat([Buffer.from(ivB64, "base64"), Buffer.from(keyB64, "base64")]);
    expect(files[0]!.thumbnails![0]!.uri).toBe("aesgcm://" + url.slice(8) + "#" + secret.toString("hex"));
    expect(files[0]!.encrypted!.key_b64).not.toBe(keyB64);
    expect(files[0]!.encrypted!.iv_b64).not.toBe(ivB64);
    expect(files[0]!.encrypted!.sources).toEqual([file.url]);
    const message = stanza(files);
    for (const source of ["live", "archive"] as const) {
      expect(roomMessageFromArchived(message, source)?.sharedFiles).toEqual([{ ...file, thumbnail }]);
      const dm = { ...message, message_type: "chat", from: "bob@example/desktop", is_muc: false };
      expect(dmMessageFromArchived(dm, "alice@example", source)?.sharedFiles).toEqual([{ ...file, thumbnail }]);
    }
    const received = roomMessageFromArchived(message)!.sharedFiles![0]!.thumbnail!;
    const requests: string[] = [];
    globalThis.fetch = (async (input: string) => {
      requests.push(input);
      return new Response(ciphertext);
    }) as typeof fetch;
    const globals = globalThis as unknown as Record<string, unknown>;
    const { createImageBitmap } = globals;
    try {
      globals.createImageBitmap = async () => ({ width: 240, height: 180, close() {} });
      for (const descriptor of [thumbnail, received]) {
        const blob = await decryptEncryptedAttachment({ ...descriptor, encrypted: descriptor.encrypted! }, { thumbnail: true });
        expect(await blob.text()).toBe("thumb");
      }
      expect(requests).toEqual([url]);
    } finally {
      globals.createImageBitmap = createImageBitmap;
    }
    delete files[0]!.thumbnails;
    expect(roomMessageFromArchived(message)?.sharedFiles).toEqual([file]);
  });

  test("multiple originals produce exactly one share each", async () => {
    const { file } = await encryptedFile("a");
    const { file: other } = await encryptedFile("b");
    const { file: thumbnail } = await encryptedFile("thumb");
    const files = buildWasmSendOptions({ files: [{ ...file, thumbnail }, { ...other, thumbnail }] }, 0).shared_files!;
    expect(files.map(f => f.url)).toEqual([file.url, other.url]);
    expect(files.every(f => f.thumbnails?.length === 1)).toBe(true);
  });

  test("invalid or clear previews cannot downgrade an encrypted file", async () => {
    const { file } = await encryptedFile("original");
    const { file: thumbnail } = await encryptedFile("thumb");
    const files = buildWasmSendOptions({ files: [{ ...file, thumbnail }] }, 0).shared_files!;
    const hex = "ab".repeat(44);
    for (const uri of ["https://example.com/clear.png", "aesgcm://example.com/p#123",
      "aesgcm://user@example.com/p#" + hex, "aesgcm:///p#" + hex, "aesgcm://example.com/p##" + hex,
      "aesgcm://example.com/p#" + hex + "00", "aesgcm://example.com/p#" + "zz".repeat(44)]) {
      files[0]!.thumbnails = [{ uri, media_type: "image/png" }];
      expect(roomMessageFromArchived(stanza(files))?.sharedFiles).toEqual([file]);
    }
    for (const invalid of [{ ...thumbnail, encrypted: undefined }, { ...thumbnail, encrypted: file.encrypted },
      { ...thumbnail, url: "http://example.com/thumb" }, { ...thumbnail, url: thumbnail.url + "#secret" }]) {
      expect(() => buildWasmSendOptions({ files: [{ ...file, thumbnail: invalid }] }, 0)).toThrow();
    }
  });

  test("plain files accept HTTPS thumbnail metadata and ignore unsafe schemes", () => {
    const file = { url: "https://example.org/a", media_type: "image/png", disposition: "inline",
      thumbnails: [{ uri: "javascript:alert(1)" }, { uri: "https://example.org/p", media_type: "image/jpeg" }] };
    expect(roomMessageFromArchived(stanza([file]))?.sharedFiles?.[0]?.thumbnail?.url).toBe("https://example.org/p");
  });

  test("GCM rejects a modified preview even when the thumbnail has no hash field", async () => {
    const { file, ciphertext } = await encryptedFile("thumb");
    const { keyB64, ivB64 } = file.encrypted!;
    const preview = encryptedThumbnail(file.url, file.mediaType, 120, 80, keyB64, ivB64)!;
    const damaged = new Uint8Array(await ciphertext.arrayBuffer());
    damaged[0] = damaged[0]! ^ 1;
    globalThis.fetch = (async () => new Response(damaged)) as typeof fetch;
    await expect(decryptEncryptedAttachment({ ...preview, encrypted: preview.encrypted! }, { thumbnail: true }))
      .rejects.toMatchObject({ name: "OperationError" });
  });

  test("encrypted thumbnail streams are bounded and supplied plaintext hashes are checked", async () => {
    const { file, ciphertext } = await encryptedFile("thumb");
    const descriptor = { ...file, encrypted: file.encrypted! };
    globalThis.fetch = (async () => new Response(new Uint8Array(MAX_THUMBNAIL_BYTES + 17))) as typeof fetch;
    await expect(decryptEncryptedAttachment(descriptor, { thumbnail: true })).rejects.toThrow("size limit");
    globalThis.fetch = (async () => new Response(ciphertext)) as typeof fetch;
    const modified = { ...descriptor, hashes: [{ algo: "sha-256", valueB64: "incorrect" }] };
    await expect(decryptEncryptedAttachment(modified, { thumbnail: true })).rejects.toThrow("integrity");
  });
});
