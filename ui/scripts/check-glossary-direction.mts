import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const uiRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const appSource = readFileSync(resolve(uiRoot, "src/App.svelte"), "utf8");
const cssSource = readFileSync(resolve(uiRoot, "src/app.css"), "utf8");

function assertIncludes(source: string, expected: string, message: string) {
  if (!source.includes(expected)) {
    throw new Error(`${message}: missing ${expected}`);
  }
}

function assertMatches(source: string, pattern: RegExp, message: string) {
  if (!pattern.test(source)) {
    throw new Error(`${message}: missing ${pattern}`);
  }
}

assertMatches(
  appSource,
  /function glossaryTermValidationIssue\([\s\S]*?if \(!term\.enabled\) return null;\s*if \(!glossaryTermMatchesActiveDirection\(term\)\) return null;/,
  "validation skips saved terms for non-current language directions",
);

assertMatches(
  appSource,
  /function glossaryDuplicateIssue\([\s\S]*?if \(!key\) return null;\s*if \(!glossaryTermMatchesActiveDirection\(term\)\) return null;/,
  "duplicate warnings are scoped to the current language direction",
);

assertMatches(
  appSource,
  /function glossaryTermNeedsAttention\([\s\S]*?return Boolean\(glossaryTermValidationIssue\(term\) \|\| glossaryDuplicateIssue\(term\)\);/,
  "non-current directions are not counted as issues needing attention",
);

assertIncludes(
  appSource,
  "其他方向术语已保存，本次会话不使用",
  "inactive directions are described as informational saved terms instead of invalid configuration",
);

assertIncludes(
  appSource,
  "另有 ${glossaryInactiveDirectionCount} 条其他方向术语已保存，本次不使用",
  "session preview separates inactive saved directions from actionable issues",
);

assertMatches(
  appSource,
  /class:inactive-direction=\{Boolean\([\s\S]*inactiveDirection && !validationIssue && !duplicateIssue[\s\S]*\)\}/,
  "inactive direction rows use a neutral class instead of the warning class",
);

assertIncludes(
  cssSource,
  ".glossary-term-row.inactive-direction",
  "inactive direction rows have neutral styling",
);

assertIncludes(
  cssSource,
  ".glossary-row-message.info",
  "inactive direction row message has informational styling",
);

console.log("Glossary direction contract passed.");
