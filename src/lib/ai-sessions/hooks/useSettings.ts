import { useCallback, useMemo } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { DEFAULT_VISIBLE_APPS } from "@/config/appConfig";
import {
  readSessionSettings,
  writeSessionSettings,
  type SessionSettings,
} from "@/lib/settingsStore";
import { useSettingsQuery } from "@/lib/query";

export interface UseSettingsResult {
  settings: SessionSettings | null;
  isLoading: boolean;
  isSaving: boolean;
  updateSettings: (updates: Partial<SessionSettings>) => void;
  autoSaveSettings: (
    updates: Partial<SessionSettings>,
  ) => Promise<{ requiresRestart: boolean } | null>;
  resetSettings: () => void;
}

/**
 * cc-switch 的 useSettings 组合了目录设置、元数据等一大堆东西；
 * PetalDesk 只需要会话页用到的 visibleApps / 正文搜索开关 / 首选终端。
 */
export function useSettings(_options?: { loadDirectories?: boolean; loadMetadata?: boolean }): UseSettingsResult {
  const queryClient = useQueryClient();
  const { data, isLoading } = useSettingsQuery();
  const settings = useMemo(() => data ?? readSessionSettings(), [data]);

  const persist = useCallback(
    (updates: Partial<SessionSettings>) => {
      const next: SessionSettings = {
        ...settings,
        ...updates,
        visibleApps: { ...settings.visibleApps, ...(updates.visibleApps ?? {}) },
      };
      writeSessionSettings(next);
      queryClient.setQueryData(["aiSessionsSettings"], next);
      return next;
    },
    [queryClient, settings],
  );

  return {
    settings,
    isLoading,
    isSaving: false,
    updateSettings: (updates) => {
      persist(updates);
    },
    autoSaveSettings: async (updates) => {
      persist(updates);
      return { requiresRestart: false };
    },
    resetSettings: () => {
      const next: SessionSettings = {
        visibleApps: { ...DEFAULT_VISIBLE_APPS },
        sessionContentSearchEnabled: true,
        preferredTerminal: "terminal",
      };
      writeSessionSettings(next);
      queryClient.setQueryData(["aiSessionsSettings"], next);
    },
  };
}

