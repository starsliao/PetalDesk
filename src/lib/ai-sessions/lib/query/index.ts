import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { sessionsApi } from "@/lib/api/sessions";
import { DEFAULT_VISIBLE_APPS } from "@/config/appConfig";
import {
  readSessionSettings,
  writeSessionSettings,
  type SessionSettings,
} from "@/lib/settingsStore";
import type { SessionMeta } from "@/types";

export const sessionKeys = {
  all: ["sessions"] as const,
};

export const piKeys = {
  sessionDiscovery: ["piSessionDiscovery"] as const,
};

export function useSessionsQuery() {
  return useQuery<SessionMeta[]>({
    queryKey: sessionKeys.all,
    queryFn: () => sessionsApi.list(),
    staleTime: 30 * 1000,
  });
}

export function useSettingsQuery() {
  return useQuery<SessionSettings>({
    queryKey: ["aiSessionsSettings"],
    queryFn: async () => readSessionSettings(),
    staleTime: Infinity,
  });
}

export function useDeleteSessionMutation() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (options: {
      providerId: string;
      sessionId: string;
      sourcePath: string;
    }) => sessionsApi.delete(options),
    onSuccess: () =>
      queryClient.invalidateQueries({ queryKey: sessionKeys.all }),
  });
}

export function useSaveSettingsMutation() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: async (settings: SessionSettings) => {
      writeSessionSettings(settings);
      return settings;
    },
    onSuccess: (settings) => {
      queryClient.setQueryData(["aiSessionsSettings"], settings);
    },
  });
}

export { DEFAULT_VISIBLE_APPS };
