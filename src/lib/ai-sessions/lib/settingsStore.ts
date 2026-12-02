import { DEFAULT_VISIBLE_APPS } from "@/config/appConfig";

const STORAGE_KEY = "petaldesk.aiSessions.settings";

export interface SessionSettings {
  visibleApps: Record<string, boolean>;
  sessionContentSearchEnabled: boolean;
  preferredTerminal: string;
}

export const DEFAULT_SESSION_SETTINGS: SessionSettings = {
  visibleApps: { ...DEFAULT_VISIBLE_APPS },
  sessionContentSearchEnabled: true,
  preferredTerminal: "terminal",
};

export function readSessionSettings(): SessionSettings {
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY);
    if (!raw) return { ...DEFAULT_SESSION_SETTINGS };
    const parsed = JSON.parse(raw) as Partial<SessionSettings>;
    return {
      ...DEFAULT_SESSION_SETTINGS,
      ...parsed,
      visibleApps: {
        ...DEFAULT_VISIBLE_APPS,
        ...(parsed.visibleApps ?? {}),
      },
    };
  } catch {
    return { ...DEFAULT_SESSION_SETTINGS };
  }
}

export function writeSessionSettings(settings: SessionSettings): void {
  try {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(settings));
  } catch {
    // 存不了就只在本次生效
  }
}
