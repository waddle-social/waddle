export interface WaddleChatBrand {
  /** The product name shown in the UI, notifications and the tab title. */
  name: string;
  /** URL of the logo image; defaults to the packaged Waddle mark. */
  logo?: string;
  /** URL of the 32px favicon used for the unread-tab indicator. */
  favicon?: string;
  /** Tab title template; `{name}` is replaced. Defaults to `{name}`. */
  documentTitle?: string;
  /** CSS custom properties set on the document root (keys start with `--`). */
  cssVars?: Record<string, string>;
}

export interface WaddleChatConfig {
  /** Homeserver origin, e.g. `https://waddle.example.org`. */
  serverUrl: string;
  /** Where the packaged static files are served from; default `/_waddle/`. */
  assetBase?: string;
  brand?: WaddleChatBrand;
  /** Hide the homeserver picker on the sign-in screen. */
  lockHomeserver?: boolean;
}

export interface WaddleChatHandle {
  unmount(): void;
}

export function mount(el: Element, config: WaddleChatConfig): Promise<WaddleChatHandle>;
