import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  languagesForModel,
  normalizeLanguageForModel,
} from "../src/lib/model-languages.ts";

const uiRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const appSource = readFileSync(resolve(uiRoot, "src/App.svelte"), "utf8");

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

assertIncludes(
  appSource,
  '<option value="qwen">模型一 Qwen（当前推荐）</option>',
  "model one is Qwen and marked as the default",
);

assertIncludes(
  appSource,
  '<option value="doubao">模型二 豆包</option>',
  "model two is Doubao",
);

assertMatches(
  appSource,
  /model:\s*"qwen",/,
  "settings defaults use model one (Qwen)",
);

assertMatches(
  appSource,
  /let model = \$state<ModelType>\("qwen"\);/,
  "component state defaults to model one",
);

assertMatches(
  appSource,
  /loaded\.get<ModelType>\("model"\)\) \?\? "qwen";/,
  "stored settings fallback defaults to model one",
);

assertIncludes(appSource, "<span>母语</span>", "language source label is user-facing mother tongue");

assertIncludes(appSource, "<span>外语</span>", "language target label is user-facing foreign language");

assertIncludes(
  appSource,
  '{ label: "本机母语译外语", value: "zh2_target", help: "物理麦 → 物理扬" },',
  "local mother-to-foreign mode label matches language semantics",
);

assertIncludes(
  appSource,
  '{ label: "本机外语译母语", value: "source2_zh", help: "物理麦 → 物理扬" },',
  "local foreign-to-mother mode label matches language semantics",
);

assertMatches(
  appSource,
  /let languageOptions = \$derived\(languagesForModel\(model\)\);/,
  "language options depend on the selected model",
);

assertMatches(
  appSource,
  /sourceLanguage = normalizeLanguageForModel\([\s\S]*?loadedModel,[\s\S]*?\);/,
  "stored source language is normalized for the selected model",
);

assertMatches(
  appSource,
  /targetLanguage = normalizeLanguageForModel\([\s\S]*?loadedModel,[\s\S]*?\);/,
  "stored target language is normalized for the selected model",
);

const modelTwoLanguages = languagesForModel("doubao").map((item) => item.code);
if (modelTwoLanguages.join(",") !== "zh,en") {
  throw new Error(`model two languages must be zh/en only, got ${modelTwoLanguages.join(",")}`);
}

if (languagesForModel("qwen").length <= modelTwoLanguages.length) {
  throw new Error("model one should expose the broader multilingual list");
}

if (normalizeLanguageForModel("ja", "zh", "doubao") !== "zh") {
  throw new Error("model two should normalize unsupported saved languages to the fallback");
}

if (normalizeLanguageForModel("ja", "zh", "qwen") !== "ja") {
  throw new Error("model one should keep supported multilingual selections");
}

assertMatches(
  appSource,
  /source_language_recognition:\s*false,/,
  "settings defaults disable source language recognition",
);

assertMatches(
  appSource,
  /let sourceLanguageRecognition = \$state\(false\);/,
  "component state defaults source language recognition to unchecked",
);

assertMatches(
  appSource,
  /sourceLanguageRecognition\s*=\s*\(await loaded\.get<boolean>\("source_language_recognition"\)\)\s*\?\?\s*false;/,
  "stored settings fallback defaults source language recognition to unchecked",
);

assertIncludes(appSource, "<span>App ID</span>", "Doubao exposes the shared app_id setting");
assertIncludes(appSource, "<span>豆包 App Key</span>", "Doubao exposes its app_key setting");
if (appSource.includes("<span>Resource ID</span>")) {
  throw new Error("Doubao resource_id must be fixed in code, not editable in the UI");
}

assertMatches(
  appSource,
  /app_id: appId\.trim\(\),\s*doubao_app_key: doubaoAppKey\.trim\(\),/,
  "session requests carry app credentials without a resource_id override",
);

assertMatches(
  appSource,
  /async function persistSettings\(\) \{[\s\S]*?const snapshot = \{[\s\S]*?qwen_api_key: qwenApiKey,[\s\S]*?app_id: appId,[\s\S]*?doubao_app_key: doubaoAppKey,[\s\S]*?\};\s*if \(!settingsReady \|\| !store\) return;/,
  "provider settings are captured before the first await so Svelte tracks their changes",
);

assertMatches(
  appSource,
  /finally \{\s*loading = false;\s*\}\s*\/\/[^\n]*\n\s*await refreshDevices\(\);/,
  "audio device enumeration cannot keep provider settings disabled",
);

assertMatches(
  appSource,
  /function stop\(\) \{[\s\S]*?const backgroundStop = stopSession\(\)[\s\S]*?running = false;[\s\S]*?await backgroundStop;/,
  "stop restores the UI immediately and only awaits cleanup in the background",
);

assertMatches(
  appSource,
  /if \(generation === sessionGeneration\) handleTranslatorEvent\(event\);/,
  "late events from an old session cannot overwrite a newly started session",
);

console.log("Model settings contract passed.");
