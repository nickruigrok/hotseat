import ultracite from "ultracite/oxfmt";
import antiSlop from "ultracite/oxlint/anti-slop";
import core from "ultracite/oxlint/core";
import react from "ultracite/oxlint/react";
import vitest from "ultracite/oxlint/vitest";
import { defineConfig } from "vite-plus";

/** Rust's build output, the packages' bundles and the host's built scripts. */
const generated = [
  "target/**",
  "**/dist/**",
  "crates/hotseat-host/src/viewer_page.js",
  "crates/hotseat-host/src/audio_worklet.js",
];

export default defineConfig({
  fmt: {
    ...ultracite,
    ignorePatterns: [...(ultracite.ignorePatterns ?? []), ...generated],
  },
  lint: {
    extends: [core, react, vitest],
    ignorePatterns: [...(core.ignorePatterns ?? []), ...generated],
    jsPlugins: [...(antiSlop.jsPlugins ?? [])],
    options: {
      // No warning tier: a rule is either an error or off.
      denyWarnings: true,
      // A disable comment that no longer suppresses anything must go.
      reportUnusedDisableDirectives: "error",
      typeAware: true,
      typeCheck: true,
    },
    rules: {
      // From Ultracite's anti-slop preset, the rules that stop code from
      // silencing the type checker.
      "anti-slop/no-chained-type-assertions": "error",
      "anti-slop/no-widen-then-assert": "error",
      "anti-slop/require-safety-comment-for-type-assertion": "error",
    },
  },
  test: {
    projects: [
      "packages/*",
      {
        test: {
          environment: "node",
          include: ["scripts/**/*.test.ts"],
          name: "scripts",
        },
      },
    ],
  },
});
