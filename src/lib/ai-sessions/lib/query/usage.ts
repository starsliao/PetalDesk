import { useQuery } from "@tanstack/react-query";
import { invoke } from "@tauri-apps/api/core";
import type { SessionUsageSummaryData } from "@/types";

/** 会话页头部的用量汇总：后端按会话源文件汇总 messages.meta。 */
export function useSessionUsageSummary(providerId: string, sourcePath: string | undefined, sessionId: string) {
  return useQuery<SessionUsageSummaryData>({
    queryKey: ["sessionUsageSummary", providerId, sourcePath, sessionId],
    queryFn: () => invoke("get_session_usage", { providerId, sourcePath, sessionId }),
    staleTime: 60 * 1000,
  });
}

