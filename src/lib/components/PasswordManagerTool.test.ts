import { cleanup, fireEvent, render, waitFor, within } from "@testing-library/svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { notesApi } from "../bridge";
import {
  createBrowserPasswordApi,
  type PasswordApi,
  type PasswordBrowserStatus,
  type PasswordFillTicket,
  type PasswordStatus,
  type PasswordTemplateRecordingTicket,
} from "../passwords";
import PasswordManagerTool from "./PasswordManagerTool.svelte";

const eventHarness = vi.hoisted(() => {
  const listeners = new Map<string, Set<(event: { payload: unknown }) => void>>();
  return {
    listeners,
    listen: vi.fn(async (event: string, listener: (event: { payload: unknown }) => void) => {
      const eventListeners = listeners.get(event) ?? new Set();
      eventListeners.add(listener);
      listeners.set(event, eventListeners);
      return () => eventListeners.delete(listener);
    }),
    emit(event: string, payload: unknown = null) {
      for (const listener of listeners.get(event) ?? []) listener({ payload });
    },
  };
});

const nativeWindowHarness = vi.hoisted(() => ({
  close: vi.fn<() => Promise<void>>(),
  destroy: vi.fn<() => Promise<void>>(),
}));

vi.mock("@tauri-apps/api/event", () => ({ listen: eventHarness.listen }));
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow: () => nativeWindowHarness }));

beforeEach(() => {
  nativeWindowHarness.close.mockReset().mockResolvedValue(undefined);
  nativeWindowHarness.destroy.mockReset().mockResolvedValue(undefined);
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  eventHarness.listeners.clear();
  eventHarness.listen.mockClear();
});

describe("PasswordManagerTool", () => {
  it("renders searchable multi-account entries without a capture consent switch", async () => {
    const api = createBrowserPasswordApi();
    const view = render(PasswordManagerTool, { api });

    expect(await view.findByText("personal@example.com")).toBeInTheDocument();
    expect(view.getByText("demo@example.com")).toBeInTheDocument();
    expect(view.queryByRole("region", { name: "登录信息检测授权" })).not.toBeInTheDocument();
    expect(view.queryByText("允许登录信息检测")).not.toBeInTheDocument();

    await fireEvent.input(view.getByRole("searchbox", { name: "搜索密码账户" }), { target: { value: "personal@" } });
    expect(view.getByText("personal@example.com")).toBeInTheDocument();
    expect(view.queryByText("demo@contoso.example")).not.toBeInTheDocument();
  });

  it("adds an account with generated password controls and explicit HTTP consent", async () => {
    const api = createBrowserPasswordApi();
    const create = vi.spyOn(api, "create");
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");

    await fireEvent.click(view.getByRole("button", { name: "添加账户" }));
    await fireEvent.input(view.getByLabelText("站点名称"), { target: { value: "内部系统" } });
    await fireEvent.input(view.getByLabelText("登录网址"), { target: { value: "http://intranet.example/login" } });
    await fireEvent.input(view.getByLabelText("用户名"), { target: { value: "worker" } });
    expect(view.getByText(/HTTP 连接不会加密传输/)).toBeInTheDocument();
    await fireEvent.click(view.getByLabelText("允许这个 HTTP origin（仅逐站点生效）"));
    await fireEvent.click(view.getByRole("button", { name: "密码生成器" }));
    await fireEvent.click(view.getByRole("button", { name: "生成并使用" }));
    await fireEvent.click(view.getByRole("button", { name: "保存账户" }));

    await waitFor(() => expect(create).toHaveBeenCalledWith(expect.objectContaining({
      siteName: "内部系统",
      loginUrl: "http://intranet.example/login",
      username: "worker",
      allowInsecureHttp: true,
      password: expect.any(String),
    })));
    expect(await view.findByText("内部系统")).toBeInTheDocument();
    expect(view.getByText("HTTP 不安全")).toBeInTheDocument();
  });

  it("searches public MFA metadata and associates one MFA account", async () => {
    const api = createBrowserPasswordApi();
    const update = vi.spyOn(api, "update");
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@contoso.example");

    await fireEvent.click(view.getByRole("button", { name: "编辑 Microsoft 工作账户" }));
    const dialog = view.getByRole("dialog", { name: "编辑密码账户" });
    const search = within(dialog).getByRole("searchbox", { name: "搜索 MFA 账户" });
    await fireEvent.focus(search);
    await fireEvent.input(search, { target: { value: "demo@example.com" } });
    const option = await within(dialog).findByRole("option", { name: /Google Workspace.*Google.*demo@example.com/ });
    expect(option).not.toHaveTextContent(/secret|code|验证码/i);
    await fireEvent.click(option);
    expect(within(dialog).getByTestId("selected-mfa-link")).toHaveTextContent("Google Workspace");
    expect(within(dialog).getByTestId("selected-mfa-link")).toHaveTextContent("Google · demo@example.com");

    await fireEvent.click(within(dialog).getByRole("button", { name: "保存账户" }));
    await waitFor(() => expect(update).toHaveBeenCalledWith(expect.objectContaining({
      id: "browser-demo-microsoft",
      mfaLink: { entryId: "browser-demo-mfa-work", allowedOrigins: [] },
    })));
  });

  it("preserves an untouched MFA link and sends null only after explicit unlink", async () => {
    const api = createBrowserPasswordApi();
    const update = vi.spyOn(api, "update");
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");

    await fireEvent.click(view.getAllByRole("button", { name: "编辑 Google Workspace" })[0]);
    let dialog = view.getByRole("dialog", { name: "编辑密码账户" });
    await within(dialog).findByTestId("selected-mfa-link");
    await fireEvent.click(within(dialog).getByRole("button", { name: "保存账户" }));
    await waitFor(() => expect(update).toHaveBeenCalledTimes(1));
    expect(update.mock.calls[0][0]).not.toHaveProperty("mfaLink");

    await fireEvent.click(view.getAllByRole("button", { name: "编辑 Google Workspace" })[0]);
    dialog = view.getByRole("dialog", { name: "编辑密码账户" });
    await fireEvent.click(within(dialog).getByRole("button", { name: "解除 MFA 关联" }));
    await fireEvent.click(within(dialog).getByRole("button", { name: "保存账户" }));
    await waitFor(() => expect(update).toHaveBeenCalledTimes(2));
    expect(update.mock.calls[1][0]).toMatchObject({
      id: "browser-demo-google-work",
      mfaLink: null,
    });
  });

  it("reveals a saved password only while the adjacent eye control is held", async () => {
    const api = createBrowserPasswordApi();
    const reveal = vi.spyOn(api, "reveal");
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");

    const entry = view.getByTestId("password-entry-browser-demo-google-work");
    const revealButton = within(entry).getByRole("button", { name: "按住显示 Google Workspace 密码" });
    expect(revealButton.previousElementSibling).toHaveTextContent("••••••••••••");

    await fireEvent.pointerDown(revealButton, { button: 0, pointerId: 1 });
    expect(await view.findByText("Demo-Google-2026!")).toBeInTheDocument();
    expect(reveal).toHaveBeenCalledWith("browser-demo-google-work");
    expect(revealButton).toHaveAccessibleName("松开隐藏 Google Workspace 密码");
    expect(revealButton.querySelector(".lucide-eye-off")).toBeInTheDocument();

    await fireEvent.pointerUp(revealButton, { button: 0, pointerId: 1 });
    expect(view.queryByText("Demo-Google-2026!")).not.toBeInTheDocument();
    expect(revealButton).toHaveAccessibleName("按住显示 Google Workspace 密码");
  });

  it("never reveals after release when the reveal response arrives late", async () => {
    const base = createBrowserPasswordApi();
    let resolveReveal: ((value: { id: string; password: string; expiresAt: number }) => void) | undefined;
    const reveal = vi.fn(() => new Promise<{ id: string; password: string; expiresAt: number }>((resolve) => {
      resolveReveal = resolve;
    }));
    const api: PasswordApi = { ...base, reveal };
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");

    const revealButton = within(view.getByTestId("password-entry-browser-demo-google-work"))
      .getByRole("button", { name: "按住显示 Google Workspace 密码" });
    await fireEvent.pointerDown(revealButton, { button: 0, pointerId: 2 });
    await waitFor(() => expect(reveal).toHaveBeenCalledWith("browser-demo-google-work"));
    await fireEvent.pointerUp(revealButton, { button: 0, pointerId: 2 });
    resolveReveal?.({
      id: "browser-demo-google-work",
      password: "late-secret-must-stay-hidden",
      expiresAt: Date.now() + 15_000,
    });

    await waitFor(() => expect(revealButton).not.toBeDisabled());
    expect(view.queryByText("late-secret-must-stay-hidden")).not.toBeInTheDocument();
  });

  it("uses the shared copy icons, disables unlinked MFA, and exposes only the linked MFA name", async () => {
    const base = createBrowserPasswordApi();
    const copyMfa = vi.fn().mockResolvedValue(undefined);
    const api: PasswordApi = { ...base, copyMfa };
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");

    const linkedEntry = view.getByTestId("password-entry-browser-demo-google-work");
    const usernameButton = within(linkedEntry).getByRole("button", { name: "复制 Google Workspace 用户名" });
    const passwordButton = within(linkedEntry).getByRole("button", { name: "复制 Google Workspace 密码" });
    const mfaButton = within(linkedEntry).getByRole("button", { name: "复制 Google Workspace MFA 验证码" });
    expect(usernameButton.querySelector(".lucide-user-round")).toBeInTheDocument();
    expect(passwordButton.querySelector(".lucide-key-round")).toBeInTheDocument();
    expect(mfaButton.querySelector(".lucide-shield-check")).toBeInTheDocument();
    expect(within(linkedEntry).getByRole("button", { name: "编辑 Google Workspace" }).querySelector(".lucide-pencil")).toBeInTheDocument();

    const unlinkedEntry = view.getByTestId("password-entry-browser-demo-google-personal");
    expect(within(unlinkedEntry).getByRole("button", { name: "复制 Google Workspace MFA 验证码" })).toBeDisabled();

    const mfaBadge = view.getByRole("button", { name: "绑定的 MFA：Google Workspace" });
    await fireEvent.focusIn(mfaBadge);
    expect(await view.findByRole("tooltip")).toHaveTextContent("绑定的 MFA：Google Workspace");
    expect(view.queryByText(/secret|验证码/)).not.toBeInTheDocument();

    await fireEvent.click(mfaButton);
    await waitFor(() => expect(copyMfa).toHaveBeenCalledWith("browser-demo-google-work"));
    expect(await view.findByText("MFA 验证码已复制，过期后自动清除")).toBeInTheDocument();
  });

  it("opens the site directly without requesting fill when Firefox is disconnected", async () => {
    const api = createBrowserPasswordApi();
    const startFill = vi.spyOn(api, "startFill");
    const openExternalLink = vi.spyOn(notesApi, "openExternalLink").mockResolvedValue(undefined);
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");

    await fireEvent.click(view.getAllByRole("button", { name: "打开站点 Google Workspace" })[0]);

    await waitFor(() => expect(openExternalLink).toHaveBeenCalledWith("https://accounts.google.com/"));
    expect(startFill).not.toHaveBeenCalled();
    expect(await view.findByText(/可从飞花复制账号和密码/)).toBeInTheDocument();
  });

  it("fills directly without any Firefox authorization step when connected", async () => {
    const base = createBrowserPasswordApi();
    const browser = {
      browser: "firefox" as const,
      connection: "connected" as const,
      extensionInstalled: true,
      nativeHostInstalled: true,
      capturePermission: "granted" as const,
      stdioConnected: true,
      pipeConnected: true,
    };
    const startFill = vi.fn().mockResolvedValue({
      sessionId: "fill-1",
      entryId: "browser-demo-google-work",
      browser: "firefox",
      origin: "https://accounts.google.com",
      expiresAt: Date.now() + 60_000,
    });
    const api: PasswordApi = {
      ...base,
      getBrowserStatus: vi.fn().mockResolvedValue(browser),
      startFill,
    };
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");

    await fireEvent.click(view.getAllByRole("button", { name: "打开并填充 Google Workspace" })[0]);

    await waitFor(() => expect(startFill).toHaveBeenCalledWith("browser-demo-google-work", "firefox"));
    expect(startFill).toHaveBeenCalledTimes(1);
    expect(await view.findByText(/已在 Firefox 中打开/)).toBeInTheDocument();
    expect(view.queryByText(/等待授权|授权后填充/)).not.toBeInTheDocument();
  });

  function captureEnabledHarness(browser: PasswordBrowserStatus): PasswordApi {
    const base = createBrowserPasswordApi();
    const status: PasswordStatus = {
      available: true,
      locked: false,
      entryCount: 3,
      protection: "windows-dpapi-recovery-password",
      recoveryState: "ready",
      sharedRecoveryConfigured: true,
      captureEnabled: true,
      captureConfigured: true,
      browser,
    };
    return {
      ...base,
      getStatus: vi.fn().mockResolvedValue(status),
      getBrowserStatus: vi.fn().mockResolvedValue(browser),
    };
  }

  it("reports an unknown connected permission as a communication error", async () => {
    const api = captureEnabledHarness({
      browser: "firefox",
      connection: "connected",
      extensionInstalled: true,
      nativeHostInstalled: true,
      capturePermission: "unknown",
      stdioConnected: true,
      pipeConnected: true,
    });
    const view = render(PasswordManagerTool, { api });

    expect(await view.findByText("Firefox 扩展通信异常")).toBeInTheDocument();
    expect(view.getByRole("alert")).toHaveTextContent("自动重试");
    expect(view.getByRole("alert")).toHaveTextContent("暂时无法读取密码权限状态");
    expect(view.queryByText(/请更新 Firefox 扩展/)).not.toBeInTheDocument();
  });

  it("updates the persisted capture preference when the browser popup changes it", async () => {
    const api: PasswordApi = {
      ...captureEnabledHarness({
        browser: "firefox",
        connection: "connected",
        extensionInstalled: true,
        nativeHostInstalled: true,
        capturePermission: "unknown",
        stdioConnected: true,
        pipeConnected: true,
      }),
      isDesktop: () => true,
    };
    const view = render(PasswordManagerTool, { api });

    expect(await view.findByText("Firefox 扩展通信异常")).toBeInTheDocument();
    await waitFor(() => expect(eventHarness.listeners.get("password-capture-preference-changed")?.size).toBe(1));
    eventHarness.emit("password-capture-preference-changed", { enabled: false });
    await waitFor(() => expect(view.queryByText("Firefox 扩展通信异常")).not.toBeInTheDocument());

    eventHarness.emit("password-capture-preference-changed", { enabled: true });
    expect(await view.findByText("Firefox 扩展通信异常")).toBeInTheDocument();
  });

  it("points at the extension install when the stdio layer is down", async () => {
    const api = captureEnabledHarness({
      browser: "firefox",
      connection: "connected",
      extensionInstalled: true,
      nativeHostInstalled: true,
      capturePermission: "unknown",
      stdioConnected: false,
      pipeConnected: false,
    });
    const view = render(PasswordManagerTool, { api });

    expect(await view.findByText("Firefox 扩展通信异常")).toBeInTheDocument();
    expect(view.getByRole("alert")).toHaveTextContent("未检测到 Firefox 扩展连接，请确认扩展已安装并启用");
  });

  it("reports a missing secret pipe while the extension is connected", async () => {
    const api = captureEnabledHarness({
      browser: "firefox",
      connection: "connected",
      extensionInstalled: true,
      nativeHostInstalled: true,
      capturePermission: "unknown",
      stdioConnected: true,
      pipeConnected: false,
    });
    const view = render(PasswordManagerTool, { api });

    expect(await view.findByText("Firefox 扩展通信异常")).toBeInTheDocument();
    expect(view.getByRole("alert")).toHaveTextContent("Firefox 扩展已连接，桌面密码通道未建立，正在自动重试");
  });

  it("renders layered connection diagnostics and copies them as plain text", async () => {
    const clipboardWrite = vi.fn().mockResolvedValue(undefined);
    const previousClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText: clipboardWrite } });
    try {
      const api = captureEnabledHarness({
        browser: "firefox",
        connection: "connected",
        extensionInstalled: true,
        nativeHostInstalled: true,
        extensionVersion: "1.2.0",
        capturePermission: "granted",
        stdioConnected: true,
        pipeConnected: true,
        connectionId: "connection-abcdef",
        lastRequestOutcome: {
          atUnixMs: 1_800_000_001_000,
          layer: "request",
          event: "failed",
          detail: "command=password.getStatus requestId=abc12345 outcome=timeout",
        },
        diagnostics: [
          { atUnixMs: 1_800_000_000_000, layer: "stdio", event: "connected", detail: "connection-abcdef" },
          { atUnixMs: 1_800_000_001_000, layer: "request", event: "failed", detail: "command=password.getStatus requestId=abc12345 outcome=timeout" },
        ],
      });
      const view = render(PasswordManagerTool, { api });
      const panel = (await view.findByTestId("connection-diagnostics")) as HTMLDetailsElement;
      expect(panel.open).toBe(false);
      expect(panel).toHaveTextContent("已随安装授予");
      expect(panel).toHaveTextContent("已连接");
      expect(panel).toHaveTextContent("已建立");
      expect(panel).toHaveTextContent("1.2.0");
      expect(panel).toHaveTextContent("connecti…");
      expect(panel).toHaveTextContent(/failed · 失败/);

      await fireEvent.click(view.getByRole("button", { name: "复制诊断信息" }));

      await waitFor(() => expect(clipboardWrite).toHaveBeenCalledOnce());
      const text = clipboardWrite.mock.calls[0][0] as string;
      const lines = text.split("\n");
      expect(lines).toHaveLength(2);
      expect(lines[0]).toContain("stdio connected connection-abcdef");
      expect(lines[1]).toContain("request failed command=password.getStatus requestId=abc12345 outcome=timeout");
      expect(await view.findByText("诊断信息已复制")).toBeInTheDocument();
    } finally {
      if (previousClipboard) Object.defineProperty(navigator, "clipboard", previousClipboard);
      else Reflect.deleteProperty(navigator, "clipboard");
    }
  });

  it("polls browser status ten seconds after completion without overlapping requests", async () => {
    vi.useFakeTimers();
    const base = createBrowserPasswordApi();
    const connected: PasswordBrowserStatus = {
      browser: "firefox" as const,
      connection: "connected" as const,
      extensionInstalled: true,
      nativeHostInstalled: true,
      capturePermission: "granted" as const,
    };
    let resolvePending: ((value: PasswordBrowserStatus) => void) | undefined;
    const getBrowserStatus = vi.fn((browser: "chrome" | "firefox" | "edge") => {
      if (getBrowserStatus.mock.calls.length === 4) {
        return new Promise<PasswordBrowserStatus>((resolve) => {
          resolvePending = resolve;
        });
      }
      return Promise.resolve({ ...connected, browser });
    });
    const api: PasswordApi = {
      ...base,
      isDesktop: () => true,
      getBrowserStatus,
    };
    render(PasswordManagerTool, { api });
    await vi.advanceTimersByTimeAsync(0);
    expect(getBrowserStatus).toHaveBeenCalledTimes(3);

    await vi.advanceTimersByTimeAsync(10_000);
    expect(getBrowserStatus).toHaveBeenCalledTimes(4);
    await vi.advanceTimersByTimeAsync(30_000);
    expect(getBrowserStatus).toHaveBeenCalledTimes(4);

    resolvePending?.({ ...connected, browser: "chrome" });
    await vi.advanceTimersByTimeAsync(0);
    await vi.advanceTimersByTimeAsync(9_999);
    expect(getBrowserStatus).toHaveBeenCalledTimes(4);
    await vi.advanceTimersByTimeAsync(1);
    expect(getBrowserStatus).toHaveBeenCalledTimes(5);
  });

  it("queries all browsers, prefers connected Chrome, and routes selected Edge status and fill", async () => {
    const base = createBrowserPasswordApi();
    const statuses: Record<"chrome" | "firefox" | "edge", PasswordBrowserStatus> = {
      chrome: { browser: "chrome", connection: "connected", extensionInstalled: true, nativeHostInstalled: true, capturePermission: "granted" },
      firefox: { browser: "firefox", connection: "connected", extensionInstalled: true, nativeHostInstalled: true, capturePermission: "granted" },
      edge: { browser: "edge", connection: "connected", extensionInstalled: true, nativeHostInstalled: true, capturePermission: "granted" },
    };
    const getBrowserStatus = vi.fn((target: "chrome" | "firefox" | "edge" = "chrome") => Promise.resolve(statuses[target]));
    const startFill = vi.fn().mockResolvedValue({
      sessionId: "fill-edge",
      entryId: "browser-demo-google-work",
      browser: "edge",
      origin: "https://accounts.google.com",
      expiresAt: Date.now() + 60_000,
    });
    const startTemplateRecording = vi.fn().mockResolvedValue({
      sessionId: "recording-edge",
      entryId: "browser-demo-google-work",
      origin: "https://accounts.google.com",
      state: "recording",
      expiresAt: Date.now() + 60_000,
    });
    const api: PasswordApi = { ...base, getBrowserStatus, startFill, startTemplateRecording };
    const view = render(PasswordManagerTool, { api });

    await view.findAllByRole("button", { name: "打开并填充 Google Workspace" });
    expect(await view.findByText("Chrome 已连接")).toBeInTheDocument();
    expect(getBrowserStatus.mock.calls.slice(0, 3)).toEqual([["chrome"], ["firefox"], ["edge"]]);
    const selector = view.getByRole("combobox", { name: "选择浏览器" }) as HTMLSelectElement;
    expect(selector.value).toBe("chrome");

    await fireEvent.change(selector, { target: { value: "edge" } });
    expect(await view.findByText("Edge 已连接")).toBeInTheDocument();
    await waitFor(() => expect(getBrowserStatus).toHaveBeenLastCalledWith("edge"));
    await fireEvent.click(view.getAllByRole("button", { name: "打开并填充 Google Workspace" })[0]);
    await waitFor(() => expect(startFill).toHaveBeenCalledWith("browser-demo-google-work", "edge"));
    await fireEvent.click(view.getAllByRole("button", { name: "录制 Google Workspace 模板" })[0]);
    await waitFor(() => expect(startTemplateRecording).toHaveBeenCalledWith("browser-demo-google-work", "edge"));
  });

  it("keeps fill and template feedback bound to the browser that started each request", async () => {
    const base = createBrowserPasswordApi();
    const connected = (browser: "chrome" | "firefox" | "edge"): PasswordBrowserStatus => ({
      browser,
      connection: "connected",
      extensionInstalled: true,
      nativeHostInstalled: true,
      capturePermission: "granted",
    });
    let resolveFill: ((ticket: PasswordFillTicket) => void) | undefined;
    let resolveRecording: ((ticket: PasswordTemplateRecordingTicket) => void) | undefined;
    const startFill = vi.fn(() => new Promise<PasswordFillTicket>((resolve) => {
      resolveFill = resolve;
    }));
    const startTemplateRecording = vi.fn(() => new Promise<PasswordTemplateRecordingTicket>((resolve) => {
      resolveRecording = resolve;
    }));
    const api: PasswordApi = {
      ...base,
      getBrowserStatus: vi.fn((browser = "chrome") => Promise.resolve(connected(browser))),
      startFill,
      startTemplateRecording,
    };
    const view = render(PasswordManagerTool, { api });
    await view.findByText("Chrome 已连接");
    await view.findByText("demo@example.com");
    const selector = view.getByRole("combobox", { name: "选择浏览器" });

    await fireEvent.change(selector, { target: { value: "edge" } });
    await view.findByText("Edge 已连接");
    await fireEvent.click(view.getAllByRole("button", { name: "打开并填充 Google Workspace" })[0]);
    await waitFor(() => expect(startFill).toHaveBeenCalledWith("browser-demo-google-work", "edge"));
    await fireEvent.change(selector, { target: { value: "chrome" } });
    resolveFill?.({
      sessionId: "fill-edge",
      entryId: "browser-demo-google-work",
      browser: "edge",
      origin: "https://accounts.google.com",
      expiresAt: Date.now() + 60_000,
    });
    expect(await view.findByText("已在 Edge 中打开“Google Workspace”，请在页面确认填充")).toBeInTheDocument();

    await fireEvent.change(selector, { target: { value: "edge" } });
    await view.findByText("Edge 已连接");
    await fireEvent.click(view.getAllByRole("button", { name: "录制 Google Workspace 模板" })[0]);
    await waitFor(() => expect(startTemplateRecording).toHaveBeenCalledWith("browser-demo-google-work", "edge"));
    await fireEvent.change(selector, { target: { value: "chrome" } });
    resolveRecording?.({
      sessionId: "recording-edge",
      entryId: "browser-demo-google-work",
      origin: "https://accounts.google.com",
      state: "recording",
      expiresAt: Date.now() + 60_000,
    });
    expect(await view.findByText("已在 Edge 中打开“Google Workspace”的模板录制")).toBeInTheDocument();
  });

  it("starts and cancels template recording when Firefox is connected", async () => {
    const base = createBrowserPasswordApi();
    const connected = {
      browser: "firefox" as const,
      connection: "connected" as const,
      extensionInstalled: true,
      nativeHostInstalled: true,
      extensionVersion: "0.6.0",
      installUrl: null,
      capturePermission: "granted" as const,
    };
    const startTemplateRecording = vi.fn().mockResolvedValue({
      sessionId: "recording-1",
      entryId: "browser-demo-google-work",
      origin: "https://accounts.google.com",
      state: "recording",
      expiresAt: Date.now() + 60_000,
    });
    const cancelTemplateRecording = vi.fn().mockResolvedValue(undefined);
    const api: PasswordApi = {
      ...base,
      getBrowserStatus: vi.fn().mockResolvedValue(connected),
      startTemplateRecording,
      cancelTemplateRecording,
    };
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");

    await fireEvent.click(view.getAllByRole("button", { name: "录制 Google Workspace 模板" })[0]);
    await waitFor(() => expect(startTemplateRecording).toHaveBeenCalledWith("browser-demo-google-work", "firefox"));
    expect(await view.findByText("正在录制站点模板")).toBeInTheDocument();

    await fireEvent.click(view.getByRole("button", { name: "取消录制" }));
    await waitFor(() => expect(cancelTemplateRecording).toHaveBeenCalledWith("recording-1"));
    expect(view.queryByText("正在录制站点模板")).not.toBeInTheDocument();
  });

  it("requires global recovery setup only when no shared recovery password exists", async () => {
    const base = createBrowserPasswordApi();
    const status: PasswordStatus = {
      available: true,
      locked: false,
      entryCount: 0,
      protection: "windows-dpapi",
      recoveryState: "setup-required",
      sharedRecoveryConfigured: false,
      captureEnabled: false,
      captureConfigured: false,
      browser: await base.getBrowserStatus(),
    };
    const readyStatus: PasswordStatus = {
      ...status,
      entryCount: 3,
      protection: "windows-dpapi-recovery-password",
      recoveryState: "ready",
      sharedRecoveryConfigured: true,
    };
    const configureRecoveryPassword = vi.fn().mockResolvedValue(undefined);
    const api: PasswordApi = {
      ...base,
      getStatus: vi.fn().mockResolvedValueOnce(status).mockResolvedValue(readyStatus),
      configureRecoveryPassword,
    };
    const view = render(PasswordManagerTool, { api });

    const dialog = await view.findByRole("dialog", { name: "设置全局恢复密码" });
    expect(within(dialog).getByText(/设置后，密码管理器和 MFA 验证器将共同使用/)).toBeInTheDocument();
    const guidance = within(dialog).getByRole("note");
    expect(guidance).toHaveTextContent("更换电脑、重装系统、切换系统用户");
    expect(guidance).toHaveTextContent("请务必牢记并妥善保管");
    expect(guidance).toHaveTextContent("恢复密码本身无法找回");
    const inputs = [within(dialog).getByLabelText("恢复密码"), within(dialog).getByLabelText("确认恢复密码")];
    await fireEvent.input(inputs[0], { target: { value: "correct horse battery" } });
    await fireEvent.input(inputs[1], { target: { value: "correct horse battery" } });
    await fireEvent.click(within(dialog).getByRole("button", { name: "设置恢复密码" }));
    await waitFor(() => expect(configureRecoveryPassword).toHaveBeenCalledWith("correct horse battery"));
    await waitFor(() => expect(view.queryByRole("dialog", { name: "设置全局恢复密码" })).not.toBeInTheDocument());
    expect(await view.findByText("全局恢复密码已设置")).toBeInTheDocument();
  });

  it("reuses the existing MFA recovery password without asking for confirmation", async () => {
    const base = createBrowserPasswordApi();
    const setupStatus: PasswordStatus = {
      available: true,
      locked: false,
      entryCount: 0,
      protection: "windows-dpapi",
      recoveryState: "setup-required",
      sharedRecoveryConfigured: true,
      captureEnabled: false,
      captureConfigured: false,
      browser: await base.getBrowserStatus(),
    };
    const readyStatus: PasswordStatus = {
      ...setupStatus,
      entryCount: 3,
      protection: "windows-dpapi-recovery-password",
      recoveryState: "ready",
      captureConfigured: true,
    };
    const configureRecoveryPassword = vi.fn().mockResolvedValue(undefined);
    const unlockWithRecoveryPassword = vi.fn();
    const getStatus = vi.fn()
      .mockResolvedValueOnce(setupStatus)
      .mockResolvedValue(readyStatus);
    const api: PasswordApi = {
      ...base,
      getStatus,
      configureRecoveryPassword,
      unlockWithRecoveryPassword,
    };
    const view = render(PasswordManagerTool, { api });

    const dialog = await view.findByRole("dialog", { name: "启用密码管理器" });
    expect(within(dialog).getByText(/不会创建第二套密码，也不会修改现有密码/)).toBeInTheDocument();
    expect(within(dialog).getByRole("note")).toHaveTextContent("日常使用通常无需输入");
    expect(within(dialog).getByRole("note")).toHaveTextContent("恢复密码本身无法找回");
    expect(within(dialog).getByLabelText("全局恢复密码")).toBeInTheDocument();
    expect(within(dialog).queryByLabelText("确认恢复密码")).not.toBeInTheDocument();
    await fireEvent.input(within(dialog).getByLabelText("全局恢复密码"), { target: { value: "existing recovery password" } });
    await fireEvent.click(within(dialog).getByRole("button", { name: "启用密码管理器" }));

    await waitFor(() => expect(configureRecoveryPassword).toHaveBeenCalledWith("existing recovery password"));
    expect(unlockWithRecoveryPassword).not.toHaveBeenCalled();
    await waitFor(() => expect(view.queryByRole("dialog", { name: "启用密码管理器" })).not.toBeInTheDocument());
    expect(await view.findByText("密码管理器已启用")).toBeInTheDocument();
  });

  it("changes the existing global recovery password from the titlebar key action", async () => {
    const base = createBrowserPasswordApi();
    const status: PasswordStatus = {
      available: true,
      locked: false,
      entryCount: 3,
      protection: "windows-dpapi-recovery-password",
      recoveryState: "ready",
      sharedRecoveryConfigured: true,
      captureEnabled: false,
      captureConfigured: true,
      browser: await base.getBrowserStatus(),
    };
    const configureRecoveryPassword = vi.fn().mockResolvedValue(undefined);
    const api: PasswordApi = {
      ...base,
      getStatus: vi.fn().mockResolvedValue(status),
      configureRecoveryPassword,
    };
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");

    expect(view.queryByRole("dialog", { name: "设置全局恢复密码" })).not.toBeInTheDocument();
    await fireEvent.click(view.getByRole("button", { name: "修改全局恢复密码" }));
    const dialog = view.getByRole("dialog", { name: "修改全局恢复密码" });
    expect(within(dialog).getByText(/同时改用新密码，旧密码失效/)).toBeInTheDocument();
    expect(within(dialog).getByRole("note")).toHaveTextContent("本机安全保护不可用");
    expect(within(dialog).getByRole("note")).toHaveTextContent("无法帮你找回");
    expect(within(dialog).getByLabelText("原恢复密码")).toHaveFocus();

    await fireEvent.input(within(dialog).getByLabelText("原恢复密码"), { target: { value: "current recovery password" } });
    await fireEvent.input(within(dialog).getByLabelText("新恢复密码"), { target: { value: "new recovery password" } });
    await fireEvent.input(within(dialog).getByLabelText("确认新恢复密码"), { target: { value: "new recovery password" } });
    await fireEvent.click(within(dialog).getByRole("button", { name: "保存新密码" }));

    await waitFor(() => expect(configureRecoveryPassword).toHaveBeenCalledWith(
      "new recovery password",
      "current recovery password",
    ));
  });

  it("keeps one titlebar lock action and places all titlebar tooltips below the buttons", async () => {
    const base = createBrowserPasswordApi();
    const status: PasswordStatus = {
      available: true,
      locked: false,
      entryCount: 3,
      protection: "windows-dpapi-recovery-password",
      recoveryState: "ready",
      sharedRecoveryConfigured: true,
      captureEnabled: false,
      captureConfigured: true,
      browser: await base.getBrowserStatus(),
    };
    const api: PasswordApi = {
      ...base,
      getStatus: vi.fn().mockResolvedValue(status),
    };
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");

    const recoveryButton = view.getByRole("button", { name: "修改全局恢复密码" });
    const lockButtons = view.getAllByRole("button", { name: "锁定保险库" });
    const closeButton = view.getByRole("button", { name: "关闭密码管理器" });
    expect(lockButtons).toHaveLength(1);
    expect(recoveryButton).toHaveAttribute("data-tooltip-placement", "bottom");
    expect(lockButtons[0]).toHaveAttribute("data-tooltip-placement", "bottom");
    expect(closeButton).toHaveAttribute("data-tooltip-placement", "bottom");
    expect(view.queryByText(/闲置.*分钟后锁定/)).not.toBeInTheDocument();
  });

  it("renders account action tooltips in a fixed layer outside the scrolling list", async () => {
    const api = createBrowserPasswordApi();
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");

    const button = view.getAllByRole("button", { name: "复制 Google Workspace 用户名" })[0];
    vi.spyOn(button, "getBoundingClientRect").mockReturnValue({
      x: 700,
      y: 700,
      top: 700,
      right: 730,
      bottom: 730,
      left: 700,
      width: 30,
      height: 30,
      toJSON: () => ({}),
    });
    await fireEvent.mouseOver(button);

    const tooltip = await view.findByRole("tooltip");
    await waitFor(() => expect(tooltip).toHaveAttribute("data-placement", "top"));
    expect(tooltip).toHaveTextContent("复制用户名");
    expect(tooltip.closest(".entry-list")).toBeNull();
    expect(button).toHaveAttribute("aria-describedby", "password-manager-tooltip");
    expect(Number.parseInt(tooltip.style.top, 10)).toBeLessThan(700);

    await fireEvent.mouseOut(button);
    await waitFor(() => expect(view.queryByRole("tooltip")).not.toBeInTheDocument());
  });

  it("shows the unsupported platform state without opening recovery setup", async () => {
    const base = createBrowserPasswordApi();
    const status: PasswordStatus = {
      available: false,
      locked: true,
      entryCount: 0,
      protection: "unavailable",
      recoveryState: "setup-required",
      sharedRecoveryConfigured: false,
      captureEnabled: false,
      captureConfigured: false,
      browser: {
        browser: "firefox",
        connection: "unsupported",
        extensionInstalled: false,
        nativeHostInstalled: false,
      },
    };
    const api: PasswordApi = {
      ...base,
      getStatus: vi.fn().mockResolvedValue(status),
      getBrowserStatus: vi.fn().mockResolvedValue(status.browser),
    };
    const view = render(PasswordManagerTool, { api });

    expect(await view.findByText("密码保险库不可用")).toBeInTheDocument();
    expect(view.getByText(/首版仅支持 Windows/)).toBeInTheDocument();
    expect(view.queryByRole("dialog", { name: "设置全局恢复密码" })).not.toBeInTheDocument();
  });

  it("shows a locked state after explicit lock and unlocks in the same window", async () => {
    const base = createBrowserPasswordApi();
    let status: PasswordStatus = {
      available: true,
      locked: false,
      entryCount: 3,
      protection: "windows-dpapi-recovery-password",
      recoveryState: "ready",
      sharedRecoveryConfigured: true,
      captureEnabled: false,
      captureConfigured: true,
      browser: await base.getBrowserStatus(),
    };
    const lock = vi.fn().mockImplementation(async () => {
      status = { ...status, locked: true, recoveryState: "password-required" };
    });
    const unlockWithRecoveryPassword = vi.fn().mockImplementation(async () => {
      status = { ...status, locked: false, recoveryState: "ready" };
    });
    const api: PasswordApi = {
      ...base,
      getStatus: vi.fn().mockImplementation(async () => structuredClone(status)),
      lock,
      unlockWithRecoveryPassword,
    };
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");

    await fireEvent.click(view.getByRole("button", { name: "锁定保险库" }));
    expect(await view.findByTestId("password-locked-state")).toBeInTheDocument();
    expect(lock).toHaveBeenCalledOnce();

    await fireEvent.click(view.getByRole("button", { name: "输入恢复密码" }));
    const dialog = view.getByRole("dialog", { name: "解锁密码保险库" });
    await fireEvent.input(within(dialog).getByLabelText(/恢复密码/), { target: { value: "correct horse battery" } });
    await fireEvent.click(within(dialog).getByRole("button", { name: "解锁" }));
    await waitFor(() => expect(unlockWithRecoveryPassword).toHaveBeenCalledWith("correct horse battery"));
    expect(await view.findByText("demo@example.com")).toBeInTheDocument();
  });

  it("reports a manual lock failure without discarding the current window", async () => {
    const base = createBrowserPasswordApi();
    const status: PasswordStatus = {
      available: true,
      locked: false,
      entryCount: 3,
      protection: "windows-dpapi-recovery-password",
      recoveryState: "ready",
      sharedRecoveryConfigured: true,
      captureEnabled: false,
      captureConfigured: true,
      browser: await base.getBrowserStatus(),
    };
    const lock = vi.fn().mockRejectedValue(new Error("保险库锁定失败"));
    const api: PasswordApi = {
      ...base,
      getStatus: vi.fn().mockResolvedValue(status),
      lock,
    };
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");

    await fireEvent.click(view.getByRole("button", { name: "锁定保险库" }));

    expect(await view.findByRole("alert")).toHaveTextContent("保险库锁定失败");
    expect(lock).toHaveBeenCalledOnce();
  });

  it("closes the native password window without waiting for a vault lock command", async () => {
    const base = createBrowserPasswordApi();
    const lock = vi.fn().mockResolvedValue(undefined);
    const api: PasswordApi = {
      ...base,
      isDesktop: () => true,
      lock,
    };
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");

    await fireEvent.click(view.getByRole("button", { name: "关闭密码管理器" }));

    await waitFor(() => expect(nativeWindowHarness.close).toHaveBeenCalledOnce());
    expect(lock).not.toHaveBeenCalled();
    expect(nativeWindowHarness.destroy).not.toHaveBeenCalled();
  });

  it("closes immediately during template recording without waiting for Firefox", async () => {
    const base = createBrowserPasswordApi();
    const connected = {
      browser: "firefox" as const,
      connection: "connected" as const,
      extensionInstalled: true,
      nativeHostInstalled: true,
      extensionVersion: "0.6.3",
      installUrl: null,
      capturePermission: "granted" as const,
    };
    const cancelTemplateRecording = vi.fn(() => new Promise<void>(() => {}));
    const api: PasswordApi = {
      ...base,
      isDesktop: () => true,
      getBrowserStatus: vi.fn().mockResolvedValue(connected),
      startTemplateRecording: vi.fn().mockResolvedValue({
        sessionId: "recording-close",
        entryId: "browser-demo-google-work",
        origin: "https://accounts.google.com",
        state: "recording",
        expiresAt: Date.now() + 60_000,
      }),
      cancelTemplateRecording,
    };
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");
    await fireEvent.click(view.getAllByRole("button", { name: "录制 Google Workspace 模板" })[0]);
    expect(await view.findByText("正在录制站点模板")).toBeInTheDocument();

    await fireEvent.click(view.getByRole("button", { name: "关闭密码管理器" }));

    await waitFor(() => expect(nativeWindowHarness.close).toHaveBeenCalledOnce());
    expect(cancelTemplateRecording).not.toHaveBeenCalled();
  });

  it("destroys the native password window when graceful close fails", async () => {
    nativeWindowHarness.close.mockRejectedValueOnce(new Error("close denied"));
    const base = createBrowserPasswordApi();
    const api: PasswordApi = {
      ...base,
      isDesktop: () => true,
      lock: vi.fn().mockResolvedValue(undefined),
    };
    const view = render(PasswordManagerTool, { api });
    await view.findByText("demo@example.com");

    await fireEvent.click(view.getByRole("button", { name: "关闭密码管理器" }));

    await waitFor(() => expect(nativeWindowHarness.destroy).toHaveBeenCalledOnce());
    expect(nativeWindowHarness.close).toHaveBeenCalledOnce();
  });
});
