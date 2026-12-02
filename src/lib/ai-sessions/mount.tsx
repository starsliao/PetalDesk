import "virtual:react-preamble";
import React from "react";
import { createRoot } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { Toaster } from "sonner";
import "./index.css";
import { SessionManagerPage } from "./components/sessions/SessionManagerPage";
import { WindowControlsContext } from "./components/shell/AppPageHeader";
import { WindowControls } from "./components/shell/WindowControls";

let queryClient: QueryClient | null = null;

function getClient() {
  if (!queryClient) {
    queryClient = new QueryClient({
      defaultOptions: {
        queries: {
          retry: 1,
          refetchOnWindowFocus: false,
        },
      },
    });
  }
  return queryClient;
}

export function mountAiSessions(
  container: HTMLElement,
  appId: string = "claude",
): () => void {
  const root = createRoot(container);
  const client = getClient();
  root.render(
    <QueryClientProvider client={client}>
      <WindowControlsContext.Provider value={<WindowControls />}>
        <div className="ai-sessions-root">
          <SessionManagerPage appId={appId} />
        </div>
      </WindowControlsContext.Provider>
      <Toaster position="bottom-right" />
    </QueryClientProvider>,
  );
  return () => {
    root.unmount();
  };
}

