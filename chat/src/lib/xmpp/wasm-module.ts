export type WasmModule = typeof import("@waddle/xmpp-client-wasm");

let wasmModulePromise: Promise<WasmModule> | null = null;

/** Load and initialize the shared Rust client once per page. */
export async function loadWasmModule(): Promise<WasmModule> {
  if (!wasmModulePromise) {
    wasmModulePromise = import("@waddle/xmpp-client-wasm").then(async (mod) => {
      if (typeof mod.default === "function") {
        await mod.default();
      }
      // Install the spec-conformant XEP-0392 colour (SHA-1 hue through
      // HSLuv). Until this runs, chat-ui renders the static colour.
      const { setConsistentColorBackend } = await import("@/lib/chat-ui");
      setConsistentColorBackend(mod.xep0392_consistent_color);
      return mod;
    });
  }
  return wasmModulePromise;
}
