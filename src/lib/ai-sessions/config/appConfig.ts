import type { AppId } from "@/types";

/** 会话页支持的全部应用（与 cc-switch SESSION_APP_IDS 对齐）。 */
export const SESSION_APP_IDS: AppId[] = [
  "claude",
  "codex",
  "gemini",
  "grokbuild",
  "opencode",
  "openclaw",
  "hermes",
  "pi",
  "kimi",
  "dsh",
  "mcode",
  "agy",
  "omp",
  "copilot",
  "workbuddy",
  "codebuddy",
  "zcode",
];

export const DEFAULT_VISIBLE_APPS: Record<string, boolean> = Object.fromEntries(
  SESSION_APP_IDS.map((app) => [app, true]),
);
