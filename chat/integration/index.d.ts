import type { AstroIntegration } from "astro";

export interface WaddleChatBrand {
  name: string;
  logo?: string;
  favicon?: string;
  documentTitle?: string;
  cssVars?: Record<string, string>;
}

export interface WaddleChatOptions {
  serverUrl: string;
  lockHomeserver?: boolean;
  brand?: WaddleChatBrand;
  route?: boolean;
}

export default function waddleChat(options: WaddleChatOptions): AstroIntegration;

declare module "virtual:waddle-chat/config" {
  const config: {
    serverUrl: string;
    assetBase: string;
    lockHomeserver: boolean;
    brand?: import("./index").WaddleChatBrand;
  };
  export default config;
}
