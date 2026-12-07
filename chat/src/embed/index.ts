import "@/styles/global.css";
import "./fonts.css";
import { createApp, type App } from "vue";
import { consumeRedirectSession } from "@/auth/redirect-session";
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

let active: { el: Element; app: App } | null = null;

/**
 * Mount the chat into `el`. Mounting the same element again returns the live
 * handle; mounting a second element throws, because the client keeps one
 * connection store per page.
 */
export async function mount(el: Element, config: WaddleChatConfig): Promise<WaddleChatHandle> {
  if (active) {
    if (active.el === el) return { unmount };
    throw new Error("Waddle chat is already mounted on another element");
  }
  const serverUrl = normalizeHomeServer(config.serverUrl);
  if (!serverUrl) throw new Error(`Invalid Waddle serverUrl: ${config.serverUrl}`);

  setAssetBase(config.assetBase ?? "/_waddle/");
  // The sign-in return hash must be consumed and cleared before any host
  // router sees it.
  await consumeRedirectSession().catch(() => {});

  const app = createApp(EmbedRoot, { serverBaseUrl: serverUrl });
  queryClientPlugin(app);
  app.mount(el);
  active = { el, app };
  return { unmount };
}

function unmount(): void {
  active?.app.unmount();
  active = null;
}
