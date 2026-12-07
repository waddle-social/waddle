import "@/styles/global.css";
import "./fonts.css";
import { createApp, type App } from "vue";
import { consumeRedirectSession } from "@/auth/redirect-session";
import { suspendCallForPageHide } from "@/lib/calls/call-controls";
import { setAssetBase } from "@/lib/asset-url";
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
}

export interface WaddleChatHandle {
  unmount(): void;
}

interface Mounted {
  el: Element;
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
        if (active === entry) active = null;
      },
    },
  };
  active = entry;

  entry.ready = (async () => {
    setAssetBase(config.assetBase ?? "/_waddle/");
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
