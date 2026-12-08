/**
 * Commits and pull requests name only the people who wrote them: no AI
 * co-author trailers, "Generated with" footers or links to an agent's
 * session. The commit-msg hook checks each commit message; CI checks every
 * commit of a pull request and its description.
 *
 * usage: check-attribution.ts [file...]   reads stdin without a file
 */
import { readFileSync } from "node:fs";

/** AI coding tools and their makers, as they appear in names, emails and bot logins. */
const aiTools = [
  "aider",
  "all-hands",
  "amazon-q-developer",
  "ampcode",
  "anthropic",
  "antigravity",
  "augment",
  "bugbot",
  "capy",
  "charm\\.land",
  "chatgpt",
  "claude",
  "cline",
  "codeium",
  "coderabbit",
  "codex",
  "cody",
  "copilot",
  "crush",
  "cubic",
  "cursor",
  "devin",
  "factory-droid",
  "factory\\.ai",
  "gemini",
  "google-labs-jules",
  "goose",
  "greptile",
  "happycapy",
  "jules",
  "junie",
  "kilo-code",
  "kilocode",
  "kiro",
  "lovable",
  "mentat",
  "openai",
  "opencode",
  "openhands",
  "plandex",
  "pullfrog",
  "qodo",
  "replit",
  "roo-code",
  "sourcery",
  "sweep",
  "tabnine",
  "trae",
  "warp-agent",
  "warp\\.dev",
  "windsurf",
].join("|");

/** Automated non-AI maintenance bots allowed as commit authors. */
const allowedBots =
  /^\s*co-authored-by:.*\b(?:dependabot|renovate|github-actions)\[bot\]/iu;

/** Co-authors that are AI tools (by name, email or non-maintenance bot login). */
const aiCoAuthor = new RegExp(
  `^\\s*co-authored-by:.*(?:\\b(?:${aiTools})\\b|\\[bot\\])`,
  "iu"
);

/**
 * Footers and trailers agents add to what they write. A footer opens its
 * line, after any emoji or Markdown around it, so a sentence that quotes
 * one is left alone.
 */
const aiFooters: readonly RegExp[] = [
  new RegExp(
    `^[^\\p{L}\\p{N}]*(?:generated|created|authored|written|built|made) (?:with|by) \\[?(?:ai|llm|${aiTools})(?![\\p{L}\\p{N}])`,
    "iu"
  ),
  /^\s*(?:ai-)?assisted-by:/iu,
  /^\s*generated-by:/iu,
  /^\s*made-with:/iu,
  /^\s*(?:claude|cursor|codex)-session:/iu,
  /^\s*amp-thread-id:/iu,
  /https:\/\/claude\.ai\/code\/session_/u,
  /https:\/\/ampcode\.com\/threads\//u,
  /https:\/\/app\.devin\.ai\/sessions\//u,
  /https:\/\/chatgpt\.com\/codex\/tasks\//u,
  /https:\/\/(?:www\.)?capy\.ai\//u,
];

const isAiAttributionLine = (line: string): boolean => {
  if (aiCoAuthor.test(line) && !allowedBots.test(line)) {
    return true;
  }
  return aiFooters.some((footer) => footer.test(line));
};

/** The lines of `text` that credit an AI tool, numbered from 1. */
export const findAiAttribution = (
  text: string
): { line: number; text: string }[] =>
  text
    .split("\n")
    .map((line, index) => ({ line: index + 1, text: line.trim() }))
    .filter(({ text: line }) => isAiAttributionLine(line));

if (import.meta.main) {
  const files = process.argv.slice(2);
  const sources = files.length > 0 ? files : [0];
  const found = sources.flatMap((source) =>
    findAiAttribution(readFileSync(source, "utf-8")).map(
      ({ line, text }) =>
        `  ${source === 0 ? "stdin" : source}:${line}: ${text}`
    )
  );
  if (found.length > 0) {
    console.error(
      `Remove the AI attribution; commits and pull requests name only the people who wrote them:\n${found.join("\n")}`
    );
    process.exit(1);
  }
}
