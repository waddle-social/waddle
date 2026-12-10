import { brandDocumentTitle, brandFaviconUrl } from "@/lib/brand";
import { getCurrentInstance, onUnmounted, watch, type Ref } from "vue";

/** `* #room · Waddle`: the unread mark, what the tab shows, the product. */
const tabTitle = (hasUnread: boolean, page?: string | null) =>
  brandDocumentTitle(`${hasUnread ? "* " : ""}${page ? `${page} · ` : ""}`);
const faviconUrl = () => brandFaviconUrl();
const MESSAGE_TYPE = "waddle:unread-count";

interface TabUnreadIndicatorOptions {
  /** The open room, direct message or page, named ahead of the product. */
  pageTitle?: Readonly<Ref<string | null>>;
  onServiceWorkerUnreadCount?: (unreadCount: number) => boolean | Promise<boolean>;
  shouldAcceptServiceWorkerUnreadCount?: () => boolean;
}

type BadgeNavigator = Navigator & {
  setAppBadge?: (contents?: number) => Promise<void>;
  clearAppBadge?: () => Promise<void>;
};

type FaviconLink = HTMLLinkElement & {
  href: string;
};

interface FaviconSnapshot {
  link: FaviconLink;
  href: string;
  type: string | null;
  sizes: string | null;
}

export function useChatTabUnreadIndicator(
  tabUnreadCount: Readonly<Ref<number>>,
  appBadgeUnreadCount: Readonly<Ref<number>>,
  options: TabUnreadIndicatorOptions = {},
) {
  if (typeof window === "undefined" || typeof document === "undefined") {
    return { stop: () => {} };
  }

  const faviconLinks = ensureFaviconLinks();
  let unreadFaviconHref: string | null = null;
  let faviconGeneration = 0;
  let serviceWorkerRefreshId = 0;
  let deferLocalUnreadUpdates = false;
  let deferredLocalUnreadChanged = false;
  let disposed = false;

  async function applyTabUnread(hasUnread: boolean) {
    const generation = ++faviconGeneration;
    document.title = tabTitle(hasUnread, options.pageTitle?.value);
    if (!hasUnread) {
      restoreFaviconLinks(faviconLinks);
      return;
    }

    try {
      unreadFaviconHref ??= await drawUnreadFavicon();
    } catch {
      unreadFaviconHref = faviconUrl();
    }
    if (disposed || generation !== faviconGeneration) return;
    for (const snapshot of faviconLinks) {
      snapshot.link.href = unreadFaviconHref;
      snapshot.link.setAttribute("href", unreadFaviconHref);
      snapshot.link.setAttribute("type", "image/png");
    }
  }

  const stopTabWatch = watch(
    () => normalizeUnreadCount(tabUnreadCount.value) > 0,
    applyTabUnread,
    { immediate: true },
  );
  const stopTitleWatch = watch(
    () => options.pageTitle?.value,
    (page) => { document.title = tabTitle(normalizeUnreadCount(tabUnreadCount.value) > 0, page); },
  );
  const stopAppBadgeWatch = watch(
    appBadgeUnreadCount,
    (count) => {
      if (deferLocalUnreadUpdates) {
        deferredLocalUnreadChanged = true;
        return;
      }
      void updateAppBadge(normalizeUnreadCount(count));
    },
    { immediate: true },
  );

  const handleServiceWorkerMessage = (event: MessageEvent) => {
    if (disposed) return;
    const data = event.data as { type?: string; unreadCount?: unknown } | undefined;
    if (data?.type !== MESSAGE_TYPE) return;
    // A tab that cannot read its inbox yet (loading, reconnecting) has no
    // count of its own: the badge the service worker just set stands.
    if (options.shouldAcceptServiceWorkerUnreadCount && !options.shouldAcceptServiceWorkerUnreadCount()) return;
    const serviceWorkerUnreadCount = normalizeUnreadCount(data.unreadCount);
    const refreshId = ++serviceWorkerRefreshId;
    deferLocalUnreadUpdates = true;
    deferredLocalUnreadChanged = false;
    void updateAppBadge(serviceWorkerUnreadCount);
    void Promise.resolve(options.onServiceWorkerUnreadCount?.(serviceWorkerUnreadCount))
      .catch(() => false)
      .then((didRefresh) => {
        if (disposed || refreshId !== serviceWorkerRefreshId) return;
        const shouldApplyLocalUnread = didRefresh || deferredLocalUnreadChanged;
        deferLocalUnreadUpdates = false;
        deferredLocalUnreadChanged = false;
        if (shouldApplyLocalUnread) {
          void updateAppBadge(normalizeUnreadCount(appBadgeUnreadCount.value));
        }
      });
  };

  navigator.serviceWorker?.addEventListener("message", handleServiceWorkerMessage);

  function stop() {
    if (disposed) return;
    disposed = true;
    faviconGeneration += 1;
    serviceWorkerRefreshId += 1;
    deferLocalUnreadUpdates = false;
    deferredLocalUnreadChanged = false;
    stopTabWatch();
    stopTitleWatch();
    stopAppBadgeWatch();
    navigator.serviceWorker?.removeEventListener("message", handleServiceWorkerMessage);
    document.title = tabTitle(false);
    restoreFaviconLinks(faviconLinks);
    void updateAppBadge(0);
  }

  if (getCurrentInstance()) {
    onUnmounted(stop);
  }

  return { stop };
}

function normalizeUnreadCount(value: unknown): number {
  const parsed = typeof value === "number" ? value : Number(value ?? 0);
  if (!Number.isFinite(parsed) || parsed <= 0) return 0;
  return Math.floor(parsed);
}

function ensureFaviconLinks(): FaviconSnapshot[] {
  const existing = Array.from(document.querySelectorAll<HTMLLinkElement>('link[rel~="icon"]'));
  if (existing.length > 0) return existing.map((link) => snapshotFaviconLink(link as FaviconLink));

  const link = document.createElement("link") as FaviconLink;
  link.rel = "icon";
  link.type = "image/png";
  link.setAttribute("sizes", "32x32");
  link.href = faviconUrl();
  link.setAttribute("href", faviconUrl());
  document.head.appendChild(link);
  return [snapshotFaviconLink(link)];
}

function snapshotFaviconLink(link: FaviconLink): FaviconSnapshot {
  return {
    link,
    href: link.getAttribute("href") || link.href || faviconUrl(),
    type: link.getAttribute("type"),
    sizes: link.getAttribute("sizes"),
  };
}

function restoreFaviconLinks(links: FaviconSnapshot[]) {
  for (const snapshot of links) {
    snapshot.link.href = snapshot.href;
    snapshot.link.setAttribute("href", snapshot.href);
    restoreOptionalAttribute(snapshot.link, "type", snapshot.type);
    restoreOptionalAttribute(snapshot.link, "sizes", snapshot.sizes);
  }
}

function restoreOptionalAttribute(link: FaviconLink, name: string, value: string | null) {
  if (value === null) {
    link.removeAttribute(name);
    return;
  }
  link.setAttribute(name, value);
}

async function updateAppBadge(count: number) {
  const badgeNavigator = navigator as BadgeNavigator;
  try {
    if (count > 0 && typeof badgeNavigator.setAppBadge === "function") {
      await badgeNavigator.setAppBadge(count);
      return;
    }
    if (count === 0 && typeof badgeNavigator.clearAppBadge === "function") {
      await badgeNavigator.clearAppBadge();
    }
  } catch {
    // best-effort browser chrome integration
  }
}

async function drawUnreadFavicon(): Promise<string> {
  const image = await loadImage(faviconUrl());
  const canvas = document.createElement("canvas");
  const size = 32;
  canvas.width = size;
  canvas.height = size;
  const context = canvas.getContext("2d");
  if (!context) return faviconUrl();

  context.drawImage(image, 0, 0, size, size);
  context.fillStyle = "#dc2626";
  context.lineWidth = 2;
  context.strokeStyle = "#ffffff";
  context.beginPath();
  context.arc(28, 4, 5, 0, Math.PI * 2);
  context.fill();
  context.stroke();

  return canvas.toDataURL("image/png");
}

function loadImage(src: string): Promise<HTMLImageElement> {
  return new Promise((resolve, reject) => {
    const image = new Image();
    image.onload = () => resolve(image);
    image.onerror = () => reject(new Error(`Failed to load favicon ${src}`));
    image.src = src;
  });
}
