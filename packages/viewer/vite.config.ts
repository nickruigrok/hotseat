import { defineConfig } from "vite-plus";

export default defineConfig({
  pack: [
    {
      dts: true,
      entry: ["src/index.ts", "src/element.ts"],
      format: "esm",
    },
    // The host's viewer page, one script the host builds in and serves
    // inline: CI checks it is committed as built. Never cleaned, as its
    // folder holds the host's sources.
    {
      clean: false,
      dts: false,
      entry: { viewer_page: "src/host-page.ts" },
      format: "iife",
      minify: true,
      outDir: "../../crates/hotseat-host/src",
      outputOptions: { entryFileNames: "[name].js" },
      platform: "browser",
    },
  ],
  test: {
    environment: "happy-dom",
    name: "viewer",
  },
});
