import { useCallback } from "react";

type TranslateOptions = Record<string, unknown> & { defaultValue?: string };

/** cc-switch 语言包里没有 defaultValue 的少量 key，这里补上简体中文。 */
const ZH: Record<string, string> = {
  "sessionManager.justNow": "刚刚",
  "sessionManager.minutesAgo": "{{count}} 分钟前",
  "sessionManager.hoursAgo": "{{count}} 小时前",
  "sessionManager.daysAgo": "{{count}} 天前",
  "sessionManager.piRelativeSessionDir": "Pi 的会话目录是相对项目目录的：",
  "header.windowMinimize": "最小化",
  "header.windowMaximize": "最大化",
  "header.windowRestore": "还原",
  "header.windowClose": "关闭",
  "common.unknown": "未知",
  "usage.justNow": "刚刚",
};

function interpolate(template: string, options: TranslateOptions): string {
  return template.replace(/\{\{\s*([\w.]+)\s*\}\}/g, (_, key: string) => {
    const value = options[key];
    return value === undefined || value === null ? "" : String(value);
  });
}

/**
 * PetalDesk 的 AI 会话只提供简体中文界面。cc-switch 的组件全部带中文
 * defaultValue，这里直接用 defaultValue 做 i18next 的替身，保持文案一致。
 */
export function useTranslation() {
  const t = useCallback(
    (key: string, options?: TranslateOptions) => {
      const raw = options?.defaultValue ?? ZH[key] ?? key;
      return typeof raw === "string" ? interpolate(raw, options ?? {}) : key;
    },
    [],
  );
  return {
    t,
    i18n: {
      language: "zh-CN",
      resolvedLanguage: "zh-CN",
      changeLanguage: async () => undefined,
    },
  };
}
