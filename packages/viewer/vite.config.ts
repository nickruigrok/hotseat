import { defineConfig } from "vite-plus";

/**
 * A script the host builds in or serves, as one file: CI checks it is
 * committed as built. Never cleaned, as its folder holds the host's sources.
 */
const hostScript = {
  clean: false,
  dts: false,
  format: "iife",
  minify: true,
  outDir: "../../crates/hotseat-host/src",
  outputOptions: { entryFileNames: "[name].js" },
  platform: "browser",
} as const;

export default defineConfig({
  pack: [
    {
      dts: true,
      entry: ["src/index.ts", "src/element.ts"],
      format: "esm",
    },
    // The host's viewer page, served inline.
    { ...hostScript, entry: { viewer_page: "src/host-page.ts" } },
    // Its audio worklet, served at `/viewer/audio-worklet.js`.
    { ...hostScript, entry: { audio_worklet: "src/host-audio-worklet.ts" } },
  ],
  test: {
    environment: "happy-dom",
    name: "viewer",
  },
});
