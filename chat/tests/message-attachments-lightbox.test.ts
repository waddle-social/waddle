import { afterEach, describe, expect, it, mock } from "bun:test";
import { nextTick, ref } from "vue";
import { useMessageAttachments } from "@/channels/message-attachments";
import type { TimelineMessage, TimelineSharedFile } from "@/lib/chat-ui";
import { prepareEncryptedAttachmentUpload } from "@/lib/xmpp/encrypted-attachments";

type MessageRef = Parameters<typeof useMessageAttachments>[0];

const pendingCleanups: Array<() => void> = [];

afterEach(() => {
  for (const cleanup of pendingCleanups) cleanup();
  pendingCleanups.length = 0;
});

function messageAttachments(message: MessageRef) {
  const attachments = useMessageAttachments(message);
  pendingCleanups.push(attachments.cleanup);
  return attachments;
}

function messageWithFiles(sharedFiles: TimelineSharedFile[]): TimelineMessage {
  return {
    id: "msg-1",
    author: "alice",
    body: "",
    createdAt: "2026-05-12T09:53:00Z",
    isSelf: false,
    sharedFiles,
  };
}

function messageWithBody(body: string): TimelineMessage {
  return {
    id: "msg-1",
    author: "alice",
    body,
    createdAt: "2026-05-12T09:53:00Z",
    isSelf: false,
  };
}

function imageFile(url: string, name: string): TimelineSharedFile {
  return {
    url,
    name,
    mediaType: "image/png",
    disposition: "inline",
  };
}

function pendingEncryptedImage(url: string, name: string): TimelineSharedFile {
  return {
    ...imageFile(url, name),
    encrypted: {
      cipher: "urn:xmpp:ciphers:aes-256-gcm-nopadding:0",
      keyB64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
      ivB64: "AAAAAAAAAAAAAAAA",
      sources: [url],
    },
  };
}

describe("useMessageAttachments lightbox state", () => {
  it("opens an inline image body URL in a one-image lightbox", () => {
    const gifUrl = "https://media.giphy.com/media/example/giphy.gif";
    const attachments = messageAttachments(ref(messageWithBody(` ${gifUrl} `)));

    attachments.openInlineImageLightbox();

    expect(attachments.lightboxOpen.value).toBe(true);
    expect(attachments.lightboxIndex.value).toBe(0);
    expect(attachments.lightboxImages.value).toHaveLength(1);
    expect(attachments.lightboxImages.value[0]!.url).toBe(gifUrl);
  });

  it("ignores inline image lightbox opens when the body is not an image URL", () => {
    const attachments = messageAttachments(ref(messageWithBody("hello")));

    attachments.openInlineImageLightbox();

    expect(attachments.lightboxOpen.value).toBe(false);
    expect(attachments.lightboxImages.value).toEqual([]);
  });

  it("opens a plain image gallery at the clicked image", () => {
    const first = imageFile("https://example.com/a.png", "a.png");
    const second = imageFile("https://example.com/b.png", "b.png");
    const attachments = messageAttachments(ref(messageWithFiles([first, second])));

    attachments.openLightbox(second);

    expect(attachments.lightboxOpen.value).toBe(true);
    expect(attachments.lightboxIndex.value).toBe(1);
    expect(attachments.lightboxImages.value).toHaveLength(2);
    expect(attachments.lightboxImages.value[1]!.url).toBe(second.url);
  });

  it("opens the clicked duplicate-url image instead of the first matching URL", () => {
    const first = imageFile("https://example.com/same.png", "first.png");
    const second = imageFile("https://example.com/same.png", "second.png");
    const attachments = messageAttachments(ref(messageWithFiles([first, second])));

    attachments.openLightbox(second);

    expect(attachments.lightboxOpen.value).toBe(true);
    expect(attachments.lightboxIndex.value).toBe(1);
    expect(attachments.lightboxImages.value[attachments.lightboxIndex.value]!.name).toBe("second.png");
  });

  it("closes the lightbox when the selected duplicate-url image is removed", async () => {
    const first = imageFile("https://example.com/same.png", "first.png");
    const second = imageFile("https://example.com/same.png", "second.png");
    const message = ref(messageWithFiles([first, second]));
    const attachments = messageAttachments(message);

    attachments.openLightbox(second);
    message.value = messageWithFiles([first]);
    await nextTick();

    expect(attachments.lightboxOpen.value).toBe(false);
    expect(attachments.lightboxIndex.value).toBe(0);
  });

  it("closes instead of falling back to an indistinguishable duplicate", async () => {
    const first = imageFile("https://example.com/same.png", "same.png");
    const second = imageFile("https://example.com/same.png", "same.png");
    const message = ref(messageWithFiles([first, second]));
    const attachments = messageAttachments(message);

    attachments.openLightbox(second);
    message.value = messageWithFiles([first]);
    await nextTick();

    expect(attachments.lightboxOpen.value).toBe(false);
  });

  it("keeps the selected duplicate-url image stable when earlier duplicates change", async () => {
    const inserted = imageFile("https://example.com/same.png", "inserted.png");
    const first = imageFile("https://example.com/same.png", "first.png");
    const second = imageFile("https://example.com/same.png", "second.png");
    const message = ref(messageWithFiles([first, second]));
    const attachments = messageAttachments(message);

    attachments.openLightbox(second);
    message.value = messageWithFiles([inserted, first, second]);
    await nextTick();

    expect(attachments.lightboxOpen.value).toBe(true);
    expect(attachments.lightboxImages.value[attachments.lightboxIndex.value]!.name).toBe("second.png");

    message.value = messageWithFiles([second]);
    await nextTick();

    expect(attachments.lightboxOpen.value).toBe(true);
    expect(attachments.lightboxIndex.value).toBe(0);
    expect(attachments.lightboxImages.value[0]!.name).toBe("second.png");
  });

  it("silently ignores encrypted images whose decrypted URL is not ready", () => {
    const error = console.error;
    const consoleError = mock(() => {});
    console.error = consoleError;
    try {
      const file = pendingEncryptedImage("https://example.com/encrypted.png.enc", "encrypted.png");
      const attachments = messageAttachments(ref(messageWithFiles([file])));

      attachments.openLightbox(file);

      expect(attachments.lightboxOpen.value).toBe(false);
      expect(consoleError).not.toHaveBeenCalled();
    } finally {
      console.error = error;
    }
  });

  it("excludes unresolved encrypted images without drifting the clicked index", () => {
    const plain = imageFile("https://example.com/plain.png", "plain.png");
    const encrypted = pendingEncryptedImage("https://example.com/encrypted.png.enc", "encrypted.png");
    const attachments = messageAttachments(ref(messageWithFiles([plain, encrypted])));

    attachments.openLightbox(plain);

    expect(attachments.lightboxOpen.value).toBe(true);
    expect(attachments.lightboxIndex.value).toBe(0);
    expect(attachments.lightboxImages.value).toHaveLength(1);
    expect(attachments.lightboxImages.value[0]!.url).toBe(plain.url);
  });

  it("keeps the selected image stable when earlier images become resolvable", async () => {
    const first = imageFile("https://example.com/a.png", "a.png");
    const pending = pendingEncryptedImage("https://example.com/b.png.enc", "b.png");
    const third = imageFile("https://example.com/c.png", "c.png");
    const message = ref(messageWithFiles([first, pending, third]));
    const attachments = messageAttachments(message);

    attachments.openLightbox(third);

    expect(attachments.lightboxOpen.value).toBe(true);
    expect(attachments.lightboxIndex.value).toBe(1);
    expect(attachments.lightboxImages.value[attachments.lightboxIndex.value]!.url).toBe(third.url);

    message.value = messageWithFiles([
      first,
      imageFile("https://example.com/b.png", "b.png"),
      third,
    ]);
    await nextTick();

    expect(attachments.lightboxOpen.value).toBe(true);
    expect(attachments.lightboxIndex.value).toBe(2);
    expect(attachments.lightboxImages.value[attachments.lightboxIndex.value]!.url).toBe(third.url);
  });

  it("keeps a uniquely identifiable selection stable when shared file objects are recreated", async () => {
    const message = ref(messageWithFiles([
      imageFile("https://example.com/a.png", "a.png"),
      pendingEncryptedImage("https://example.com/b.png.enc", "b.png"),
      imageFile("https://example.com/c.png", "c.png"),
    ]));
    const attachments = messageAttachments(message);

    attachments.openLightbox(message.value.sharedFiles![2]!);
    message.value = messageWithFiles([
      imageFile("https://example.com/a.png", "a.png"),
      imageFile("https://example.com/b.png", "b.png"),
      imageFile("https://example.com/c.png", "c.png"),
    ]);
    await nextTick();

    expect(attachments.lightboxOpen.value).toBe(true);
    expect(attachments.lightboxIndex.value).toBe(2);
    expect(attachments.lightboxImages.value[attachments.lightboxIndex.value]!.url).toBe("https://example.com/c.png");
  });

  it("closes the lightbox when the selected image is removed", async () => {
    const first = imageFile("https://example.com/a.png", "a.png");
    const second = imageFile("https://example.com/b.png", "b.png");
    const message = ref(messageWithFiles([first, second]));
    const attachments = messageAttachments(message);

    attachments.openLightbox(second);
    message.value = messageWithFiles([first]);
    await nextTick();

    expect(attachments.lightboxOpen.value).toBe(false);
    expect(attachments.lightboxIndex.value).toBe(0);
  });
});

describe("message media visibility", () => {
  it("limits cold previews, shares work, and skips unmounted rows in the queue", async () => {
    const globals = globalThis as Record<string, unknown>;
    const { window, fetch } = globals;
    const pending = Promise.withResolvers<void>();
    const requests = mock(async (_url: string) => {
      await pending.promise;
      return new Response(null, { status: 404 });
    });
    try {
      globals.window = globalThis;
      globals.fetch = requests;
      const row = (n: number) => messageAttachments(ref(messageWithFiles([
        pendingEncryptedImage(`https://example.com/${n}.enc`, "preview.png"),
      ])));
      const rows = Array.from({ length: 6 }, (_, index) => row(index));
      row(0);
      row(5);
      expect(requests).toHaveBeenCalledTimes(4);
      rows[4]!.cleanup();
      const direct = row(6);
      const download = direct.downloadAttachment(direct.imageAttachments.value[0]!);
      expect(requests.mock.calls[4]![0]).toBe("https://example.com/6.enc");
      pending.resolve();
      await download;
      await Bun.sleep(0);
      expect(requests).toHaveBeenCalledTimes(6);
      expect(requests.mock.calls[5]![0]).toBe("https://example.com/5.enc");
    } finally {
      pending.resolve();
      Object.assign(globals, { window, fetch });
    }
  });

  it("waits for consent and intersection, then ignores callbacks for a replaced row", async () => {
    const globals = globalThis as Record<string, unknown>;
    const { IntersectionObserver, window, fetch } = globals;
    const requests = mock(async () => new Response(null, { status: 404 }));
    const callbacks: Array<(visible: boolean) => void> = [];
    const root = {};
    const mediaElement = ref({ closest: () => root } as unknown as HTMLElement);
    const mediaAllowed = ref(false);
    const file = pendingEncryptedImage("https://example.com/visible.enc", "visible.png");
    const message = ref(messageWithFiles([file]));
    try {
      globals.window = globalThis;
      globals.fetch = requests;
      globals.IntersectionObserver = class {
        constructor(callback: IntersectionObserverCallback, options: IntersectionObserverInit) {
          expect(options.root).toBe(root);
          callbacks.push((isIntersecting) => callback([{ isIntersecting } as IntersectionObserverEntry], this as unknown as IntersectionObserver));
        }
        observe() {}
        disconnect() {}
      };
      const attachments = useMessageAttachments(message, { mediaElement, mediaAllowed });
      pendingCleanups.push(attachments.cleanup);
      expect(callbacks).toHaveLength(0);
      mediaAllowed.value = true;
      await nextTick();
      callbacks[0]!(true);
      callbacks[0]!(false);
      await Bun.sleep(100);
      expect(requests).not.toHaveBeenCalled();
      callbacks[0]!(true);
      await Bun.sleep(100);
      expect(requests).toHaveBeenCalledTimes(1);

      message.value = { ...messageWithBody("https://example.com/inline.png"), id: "msg-2" };
      await nextTick();
      callbacks[0]!(true);
      expect(attachments.mediaReady.value).toBe(false);
      callbacks[1]!(true);
      await Bun.sleep(100);
      expect(attachments.mediaReady.value).toBe(true);
    } finally {
      Object.assign(globals, { IntersectionObserver, window, fetch });
    }
  });
});

describe("useMessageAttachments encrypted video decryption", () => {
  const savedFetch = globalThis.fetch;

  afterEach(() => {
    globalThis.fetch = savedFetch;
  });

  it("uses a separate encrypted preview and exposes only the selected original to the lightbox", async () => {
    const globals = globalThis as Record<string, unknown>;
    const { window, createImageBitmap } = globals;
    const ciphertext = new Map<string, ArrayBuffer>();
    async function file(url: string, text: string) {
      const prepared = await prepareEncryptedAttachmentUpload(new File([text], "test.png", { type: "image/png" }));
      ciphertext.set(url, await prepared.uploadFile.arrayBuffer());
      return {
        ...imageFile(url, "test.png"),
        encrypted: { ...prepared.encrypted, sources: [url] },
        hashes: prepared.plaintextHashes,
      };
    }
    const original = {
      ...await file("https://files.example/full.enc", "original"),
      thumbnail: await file("https://files.example/small.enc", "thumbnail"),
    };
    const seen: string[] = [];
    try {
      globals.window = globalThis;
      globals.createImageBitmap = async () => ({ width: 10, height: 10, close() {} });
      globals.fetch = async (url: string) => {
        seen.push(url);
        return new Response(ciphertext.get(url));
      };
      const attachments = messageAttachments(ref(messageWithFiles([original])));
      for (let i = 0; i < 100 && !attachments.previewUrl(original); i++) await Bun.sleep(1);
      const thumb = attachments.previewUrl(original);
      expect(thumb).toStartWith("blob:");
      expect(seen).toEqual([original.thumbnail.url]);
      attachments.openLightbox(original);
      for (let i = 0; i < 100 && !attachments.lightboxImages.value[0]?.url; i++) await Bun.sleep(1);
      const full = attachments.lightboxImages.value[0]!.url;
      expect(full).toStartWith("blob:");
      expect(full).not.toBe(thumb);
      expect(attachments.previewUrl(original)).toBe(thumb);
      expect(seen).toEqual([original.thumbnail.url, original.url]);
    } finally {
      Object.assign(globals, { window, createImageBitmap });
    }
  });

  it("never falls back to original bytes after a thumbnail failure and only loads the selected original", async () => {
    const globals = globalThis as Record<string, unknown>;
    const { window } = globals;
    try {
      globals.window = globalThis;
      const requests = mock(async (_url: string) => new Response(null, { status: 404 }));
      globals.fetch = requests;
      const photo = (n: number) => ({
        ...pendingEncryptedImage(`https://files.example/${n}.enc`, "photo.png"),
        thumbnail: pendingEncryptedImage(`https://files.example/thumb-${n}.enc`, "preview.png"),
      });
      const first = photo(1);
      const second = photo(2);
      const pdf = { ...pendingEncryptedImage("https://files.example/doc.enc", "doc.pdf"), mediaType: "application/pdf" };
      const download = { ...photo(3), disposition: "attachment" as const };
      const attachments = messageAttachments(ref(messageWithFiles([first, second, pdf, download])));
      await Bun.sleep(0);
      expect(requests.mock.calls.map(([url]) => url)).toEqual([first.thumbnail.url, second.thumbnail.url]);
      expect(attachments.previewUrl(first)).toBeNull();
      expect(attachments.previewError(first)).toBeTruthy();
      attachments.openLightbox(second);
      await Bun.sleep(0);
      expect(requests.mock.calls[2]![0]).toBe(second.url);
      expect(attachments.lightboxImages.value[1]!.error).toBeTruthy();
      attachments.lightboxIndex.value = 0;
      await Bun.sleep(0);
      expect(requests.mock.calls[3]![0]).toBe(first.url);
      await attachments.requestOriginal(pdf);
      expect(requests.mock.calls[4]![0]).toBe(pdf.url);
      expect(requests).toHaveBeenCalledTimes(5);
    } finally {
      globals.window = window;
    }
  });

  it("waits for a click before decrypting an inline video", async () => {
    const savedWindow = (globalThis as Record<string, unknown>).window;
    const savedCreateObjectURL = URL.createObjectURL;
    const savedRevokeObjectURL = URL.revokeObjectURL;

    try {
      // Simulate a browser context so ensureAttachmentReady proceeds past its
      // early-return guard (`typeof window === "undefined"`).
      (globalThis as Record<string, unknown>).window = globalThis;

      const revokedUrls: string[] = [];
      URL.createObjectURL = mock(() => "blob:fake-decrypted-video") as typeof URL.createObjectURL;
      URL.revokeObjectURL = mock((url: string) => { revokedUrls.push(url); }) as typeof URL.revokeObjectURL;

      const original = new File(["video content"], "clip.mp4", { type: "video/mp4" });
      const prepared = await prepareEncryptedAttachmentUpload(original);
      const encryptedUrl = "https://files.example.com/clip.mp4.enc";
      const ciphertext = await prepared.uploadFile.arrayBuffer();

      globalThis.fetch = mock(async () => new Response(ciphertext, { status: 200 })) as typeof fetch;

      const file: TimelineSharedFile = {
        url: encryptedUrl,
        name: "clip.mp4",
        mediaType: "video/mp4",
        disposition: "inline",
        encrypted: { ...prepared.encrypted, sources: [encryptedUrl] },
      };

      const attachments = messageAttachments(ref(messageWithFiles([file])));

      expect(globalThis.fetch).not.toHaveBeenCalled();
      expect(attachments.originalUrl(file)).toBeNull();
      await attachments.requestOriginal(file);
      expect(globalThis.fetch).toHaveBeenCalledTimes(1);

      expect(attachments.resolvedAttachmentUrl(file)).toBe("blob:fake-decrypted-video");
      expect(revokedUrls).not.toContain("blob:fake-decrypted-video");
    } finally {
      URL.createObjectURL = savedCreateObjectURL;
      URL.revokeObjectURL = savedRevokeObjectURL;
      (globalThis as Record<string, unknown>).window = savedWindow;
    }
  });
});
