import { fileURLToPath } from "node:url";
import vue from "@vitejs/plugin-vue";
import pandacss from "@pandacss/vite";
import { resolveCommitSha } from "./scripts/resolve-commit-sha.mjs";
import { waddleEmitAssets, waddleEmitPublic } from "./scripts/vite-plugin-emit-assets.mjs";

// Library build of the chat client: `mount()` from src/embed. Output is one
// flat directory (`dist-lib/`) of ES chunks plus `_waddle/` assets.
export default {
  plugins: [waddleEmitAssets(), waddleEmitPublic(fileURLToPath(new URL("./public", import.meta.url))), vue(), pandacss()],
  define: {
    // Library mode leaves `process.env.NODE_ENV` in dependencies (Vue, ...); a
    // browser has no `process`.
    "process.env.NODE_ENV": JSON.stringify("production"),
    "import.meta.env.PUBLIC_COMMIT_SHA": JSON.stringify(resolveCommitSha()),
    "import.meta.env.PUBLIC_FARO_APP_VERSION": JSON.stringify("1.0.0"),
  },
  resolve: {
    alias: {
      "@": fileURLToPath(new URL("./src", import.meta.url)),
      "styled-system": fileURLToPath(new URL("./styled-system", import.meta.url)),
      events: "events",
    },
  },
  build: {
    outDir: "dist-lib",
    emptyOutDir: true,
    copyPublicDir: false,
    lib: { entry: fileURLToPath(new URL("./src/embed/index.ts", import.meta.url)), formats: ["es"], fileName: "index", cssFileName: "style" },
    rollupOptions: { output: { entryFileNames: "[name].js", chunkFileNames: "[name]-[hash].js" } },
  },
};
