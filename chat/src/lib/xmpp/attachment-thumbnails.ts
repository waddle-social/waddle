import type { SharedFileInfo } from "./types";
import type { WasmSharedFile } from "./wasm-types";

export const MAX_THUMBNAIL_BYTES = 256 * 1024;
const MAX_EDGE = 480;
const raster = /^image\/(?:png|jpeg|webp|gif)$/i;

function draw(source: CanvasImageSource, width: number, height: number, maxEdge = MAX_EDGE) {
  const scale = Math.min(1, maxEdge / Math.max(width, height));
  const canvas = document.createElement("canvas");
  canvas.width = Math.max(1, Math.round(width * scale));
  canvas.height = Math.max(1, Math.round(height * scale));
  const context = canvas.getContext("2d");
  if (!context) throw new Error("Cannot draw thumbnail");
  context.drawImage(source, 0, 0, canvas.width, canvas.height);
  return canvas;
}

async function videoFrame(file: Blob) {
  const video = document.createElement("video");
  const url = URL.createObjectURL(file);
  try {
    video.muted = true;
    video.preload = "auto";
    await new Promise<void>((resolve, reject) => {
      const timeout = setTimeout(reject, 5000);
      video.onloadeddata = () => { clearTimeout(timeout); resolve(); };
      video.onerror = () => { clearTimeout(timeout); reject(); };
      video.src = url;
    });
    const width = video.videoWidth;
    const height = video.videoHeight;
    return { width, height, canvas: draw(video, width, height) };
  } finally {
    video.removeAttribute("src");
    video.load();
    URL.revokeObjectURL(url);
  }
}

async function imageFrame(file: Blob) {
  const image = await createImageBitmap(file);
  try {
    const { width, height } = image;
    return { width, height, canvas: draw(image, width, height) };
  } finally {
    image.close();
  }
}

// Draw from the local file only. Canvas strips EXIF and produces a static
// first frame, even when the source image is animated.
export async function makeThumbnail(file: Blob) {
  if (typeof document === "undefined") return;
  const type = file.type.split(";")[0]!.toLowerCase();
  const video = /^video\/(mp4|webm|quicktime|ogg)$/.test(type);
  if (!video && !/^image\/(png|jpeg|webp|gif|avif|bmp)$/.test(type)) return;
  const frame = await (video ? videoFrame(file) : imageFrame(file));
  let canvas = frame.canvas;
  const limit = Math.min(file.size, MAX_THUMBNAIL_BYTES);
  // A highly compressed original can be smaller than its first preview.
  // Downscale the canvas again without decoding the original a second time.
  for (;;) {
    const blob = await new Promise<Blob | null>((resolve) => canvas.toBlob(resolve, "image/webp", 0.78));
    if (!blob?.size || !raster.test(blob.type)) return;
    if (blob.size <= limit) {
      return {
        width: frame.width, height: frame.height,
        thumbnail: new File([blob], "preview." + blob.type.slice(6), { type: blob.type }),
        previewWidth: canvas.width, previewHeight: canvas.height,
      };
    }
    const edge = Math.max(canvas.width, canvas.height);
    if (edge <= 120) return;
    canvas = draw(canvas, canvas.width, canvas.height, Math.max(120, Math.floor(edge / 2)));
  }
}

type Thumbnail = NonNullable<WasmSharedFile["thumbnails"]>[number];
const cipher = "urn:xmpp:ciphers:aes-256-gcm-nopadding:0";

function https(uri: string) {
  if (!/^https:\/\/[^/?#]/i.test(uri) || /[\s\\#\x00-\x1f\x7f]/.test(uri)) return false;
  try {
    const url = new URL(uri);
    return !url.username && !url.password && !uri.slice(8).split(/[/?]/, 1)[0]!.includes("@");
  } catch {
    return false;
  }
}

// Keep the optimistic preview identical to the one reconstructed from XML.
// XEP-0264 has no separate size or hash fields. GCM authenticates the bytes.
export function encryptedThumbnail(url: string, mediaType: string, width: number | undefined,
  height: number | undefined, keyB64: string, ivB64: string): SharedFileInfo | undefined {
  if (!https(url)) return;
  return {
    url, mediaType, width, height, disposition: "inline",
    encrypted: { cipher, keyB64, ivB64, sources: [url] },
  };
}

function hex(base64: string, bytes: number) {
  const binary = atob(base64);
  if (binary.length !== bytes) throw new Error("Invalid thumbnail key or IV length");
  return Array.from(binary, c => c.charCodeAt(0).toString(16).padStart(2, "0")).join("");
}

// Use the AESGCM URI syntax from XEP-0454 §3 inside XEP-0264 metadata.
// This is never a message body, clickable link or HTTP request target.
export function thumbnailToWire(parent: SharedFileInfo, preview: SharedFileInfo): Thumbnail {
  const { url, encrypted, mediaType, width, height } = preview;
  if (!https(url) || url === parent.url || !!encrypted !== !!parent.encrypted ||
      (encrypted && (encrypted.cipher !== cipher || encrypted.keyB64 === parent.encrypted?.keyB64 ||
        encrypted.ivB64 === parent.encrypted?.ivB64 || !raster.test(mediaType ?? "")))) {
    throw new Error("Invalid thumbnail encryption metadata");
  }
  const uri = encrypted
    ? "aesgcm://" + url.slice(8) + "#" + hex(encrypted.ivB64, 12) + hex(encrypted.keyB64, 32)
    : url;
  return { uri, media_type: mediaType, width, height };
}

export function thumbnailFromWire(parent: SharedFileInfo, refs: Thumbnail[]) {
  if (!/^(image|video)\//i.test(parent.mediaType ?? "")) return;
  for (const { uri, media_type: mediaType, width, height } of refs) {
    if (mediaType && !raster.test(mediaType)) continue;
    if (!parent.encrypted) {
      if (https(uri) && uri !== parent.url) {
        return { url: uri, mediaType, width, height, disposition: "inline" as const };
      }
      continue;
    }
    const match = /^aesgcm:\/\/([^#]+)#([a-fA-F0-9]{88})$/.exec(uri);
    if (!match || !mediaType) continue;
    const url = "https://" + match[1];
    if (url === parent.url) continue;
    const bytes = match[2]!.replace(/../g, pair => String.fromCharCode(parseInt(pair, 16)));
    const iv = btoa(bytes.slice(0, 12));
    const key = btoa(bytes.slice(12));
    if (key === parent.encrypted.keyB64 || iv === parent.encrypted.ivB64) continue;
    const preview = encryptedThumbnail(url, mediaType, width, height, key, iv);
    if (preview) return preview;
  }
}
