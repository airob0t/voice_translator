import type { ModelType } from "./ipc";

export type LanguageOption = { label: string; code: string };

// Qwen (model 1) languages with audio + text output.
export const MODEL_TWO_LANGUAGES: LanguageOption[] = [
  { label: "中文", code: "zh" },
  { label: "英语", code: "en" },
  { label: "阿拉伯语", code: "ar" },
  { label: "德语", code: "de" },
  { label: "法语", code: "fr" },
  { label: "西班牙语", code: "es" },
  { label: "葡萄牙语", code: "pt" },
  { label: "印度尼西亚语", code: "id" },
  { label: "意大利语", code: "it" },
  { label: "韩语", code: "ko" },
  { label: "俄语", code: "ru" },
  { label: "泰语", code: "th" },
  { label: "越南语", code: "vi" },
  { label: "日语", code: "ja" },
  { label: "土耳其语", code: "tr" },
  { label: "印地语", code: "hi" },
  { label: "马来语", code: "ms" },
  { label: "荷兰语", code: "nl" },
  { label: "乌尔都语", code: "ur" },
  { label: "挪威语", code: "nb" },
  { label: "瑞典语", code: "sv" },
  { label: "丹麦语", code: "da" },
  { label: "希伯来语", code: "he" },
  { label: "芬兰语", code: "fi" },
  { label: "波兰语", code: "pl" },
  { label: "冰岛语", code: "is" },
  { label: "捷克语", code: "cs" },
  { label: "菲律宾语", code: "fil" },
  { label: "波斯语", code: "fa" },
];

const MODEL_ONE_LANGUAGE_CODES = new Set(["zh", "en"]);
const MODEL_TWO_LANGUAGE_CODES = new Set(MODEL_TWO_LANGUAGES.map((item) => item.code));

export const MODEL_ONE_LANGUAGES = MODEL_TWO_LANGUAGES.filter((item) =>
  MODEL_ONE_LANGUAGE_CODES.has(item.code),
);

export const DEFAULT_SOURCE_LANGUAGE = "zh";
export const DEFAULT_TARGET_LANGUAGE = "en";

export function languagesForModel(model: ModelType): LanguageOption[] {
  return model === "doubao" ? MODEL_ONE_LANGUAGES : MODEL_TWO_LANGUAGES;
}

export function normalizeLanguageForModel(
  value: string | null | undefined,
  fallback: string,
  model: ModelType,
): string {
  const codes = model === "doubao" ? MODEL_ONE_LANGUAGE_CODES : MODEL_TWO_LANGUAGE_CODES;
  return value && codes.has(value) ? value : fallback;
}
