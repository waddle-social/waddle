import { afterEach, describe, expect, test } from "bun:test";
import { buildWasmSendOptions, dmMessageFromArchived, roomMessageFromArchived } from "@/lib/xmpp/wasm-message-codecs";
import { clearEncryptedAttachmentCache, decryptEncryptedAttachment, prepareEncryptedAttachmentUpload } from "@/lib/xmpp/encrypted-attachments";
import type { WasmArchivedMessage, WasmSharedFile } from "@/lib/xmpp/wasm-types";
import type { OutboundFileAttachment } from "@/lib/xmpp/send-types";
import { makeThumbnail, MAX_THUMBNAIL_BYTES } from "@/lib/xmpp/attachment-thumbnails";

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
  test("an encrypted upload uses a content name and independent XEP-0448 sources in live and archived messages", async () => {
    const { file } = await encryptedFile("original");
    const { file: thumbnail } = await encryptedFile("thumb");
    const files = buildWasmSendOptions({ files: [{ ...file, thumbnail }] }, 0).shared_files!;
    expect(files).toHaveLength(2);
    expect(files[0]!.thumbnails![0]!.uri).toBe("ni:///sha-256;" + Buffer.from(thumbnail.hashes![0]!.valueB64, "base64").toString("base64url"));
    expect(files[0]!.encrypted!.key_b64).not.toBe(files[1]!.encrypted!.key_b64);
    expect(files[0]!.encrypted!.iv_b64).not.toBe(files[1]!.encrypted!.iv_b64);
    const message = stanza(files.reverse());
    for (const source of ["live", "archive"] as const) {
      expect(roomMessageFromArchived(message, source)?.sharedFiles).toEqual([{ ...file, thumbnail }]);
      const dm = { ...message, message_type: "chat", from: "bob@example/desktop", is_muc: false };
      expect(dmMessageFromArchived(dm, "alice@example", source)?.sharedFiles).toEqual([{ ...file, thumbnail }]);
    }
  });

  test("an encrypted parent cannot name a clear preview or an ambiguous file", async () => {
    const { file } = await encryptedFile("original");
    const { file: thumbnail } = await encryptedFile("thumb");
    const files = buildWasmSendOptions({ files: [{ ...file, thumbnail }] }, 0).shared_files!;
    const ambiguous = roomMessageFromArchived(stanza([...files, files[1]!]))!.sharedFiles!;
    expect(ambiguous[0]?.thumbnail).toBeUndefined();
    expect(ambiguous.slice(1).map(f => f.disposition)).toEqual(["attachment", "attachment"]);
    const oversized = { ...files[1]!, size: MAX_THUMBNAIL_BYTES + 1 };
    expect(roomMessageFromArchived(stanza([files[0]!, oversized]))?.sharedFiles?.[1]?.disposition).toBe("attachment");
    files[0]!.thumbnails = [{ uri: "https://example.com/clear.png" }];
    expect(roomMessageFromArchived(stanza([files[0]!]))?.sharedFiles?.[0]?.thumbnail).toBeUndefined();
    expect(() => buildWasmSendOptions({ files: [{ ...file, thumbnail: { ...thumbnail, encrypted: undefined } }] }, 0)).toThrow();
  });

  test("plain files accept HTTPS thumbnail metadata and ignore unsafe schemes", () => {
    const file = { url: "https://example.org/a", media_type: "image/png", disposition: "inline",
      thumbnails: [{ uri: "javascript:alert(1)" }, { uri: "https://example.org/p", media_type: "image/jpeg" }] };
    expect(roomMessageFromArchived(stanza([file]))?.sharedFiles?.[0]?.thumbnail?.url).toBe("https://example.org/p");
  });

  test("the actual encrypted thumbnail stream is bounded and the named plaintext hash is verified", async () => {
    const { file, ciphertext } = await encryptedFile("thumb");
    const descriptor = { ...file, encrypted: file.encrypted! };
    globalThis.fetch = (async () => new Response(new Uint8Array(MAX_THUMBNAIL_BYTES + 17))) as typeof fetch;
    await expect(decryptEncryptedAttachment(descriptor, { thumbnail: true })).rejects.toThrow("size limit");
    globalThis.fetch = (async () => new Response(ciphertext)) as typeof fetch;
    const modified = { ...descriptor, hashes: [{ algo: "sha-256", valueB64: "incorrect" }] };
    await expect(decryptEncryptedAttachment(modified, { thumbnail: true })).rejects.toThrow("integrity");
  });
});
