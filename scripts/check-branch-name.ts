/**
 * Branch names are `<type>/<kebab-description>`, with Conventional Commits'
 * types: `feat/wayland-compositor`, `fix/audio-jitter-buffer`. Checks the
 * branch in `GITHUB_HEAD_REF` (pull requests in CI) or the current branch.
 *
 * usage: check-branch-name.ts
 */
import { execFileSync } from "node:child_process";

const TYPES = [
  "build",
  "chore",
  "ci",
  "docs",
  "feat",
  "fix",
  "perf",
  "refactor",
  "revert",
  "style",
  "test",
];
const PATTERN = new RegExp(
  `^(?:${TYPES.join("|")})/[a-z0-9]+(?:-[a-z0-9]+)*$`,
  "u"
);
// main itself, and branches dependency bots open.
const EXEMPT = /^(?:main|renovate\/.+|dependabot\/.+)$/u;

const headRef = process.env.GITHUB_HEAD_REF ?? "";
const branch =
  headRef === ""
    ? execFileSync("git", ["branch", "--show-current"], {
        encoding: "utf-8",
      }).trim()
    : headRef;

if (!(EXEMPT.test(branch) || PATTERN.test(branch))) {
  console.error(
    `Branch "${branch}" should be <type>/<kebab-description>, e.g. feat/wayland-compositor.\nTypes: ${TYPES.join(", ")}.\nRename it with: git branch -m <new-name>`
  );
  process.exit(1);
}
