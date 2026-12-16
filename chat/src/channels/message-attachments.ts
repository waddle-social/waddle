import { computed, getCurrentScope, onScopeDispose, ref, toRaw, watch, type Ref, type WatchStopHandle } from "vue";
import {
  isAudioFile,
  isImageFile,
  isImageUrl,
  isPdfFile,
  isVideoFile,
  type TimelineMessage,
  type TimelineSharedFile,
} from "@/lib/chat-ui";
import {
  decryptEncryptedAttachment,
  encryptedAttachmentKey,
  scheduleEncryptedPreview,
  hasEncryptedAttachmentMetadata,
} from "@/lib/xmpp/encrypted-attachments";
import { safeAttachmentUrl } from "@/lib/attachment-url";

type ReadonlyRef<T> = Readonly<Ref<T>>;
// Internal gallery entry metadata. `sourceId` tracks the same attachment object
// across reactive recomputes, while `fingerprint` lets a uniquely identifiable
// replacement object keep the current lightbox selection stable.
type LightboxImage = {
  sourceId: string;
  fingerprint: string;
  url: string | null;
  error?: string;
  name?: string;
  width?: number;
  height?: number;
};
type SelectedLightboxImage = Pick<LightboxImage, "sourceId" | "fingerprint"> & {
  fingerprintUnique: boolean;
};

export function useMessageAttachments(
  message: ReadonlyRef<TimelineMessage>,
  options: {
    /**
     * Whether the message's media may be fetched now. Media from other
     * servers waits for the user (see `@/lib/remote-media`); while this is
     * false no encrypted attachment is downloaded to be decrypted.
     */
    mediaAllowed?: ReadonlyRef<boolean>;
    mediaElement?: ReadonlyRef<HTMLElement | null>;
  } = {},
) {
  const sharedFiles = computed(() => message.value.sharedFiles ?? []);
  const isInlineImageBodyUrl = computed(() => sharedFiles.value.length === 0 && isImageUrl(message.value.body));

  // XEP-0447: attachment disposition, missing type and unsupported type
  // are download-only. A filename must not override a declared video/PDF.
  function displayKind(file: TimelineSharedFile) {
    const type = file.mediaType?.split(";")[0]?.trim().toLowerCase();
    if (file.disposition !== "inline" || !type) return "download";
    if (isImageFile(type)) return "image";
    if (isVideoFile(type)) return "video";
    if (isAudioFile(type)) return "audio";
    if (isPdfFile(type)) return "pdf";
    return "download";
  }
  function filesOfKind(kind: ReturnType<typeof displayKind>) {
    return computed(() => sharedFiles.value.filter((file) => displayKind(file) === kind));
  }
  const imageAttachments = filesOfKind("image");
  const videoAttachments = filesOfKind("video");
  const audioAttachments = filesOfKind("audio");
  const pdfAttachments = filesOfKind("pdf");
  const downloadableAttachments = filesOfKind("download");
  const displayBody = computed(() => {
    const body = message.value.body;
    if (!body) return "";
    // XEP-0449 stickers carry a <body> alt-text element; suppress the text
    // bubble so only the sticker image renders (the template chains
    // v-else-if="isSticker" after v-if="displayBody").
    if (message.value.isSticker && imageAttachments.value.length > 0) return "";
    if (sharedFiles.value.length === 0) return isInlineImageBodyUrl.value ? "" : body;
    const matchesAttachment = sharedFiles.value.some((f) => f.url === body.trim());
    return matchesAttachment ? "" : body;
  });
  const inlineImageUrl = computed(() => (isInlineImageBodyUrl.value ? message.value.body.trim() : null));

  // Canonical per-message image lightbox state. Components rendering a
  // message body should use these refs and openLightbox(file) together so the
  // gallery is derived from the same resolved attachment URLs. Calling
  // openLightbox for an encrypted image whose decrypted blob URL is not ready
  // is a silent no-op; unresolved entries are excluded from the gallery.
  const lightboxOpenValue = ref(false);
  const lightboxOpen = computed({
    get: () => lightboxOpenValue.value,
    set: (open) => {
      lightboxOpenValue.value = open;
      if (open) startLightboxSelectionTracking();
      else stopLightboxSelectionTracking();
    },
  });
  // Meaningful only while lightboxOpen is true; the lightbox ignores it when
  // closed and openLightbox always seeds it before opening.
  const lightboxIndex = ref(0);
  const lightboxSelectedImage = ref<SelectedLightboxImage | null>(null);
  const decryptedAttachmentUrls = ref<Record<string, string>>({});
  const decryptedAttachmentErrors = ref<Record<string, string>>({});
  const decryptingAttachmentKeys = ref<Record<string, boolean>>({});
  const attachmentInstanceIds = new WeakMap<TimelineSharedFile, string>();
  let nextAttachmentInstanceId = 0;
  let stopLightboxImagesWatch: WatchStopHandle | null = null;
  let stopLightboxIndexWatch: WatchStopHandle | null = null;
  let disposed = false;

  function attachmentKey(file: TimelineSharedFile): string {
    return hasEncryptedAttachmentMetadata(file) ? encryptedAttachmentKey(file) : file.url;
  }

  // JSON tuple encoding keeps optional fields unambiguous without relying on a
  // separator character that could also appear in user-provided names.
  function attachmentFingerprint(file: TimelineSharedFile): string {
    return JSON.stringify([
      attachmentKey(file),
      file.name ?? "",
      file.width ?? null,
      file.height ?? null,
    ]);
  }

  function attachmentInstanceId(file: TimelineSharedFile): string {
    const identity = toRaw(file);
    const existing = attachmentInstanceIds.get(identity);
    if (existing) return existing;
    // The monotonic suffix only needs to be unique for this composable
    // instance; combining it with the attachment key keeps IDs readable.
    const id = `${attachmentKey(file)}:${nextAttachmentInstanceId}`;
    nextAttachmentInstanceId += 1;
    attachmentInstanceIds.set(identity, id);
    return id;
  }

  function lightboxImage(sourceId: string, fingerprint: string, url: string | null, file?: TimelineSharedFile): LightboxImage {
    const img: LightboxImage = { sourceId, fingerprint, url };
    if (file?.name) img.name = file.name;
    if (file?.width) img.width = file.width;
    if (file?.height) img.height = file.height;
    return img;
  }

  const attachmentRenderKeys = computed(() => {
    const occurrenceCounts = new Map<string, number>();
    const renderKeys = new WeakMap<TimelineSharedFile, string>();
    for (const attachment of imageAttachments.value) {
      const fingerprint = attachmentFingerprint(attachment);
      const occurrence = occurrenceCounts.get(fingerprint) ?? 0;
      occurrenceCounts.set(fingerprint, occurrence + 1);
      renderKeys.set(toRaw(attachment), `${fingerprint}:${occurrence}`);
    }
    return renderKeys;
  });

  function attachmentRenderKey(file: TimelineSharedFile): string {
    return attachmentRenderKeys.value.get(toRaw(file)) ?? attachmentInstanceId(file);
  }

  function setAttachmentFlag(key: string, value: boolean) {
    const next = { ...decryptingAttachmentKeys.value };
    if (value) next[key] = true;
    else delete next[key];
    decryptingAttachmentKeys.value = next;
  }

  function setAttachmentError(key: string, value?: string) {
    const next = { ...decryptedAttachmentErrors.value };
    if (value) next[key] = value;
    else delete next[key];
    decryptedAttachmentErrors.value = next;
  }

  function revokeAttachmentUrl(key: string) {
    const current = decryptedAttachmentUrls.value[key];
    if (!current) return;
    URL.revokeObjectURL(current);
    const next = { ...decryptedAttachmentUrls.value };
    delete next[key];
    decryptedAttachmentUrls.value = next;
  }

  // Single choke point for every render sink (img/video/audio/iframe/anchor/
  // lightbox): wire-provided URLs pass the scheme allowlist or resolve to null
  // so the attachment renders inert. Decrypted attachments resolve to a
  // locally-minted blob: URL, which the allowlist keeps working.
  function resolvedAttachmentUrl(file: TimelineSharedFile): string | null {
    if (!hasEncryptedAttachmentMetadata(file)) return safeAttachmentUrl(file.url);
    return decryptedAttachmentUrls.value[attachmentKey(file)] ?? null;
  }

  function previewKey(file: TimelineSharedFile): string {
    return file.thumbnail ? encryptedAttachmentKey(file.thumbnail, { thumbnail: true }) : attachmentKey(file);
  }

  function previewUrl(file: TimelineSharedFile): string | null {
    if (previewError(file)) return null;
    if (!file.thumbnail) return resolvedAttachmentUrl(file);
    return file.thumbnail.encrypted
      ? decryptedAttachmentUrls.value[previewKey(file)] ?? null
      : safeAttachmentUrl(file.thumbnail.url);
  }

  function previewError(file: TimelineSharedFile): string | null {
    return decryptedAttachmentErrors.value[previewKey(file)] ?? null;
  }

  function previewFailed(file: TimelineSharedFile) {
    setAttachmentError(previewKey(file), "Preview unavailable.");
  }

  function attachmentError(file: TimelineSharedFile): string | null {
    return decryptedAttachmentErrors.value[attachmentKey(file)] ?? null;
  }

  function isDecryptingAttachment(file: TimelineSharedFile): boolean {
    return !!decryptingAttachmentKeys.value[attachmentKey(file)];
  }

  async function ensureAttachmentReady(original: TimelineSharedFile, persist = false, thumbnail = false): Promise<string | null> {
    if (disposed) return null;
    const file = thumbnail ? original.thumbnail : original;
    if (!file) return null;
    if (!hasEncryptedAttachmentMetadata(file)) return safeAttachmentUrl(file.url);
    if (typeof window === "undefined" || typeof URL === "undefined") return null;
    const key = thumbnail ? previewKey(original) : attachmentKey(file);
    const existing = decryptedAttachmentUrls.value[key];
    if (existing) return existing;
    // A user download can share a preview fetch but needs its own URL.
    const flag = persist ? key : `download:${key}`;
    if (decryptingAttachmentKeys.value[flag]) return null;

    setAttachmentFlag(flag, true);
    setAttachmentError(key);
    try {
      const blob = await decryptEncryptedAttachment(file, { thumbnail });
      const objectUrl = URL.createObjectURL(blob);
      if (disposed) {
        URL.revokeObjectURL(objectUrl);
        return null;
      }
      if (!persist) return objectUrl;
      const stillVisible = mediaAllowed.value && activeKeys.value.has(key);
      if (!stillVisible) {
        URL.revokeObjectURL(objectUrl);
        return null;
      }
      decryptedAttachmentUrls.value = { ...decryptedAttachmentUrls.value, [key]: objectUrl };
      return objectUrl;
    } catch (error) {
      setAttachmentError(key, error instanceof Error ? error.message : "Couldn't decrypt attachment.");
      return null;
    } finally {
      setAttachmentFlag(flag, false);
    }
  }

  const previewableAttachments = computed(() => [
    ...imageAttachments.value,
    ...videoAttachments.value,
    ...audioAttachments.value,
    ...pdfAttachments.value,
  ]);

  const activeKeys = computed(() => new Set(previewableAttachments.value.flatMap((file) =>
    [attachmentKey(file), previewKey(file)],
  )));
  const requestedOriginals = ref(new Set<string>());
  function originalUrl(file: TimelineSharedFile) {
    return requestedOriginals.value.has(attachmentKey(file)) ? resolvedAttachmentUrl(file) : null;
  }

  function requestOriginal(file: TimelineSharedFile) {
    if (!mediaAllowed.value) return;
    requestedOriginals.value.add(attachmentKey(file));
    return ensureAttachmentReady(file, true);
  }

  const mediaAllowed = computed(() => options.mediaAllowed?.value ?? true);
  // Observe only rows with media. Keep playback and lightboxes alive when
  // a loaded row moves into the virtualizer's overscan area.
  const defer = !!options.mediaElement && typeof IntersectionObserver !== "undefined";
  const nearViewport = ref(!defer);
  const mediaReady = computed(() => mediaAllowed.value && nearViewport.value);
  const stopObserving = defer ? watch(
    [options.mediaElement!, () => message.value.id, () => mediaAllowed.value && (
      previewableAttachments.value.length > 0 || isInlineImageBodyUrl.value || !!message.value.linkPreviews?.length
    )],
    ([element, , enabled], _, onCleanup) => {
      nearViewport.value = false;
      if (!element || !enabled) return;
      let active = true;
      // During initial pinning, rows may cross the viewport for a frame.
      let timer: ReturnType<typeof setTimeout> | undefined;
      const observer = new IntersectionObserver((entries) => {
        if (!active) return;
        clearTimeout(timer);
        if (!entries.at(-1)?.isIntersecting) return;
        timer = setTimeout(() => {
          nearViewport.value = true;
          observer.disconnect();
        }, 80);
      }, { root: element.closest("[data-timeline-scroll]"), rootMargin: "240px 0px" });
      observer.observe(element);
      onCleanup(() => {
        active = false;
        clearTimeout(timer);
        observer.disconnect();
      });
    },
    { immediate: true },
  ) : undefined;
  const stopPreviewableAttachmentsWatchHandle = watch(
    [previewableAttachments, mediaReady],
    ([, allowed], _, onCleanup) => {
      if (typeof window === "undefined") return;
      for (const key of requestedOriginals.value) {
        if (!allowed || !activeKeys.value.has(key)) requestedOriginals.value.delete(key);
      }
      for (const key of Object.keys(decryptedAttachmentUrls.value)) {
        if (!allowed || !activeKeys.value.has(key)) revokeAttachmentUrl(key);
      }
      if (!allowed) return;
      // Video and PDF originals require a click. Legacy inline images
      // and audio retain viewport loading when no thumbnail exists.
      const automatic = [
        ...imageAttachments.value,
        ...audioAttachments.value,
        ...videoAttachments.value.filter((file) => file.thumbnail),
      ];
      for (const attachment of automatic) {
        if (!hasEncryptedAttachmentMetadata(attachment.thumbnail ?? attachment)) continue;
        const key = previewKey(attachment);
        if (decryptedAttachmentUrls.value[key] || decryptingAttachmentKeys.value[key]) continue;
        const cancel = scheduleEncryptedPreview(key, () => void ensureAttachmentReady(attachment, true, !!attachment.thumbnail));
        if (cancel) onCleanup(cancel);
      }
    },
    { immediate: true },
  );

  const attachmentLightboxImages = computed(() => {
    return imageAttachments.value.flatMap((f) => {
      const resolvedUrl = resolvedAttachmentUrl(f);
      if (!resolvedUrl && !(f.thumbnail && hasEncryptedAttachmentMetadata(f))) return [];
      const image = lightboxImage(attachmentInstanceId(f), attachmentFingerprint(f), resolvedUrl, f);
      if (!resolvedUrl) image.error = attachmentError(f) ?? undefined;
      return [image];
    });
  });

  const lightboxImages = computed(() => {
    const imageUrl = inlineImageUrl.value;
    const images = attachmentLightboxImages.value;
    if (!imageUrl) return images;
    return [
      lightboxImage(
        `inline-body-image:${imageUrl}`,
        JSON.stringify(["inline-body-image", imageUrl]),
        imageUrl,
      ),
      ...images,
    ];
  });

  // Returns an index only when the fingerprint appears exactly once; ambiguous
  // duplicates and missing entries both return -1 so the lightbox can close
  // rather than jump to a different attachment.
  function uniqueFingerprintIndex(images: LightboxImage[], fingerprint: string): number {
    let matchedIndex = -1;
    for (const [index, image] of images.entries()) {
      if (image.fingerprint !== fingerprint) continue;
      if (matchedIndex >= 0) return -1;
      matchedIndex = index;
    }
    return matchedIndex;
  }

  function syncLightboxIndex(images = lightboxImages.value) {
    const selected = lightboxSelectedImage.value;
    if (!lightboxOpen.value || !selected) return;
    let index = images.findIndex((image) => image.sourceId === selected.sourceId);
    if (index < 0 && selected.fingerprintUnique) {
      index = uniqueFingerprintIndex(images, selected.fingerprint);
    }
    if (index < 0) {
      lightboxOpen.value = false;
      lightboxSelectedImage.value = null;
      lightboxIndex.value = 0;
      return;
    }
    lightboxIndex.value = index;
    lightboxSelectedImage.value = selectedLightboxImageFor(images[index]!, images);
  }

  function selectedLightboxImageFor(image: LightboxImage, images = lightboxImages.value): SelectedLightboxImage {
    return {
      sourceId: image.sourceId,
      fingerprint: image.fingerprint,
      fingerprintUnique: uniqueFingerprintIndex(images, image.fingerprint) >= 0,
    };
  }

  function syncSelectedLightboxImage(index: number) {
    if (!lightboxOpen.value) return;
    const selected = lightboxImages.value[index];
    lightboxSelectedImage.value = selected
      ? selectedLightboxImageFor(selected)
      : null;
  }

  function startLightboxSelectionTracking() {
    if (stopLightboxImagesWatch) return;
    stopLightboxImagesWatch = watch(lightboxImages, syncLightboxIndex, { flush: "sync" });
    stopLightboxIndexWatch = watch(lightboxIndex, syncSelectedLightboxImage, { flush: "sync" });
  }

  function stopLightboxSelectionTracking() {
    stopLightboxImagesWatch?.();
    stopLightboxIndexWatch?.();
    stopLightboxImagesWatch = null;
    stopLightboxIndexWatch = null;
    lightboxSelectedImage.value = null;
  }

  function loadSelectedOriginal() {
    const selected = lightboxImages.value[lightboxIndex.value];
    if (!lightboxOpen.value || !selected || selected.url || !mediaAllowed.value) return;
    const file = imageAttachments.value.find((image) => attachmentInstanceId(image) === selected.sourceId);
    if (file) void ensureAttachmentReady(file, true);
  }
  // Arrow keys and the navigation buttons select originals one at a time.
  const stopLoadingOriginal = watch(
    () => lightboxOpen.value ? lightboxSelectedImage.value?.sourceId : null,
    loadSelectedOriginal,
  );

  function openLightbox(file: TimelineSharedFile) {
    if (!mediaAllowed.value) return;
    const sourceId = attachmentInstanceId(file);
    const index = lightboxImages.value.findIndex((image) => image.sourceId === sourceId);
    if (index < 0) return;
    const selected = lightboxImages.value[index]!;
    lightboxSelectedImage.value = selectedLightboxImageFor(selected);
    lightboxIndex.value = index;
    startLightboxSelectionTracking();
    lightboxOpen.value = true;
  }

  function openInlineImageLightbox() {
    const image = lightboxImages.value[0];
    if (!inlineImageUrl.value || !image) return;
    lightboxSelectedImage.value = selectedLightboxImageFor(image);
    lightboxIndex.value = 0;
    startLightboxSelectionTracking();
    lightboxOpen.value = true;
  }

  async function downloadAttachment(file: TimelineSharedFile) {
    const downloadUrl = await ensureAttachmentReady(file);
    if (!downloadUrl || typeof document === "undefined") return;
    const link = document.createElement("a");
    link.href = downloadUrl;
    link.download = file.name ?? "attachment";
    link.rel = "noopener noreferrer";
    document.body.appendChild(link);
    link.click();
    link.remove();
    if (hasEncryptedAttachmentMetadata(file) && downloadUrl !== decryptedAttachmentUrls.value[attachmentKey(file)]) {
      setTimeout(() => URL.revokeObjectURL(downloadUrl), 60_000);
    }
  }

  function cleanup() {
    disposed = true;
    stopLoadingOriginal();
    stopObserving?.();
    stopPreviewableAttachmentsWatchHandle();
    stopLightboxSelectionTracking();
    if (typeof URL === "undefined") return;
    for (const key of Object.keys(decryptedAttachmentUrls.value)) revokeAttachmentUrl(key);
  }

  // Component callers get automatic cleanup through Vue's active effect scope.
  // Component-free tests call the returned cleanup() explicitly when needed.
  if (getCurrentScope()) onScopeDispose(cleanup);

  return {
    mediaReady,
    sharedFiles,
    imageAttachments,
    videoAttachments,
    audioAttachments,
    pdfAttachments,
    downloadableAttachments,
    displayBody,
    isInlineImageBodyUrl,
    lightboxOpen,
    lightboxIndex,
    lightboxImages,
    attachmentKey,
    attachmentRenderKey,
    resolvedAttachmentUrl,
    previewUrl,
    previewError,
    previewFailed,
    originalUrl,
    requestOriginal,
    loadSelectedOriginal,
    attachmentError,
    isDecryptingAttachment,
    openLightbox,
    openInlineImageLightbox,
    downloadAttachment,
    cleanup,
  };
}

export function formatFileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}
