// Minimal Astro host for the packaged chat (dist-pkg/): what an embedding
// site such as rawkode.chat does. Built and loaded by `bun run smoke:pkg`.
import { defineConfig } from "astro/config";
import waddleChat from "../../dist-pkg/astro/index.mjs";

export default defineConfig({
  output: "static",
  integrations: [
    waddleChat({
      serverUrl: "https://chat.invalid",
      lockHomeserver: true,
      brand: { name: "Fixture Chat", cssVars: { "--waddle-fixture": "on" } },
    }),
  ],
});
