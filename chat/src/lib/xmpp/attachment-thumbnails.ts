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

// RFC 6920 names the *plaintext*. XEP-0300 uses standard base64, while
// the ni URI uses unpadded base64url. Never use an upload URL as a key.
export function thumbnailUri(file: SharedFileInfo): string | undefined {
  const hashes = file.hashes?.filter((hash) => hash.algo.toLowerCase() === "sha-256");
  if (hashes?.length !== 1) return;
  const digest = hashes[0]!.valueB64;
  if (!/^[a-zA-Z0-9+/]{43}=$/.test(digest)) return;
  return "ni:///sha-256;" + digest.slice(0, -1).replaceAll("+", "-").replaceAll("/", "_");
}

function https(uri: string) {
  try {
    const url = new URL(uri);
    return url.protocol === "https:" && !url.username && !url.password;
  } catch {
    return false;
  }
}

// Resolve only unambiguous sibling shares in this stanza. A thumbnail
// cannot itself reference another file. Never downgrade an encrypted file.
export function resolveThumbnails(wire: WasmSharedFile[], files: SharedFileInfo[]) {
  if (!wire.some(file => file.thumbnails?.length)) return files;
  const named = new Set(wire.flatMap(file => file.thumbnails?.map(ref => ref.uri) ?? []));
  const candidates = new Map<string, SharedFileInfo | null>();
  const consumed = new Set<SharedFileInfo>();
  for (const [i, file] of files.entries()) {
    const uri = thumbnailUri(file);
    if (!uri || !named.has(uri)) continue;
    const valid = !candidates.has(uri) && !wire[i]?.thumbnails?.length &&
      file.disposition === "inline" && file.encrypted && raster.test(file.mediaType ?? "") &&
      file.size && file.size > 0 && file.size <= MAX_THUMBNAIL_BYTES &&
      https(file.url) && file.encrypted.sources?.every(https);
    candidates.set(uri, valid ? file : null);
  }
  for (const [i, file] of files.entries()) {
    if (!/^(image|video)\//i.test(file.mediaType ?? "")) continue;
    for (const ref of wire[i]?.thumbnails ?? []) {
      if (ref.media_type && !raster.test(ref.media_type)) continue;
      if (file.encrypted) {
        const match = candidates.get(ref.uri);
        if (!match || match.url === file.url || match.encrypted?.keyB64 === file.encrypted.keyB64 ||
            match.encrypted?.ivB64 === file.encrypted.ivB64 ||
            (ref.media_type && ref.media_type !== match.mediaType)) continue;
        file.thumbnail = match;
        consumed.add(match);
      } else if (https(ref.uri) && ref.uri !== file.url) {
        file.thumbnail = { url: ref.uri, mediaType: ref.media_type, width: ref.width, height: ref.height, disposition: "inline" };
      } else continue;
      break;
    }
  }
  // Rejected or ambiguous previews must not bypass the preview byte limit
  // by loading automatically as ordinary inline images.
  return files.filter(file => !consumed.has(file)).map(file => {
    const uri = thumbnailUri(file);
    return uri && named.has(uri) ? { ...file, disposition: "attachment" as const } : file;
  });
}
