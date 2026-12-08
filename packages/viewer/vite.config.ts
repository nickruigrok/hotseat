import { defineConfig } from "vite-plus";

export default defineConfig({
  pack: {
    dts: true,
    entry: ["src/index.ts", "src/element.ts"],
    format: "esm",
  },
  test: {
    environment: "happy-dom",
    name: "viewer",
  },
});
