import "@/styles/global.css";
import "./fonts.css";
import { createApp, type App } from "vue";
import { consumeRedirectSession } from "@/auth/redirect-session";
import { suspendCallForPageHide } from "@/lib/calls/call-controls";
import { setAssetBase } from "@/lib/asset-url";
import { brandDocumentTitle, setBrand, setHomeserverLocked, type Brand } from "@/lib/brand";
import { normalizeHomeServer } from "@/auth/home-server";
import queryClientPlugin from "@/vue-app";
import EmbedRoot from "./EmbedRoot.vue";

export interface WaddleChatConfig {
  /** Homeserver origin, e.g. `https://waddle.rawkode.chat`. */
  serverUrl: string;
  /**
   * Where the package's static files (favicons, call backgrounds, MediaPipe)
   * are served from. Defaults to `/_waddle/`. Files the bundle imports itself
   * (illustrations, worklets, WASM) resolve next to the bundle and need no
   * configuration.
   */
  assetBase?: string;
  /** Name, logo, favicon, tab title and theme variables; defaults to Waddle's. */
  brand?: Brand;
  /**
   * Hide the homeserver picker on the sign-in screen: the host fixes which
   * server the client uses. Default false.
   */
  lockHomeserver?: boolean;
}

export interface WaddleChatHandle {
  unmount(): void;
}

interface Mounted {
  el: Element;
  clearVars: () => void;
  handle: WaddleChatHandle;
  ready: Promise<void>;
  app: App | null;
  torndown: boolean;
}

let active: Mounted | null = null;

/**
 * Mount the chat into `el`. Mounting the same element again returns the live
 * handle; mounting a second element throws, because the client keeps one
 * connection store per page. The slot is claimed before anything is awaited,
 * so overlapping calls cannot create two apps.
 */
export async function mount(el: Element, config: WaddleChatConfig): Promise<WaddleChatHandle> {
  if (active) {
    if (active.el !== el) throw new Error("Waddle chat is already mounted on another element");
    await active.ready;
    return active.handle;
  }
  const serverUrl = normalizeHomeServer(config.serverUrl);
  if (!serverUrl) throw new Error(`Invalid Waddle serverUrl: ${config.serverUrl}`);

  const entry: Mounted = {
    el,
    clearVars: () => {},
    app: null,
    torndown: false,
    ready: Promise.resolve(),
    handle: {
      unmount() {
        // A handle only ever tears down its own mount.
        if (entry.torndown) return;
        entry.torndown = true;
        // Same media-only teardown as a page hide: stops camera, microphone
        // and the LiveKit room; the call itself can still be resumed.
        suspendCallForPageHide();
        entry.app?.unmount();
        entry.clearVars();
        if (active === entry) active = null;
      },
    },
  };
  active = entry;

  entry.ready = (async () => {
    setAssetBase(config.assetBase ?? "/_waddle/");
    setBrand(config.brand);
    setHomeserverLocked(config.lockHomeserver === true);
    entry.clearVars = applyBrandVars(el.ownerDocument, config.brand?.cssVars);
    el.ownerDocument.title = brandDocumentTitle();
    // The sign-in return hash must be consumed and cleared before any host
    // router sees it.
    await consumeRedirectSession().catch(() => {});
    if (entry.torndown) return;
    const app = createApp(EmbedRoot, { serverBaseUrl: serverUrl });
    queryClientPlugin(app);
    app.mount(el);
    entry.app = app;
  })();
  try {
    await entry.ready;
  } catch (error) {
    entry.handle.unmount();
    throw error;
  }
  return entry.handle;
}

/** Set the brand's CSS variables on the document root; returns the undo. */
function applyBrandVars(doc: Document, vars: Record<string, string> | undefined): () => void {
  const root = doc.documentElement;
  const names = Object.keys(vars ?? {});
  for (const name of names) {
    if (!name.startsWith("--")) throw new Error(`brand.cssVars key must be a custom property: ${name}`);
    root.style.setProperty(name, vars?.[name] ?? "");
  }
  return () => {
    for (const name of names) root.style.removeProperty(name);
  };
}
