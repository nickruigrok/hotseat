import { defineConfig } from "vite-plus";

export default defineConfig({
  pack: {
    dts: true,
    entry: ["src/index.ts"],
    format: "esm",
    // Sources only: the tests import the viewer's test socket, which the
    // declaration build would otherwise emit beside its source.
    tsconfig: "tsconfig.build.json",
  },
  test: {
    environment: "happy-dom",
    name: "react",
  },
});
