/** 界面语言的唯一来源（PetalDesk 只用简体中文，保留原结构以便格式化函数工作）。 */
export const LANGUAGES = [
  { id: "zh", labelKey: "settings.languageOptionChinese", locale: "zh-CN" },
  {
    id: "zh-TW",
    labelKey: "settings.languageOptionTraditionalChinese",
    locale: "zh-TW",
  },
  { id: "en", labelKey: "settings.languageOptionEnglish", locale: "en-US" },
] as const;

export type Language = (typeof LANGUAGES)[number]["id"];

export const DEFAULT_LANGUAGE: Language = "zh";

export const isLanguage = (value: unknown): value is Language =>
  LANGUAGES.some((language) => language.id === value);

export const normalizeLanguageTag = (tag: string): string =>
  tag.toLowerCase().replace(/_/g, "-");

export function isTraditionalChineseTag(tag: string): boolean {
  return ["zh-tw", "zh-hk", "zh-mo", "zh-hant"].some(
    (prefix) => tag === prefix || tag.startsWith(`${prefix}-`),
  );
}

export function languageFromLocale(locale: string): Language {
  const tag = locale.toLowerCase();
  if (!tag) return DEFAULT_LANGUAGE;
  if (isTraditionalChineseTag(tag)) return "zh-TW";
  const primary = tag.split("-")[0];
  const match = LANGUAGES.find((language) => language.id === primary);
  return match ? match.id : "en";
}
