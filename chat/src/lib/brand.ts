/**
 * Who the client presents itself as. waddle.chat uses the defaults; an
 * embedding host (rawkode.chat) sets its own through `mount({ brand })`.
 * Only what the user sees is branded: names, the logo, the tab title and
 * theme variables. Protocol identifiers stay Waddle's.
 */

export interface Brand {
  /** The product name shown in the UI, notifications and the tab title. */
  name: string;
  /** URL of the logo image; defaults to the packaged Waddle mark. */
  logo?: string;
  /** URL of the 32px favicon (used for the unread-tab indicator); defaults to the packaged Waddle icon. */
  favicon?: string;
  /** Tab title template; `{name}` is replaced. Defaults to `{name}`. */
  documentTitle?: string;
  /** CSS custom properties applied to the document root (`--waddle-*` or token overrides). */
  cssVars?: Record<string, string>;
}

import { assetUrl } from "@/lib/asset-url";

const DEFAULT_BRAND: Brand = { name: "Waddle" };

let current: Brand = DEFAULT_BRAND;
let lockedHomeserver = false;

export function setBrand(brand: Brand | undefined): void {
  current = brand ? { ...DEFAULT_BRAND, ...brand } : DEFAULT_BRAND;
}

export function brandName(): string {
  return current.name;
}

export function brandLogoUrl(): string {
  return current.logo ?? assetUrl("waddle-logo.svg");
}

export function brandFaviconUrl(): string {
  return current.favicon ?? assetUrl("favicon-32x32.png");
}

export function brandDocumentTitle(prefix = ""): string {
  return `${prefix}${(current.documentTitle ?? "{name}").replaceAll("{name}", current.name)}`;
}

/** Hide the homeserver picker: the host fixes which server the client uses. */
export function setHomeserverLocked(locked: boolean): void {
  lockedHomeserver = locked;
}

export function isHomeserverLocked(): boolean {
  return lockedHomeserver;
}
