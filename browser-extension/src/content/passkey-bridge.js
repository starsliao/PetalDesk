(function startPasskeyBridge(root) {
  "use strict";

  // Passkeys are only offered in the top-level page. A subframe request falls
  // back to the browser's native WebAuthn implementation.
  if (root.top !== root) return;

  const api = typeof browser !== "undefined" && browser.runtime && browser.runtime.sendMessage
    ? browser
    : root.chrome;
  if (!api || !api.runtime || typeof api.runtime.sendMessage !== "function") return;

  let promptChain = Promise.resolve();

  function sendBackground(message) {
    try {
      if (typeof browser !== "undefined" && browser.runtime && browser.runtime.sendMessage) {
        return Promise.resolve(browser.runtime.sendMessage(message));
      }
      return new Promise((resolve, reject) => {
        chrome.runtime.sendMessage(message, (response) => {
          const lastError = chrome.runtime.lastError;
          if (lastError) {
            reject(new Error(lastError.message || "Extension messaging failed"));
            return;
          }
          resolve(response);
        });
      });
    } catch (error) {
      return Promise.reject(error);
    }
  }

  function respond(requestId, payload) {
    root.postMessage({ type: "petaldesk.passkey.response", requestId, ...payload }, "*");
  }

  async function requestPasskeySafe(message, passkeyId, probe) {
    try {
      return await requestPasskey(message, passkeyId, probe);
    } catch (error) {
      return {
        ok: false,
        error: {
          code: "native-disconnected",
          message: error && error.message ? error.message : "PetalDesk native host is disconnected",
        },
      };
    }
  }

  function requestPasskey(message, passkeyId, probe) {
    const payload = {
      type: message.kind === "get" ? "petaldesk.passkey.get" : "petaldesk.passkey.create",
      requestId: message.requestId,
      kind: message.kind,
      options: message.options,
    };
    if (passkeyId) payload.passkeyId = passkeyId;
    if (probe) payload.probe = true;
    return sendBackground(payload);
  }

  function showPrompt(config) {
    const result = promptChain.then(() => renderPrompt(config));
    promptChain = result.then(() => undefined, () => undefined);
    return result;
  }

  function renderPrompt(config) {
    return new Promise((resolve) => {
      const host = document.createElement("div");
      host.style.cssText = "all:initial!important;display:block!important;position:fixed!important;inset:0!important;z-index:2147483647!important;";
      const shadow = host.attachShadow({ mode: "closed" });

      const backdrop = document.createElement("div");
      backdrop.style.cssText = [
        "position:fixed",
        "inset:0",
        "display:flex",
        "align-items:center",
        "justify-content:center",
        "padding:16px",
        "box-sizing:border-box",
        "background:rgba(15,23,42,0.48)",
        "font-family:-apple-system,BlinkMacSystemFont,'Segoe UI','Microsoft YaHei',sans-serif",
        "color:#0f172a",
      ].join(";");

      const card = document.createElement("div");
      card.style.cssText = [
        "width:min(420px,calc(100vw - 32px))",
        "box-sizing:border-box",
        "background:#ffffff",
        "border:1px solid #e2e8f0",
        "border-radius:16px",
        "box-shadow:0 24px 60px rgba(15,23,42,0.28)",
        "padding:20px",
      ].join(";");

      const title = document.createElement("h2");
      title.textContent = String(config.title || "飞花通行密钥");
      title.style.cssText = "margin:0 0 8px;font-size:18px;line-height:1.35;font-weight:650;letter-spacing:-0.01em";

      const message = document.createElement("p");
      message.textContent = String(config.message || "");
      message.style.cssText = "margin:0;font-size:14px;line-height:1.55;color:#475569";

      card.appendChild(title);
      card.appendChild(message);

      if (config.detail) {
        const detail = document.createElement("p");
        detail.textContent = String(config.detail);
        detail.style.cssText = "margin:8px 0 0;font-size:13px;line-height:1.5;color:#64748b;word-break:break-all";
        card.appendChild(detail);
      }

      const choices = Array.isArray(config.choices)
        ? config.choices.filter((choice) => choice && typeof choice.id === "string")
        : [];

      let finished = false;
      const finish = (value) => {
        if (finished) return;
        finished = true;
        document.removeEventListener("keydown", onKeyDown, true);
        host.remove();
        resolve(value);
      };

      if (choices.length > 0) {
        const list = document.createElement("div");
        list.style.cssText = "display:grid;gap:8px;margin:14px 0 2px";
        for (const choice of choices) {
          const button = document.createElement("button");
          button.type = "button";
          button.style.cssText = [
            "display:block",
            "width:100%",
            "padding:10px 12px",
            "box-sizing:border-box",
            "text-align:left",
            "border:1px solid #e2e8f0",
            "border-radius:10px",
            "background:#f8fafc",
            "color:#0f172a",
            "cursor:pointer",
            "font-size:13px",
            "line-height:1.45",
          ].join(";");
          const primary = document.createElement("strong");
          primary.style.cssText = "display:block;font-weight:600";
          primary.textContent = String(choice.userName || choice.displayName || choice.id);
          button.appendChild(primary);
          if (choice.displayName && choice.displayName !== choice.userName) {
            const secondary = document.createElement("span");
            secondary.style.cssText = "display:block;color:#64748b;font-size:12px;margin-top:2px";
            secondary.textContent = String(choice.displayName);
            button.appendChild(secondary);
          }
          button.addEventListener("click", () => finish(choice.id));
          list.appendChild(button);
        }
        card.appendChild(list);
      }

      const actions = Array.isArray(config.actions) && config.actions.length > 0
        ? config.actions
        : [
            { id: "confirm", label: config.confirmLabel || "继续", primary: true },
            { id: "cancel", label: config.cancelLabel || "取消" },
          ];
      const actionsRow = document.createElement("div");
      actionsRow.style.cssText = "display:flex;justify-content:flex-end;gap:8px;margin-top:18px;flex-wrap:wrap";
      for (const action of actions) {
        if (!action || typeof action.id !== "string") continue;
        const button = document.createElement("button");
        button.type = "button";
        button.textContent = String(action.label || action.id);
        button.style.cssText = action.primary
          ? [
              "padding:8px 14px",
              "border:1px solid #2563eb",
              "border-radius:10px",
              "background:#2563eb",
              "color:#ffffff",
              "cursor:pointer",
              "font-size:13px",
              "font-weight:600",
            ].join(";")
          : [
              "padding:8px 14px",
              "border:1px solid #e2e8f0",
              "border-radius:10px",
              "background:#ffffff",
              "color:#0f172a",
              "cursor:pointer",
              "font-size:13px",
            ].join(";");
        button.addEventListener("click", () => finish(action.id));
        actionsRow.appendChild(button);
      }
      card.appendChild(actionsRow);
      backdrop.appendChild(card);
      shadow.appendChild(backdrop);
      document.documentElement.appendChild(host);

      const onKeyDown = (event) => {
        if (event.key === "Escape") {
          event.preventDefault();
          event.stopPropagation();
          finish(null);
        }
      };
      document.addEventListener("keydown", onKeyDown, true);
      backdrop.addEventListener("click", (event) => {
        if (event.target === backdrop) finish(null);
      });
      requestAnimationFrame(() => {
        const focusTarget = card.querySelector("button");
        if (focusTarget) focusTarget.focus();
      });
    });
  }

  async function handleLocked(message, passkeyId, probe) {
    for (;;) {
      const action = await showPrompt({
        title: "密码保险库已锁定",
        message: "请在飞花中解锁密码保险库，然后重试。",
        actions: [
          { id: "open", label: "打开飞花", primary: true },
          { id: "retry", label: "我已解锁，重试" },
          { id: "cancel", label: "取消" },
        ],
      });
      if (action !== "open" && action !== "retry") {
        return { ok: false, error: { code: "denied", message: "已取消使用飞花通行密钥" } };
      }
      if (action === "open") {
        await sendBackground({ type: "petaldesk.passkey.open-manager" }).catch(() => {});
        continue;
      }
      const response = await requestPasskeySafe(message, passkeyId, probe);
      if (response && response.ok === false && response.error && response.error.code === "locked") {
        continue;
      }
      return response;
    }
  }

  async function handleCreate(message) {
    const options = message.options && typeof message.options === "object" ? message.options : {};
    const rpId = String(options.rp && options.rp.id || "");
    const userName = String(options.user && options.user.name || "");
    const action = await showPrompt({
      title: "创建通行密钥",
      message: `${rpId || "这个网站"} 想要保存一个通行密钥到飞花。`,
      detail: userName ? `账户：${userName}` : "",
      confirmLabel: "保存到飞花",
      cancelLabel: "取消",
    });
    if (action !== "confirm") {
      respond(message.requestId, { ok: false, error: { code: "denied", message: "已取消创建通行密钥" } });
      return;
    }
    let response = await requestPasskeySafe(message, null, false);
    if (response && response.ok === false && response.error && response.error.code === "locked") {
      response = await handleLocked(message, null, false);
    }
    respond(message.requestId, response || { ok: false, error: { code: "unknown", message: "飞花没有返回通行密钥结果" } });
  }

  async function handleGet(message) {
    const options = message.options && typeof message.options === "object" ? message.options : {};
    const rpId = String(options.rpId || "");

    // First ask the desktop which stored passkeys match this site. This avoids
    // showing a PetalDesk prompt when the user has no matching passkey, and
    // avoids signing anything before the user picks an account.
    let response = await requestPasskeySafe(message, null, true);
    if (response && response.ok === false && response.error && response.error.code === "locked") {
      response = await handleLocked(message, null, true);
    }
    if (
      response
      && response.ok === false
      && response.error
      && response.error.code === "passkey_credential_not_found"
    ) {
      respond(message.requestId, {
        ok: false,
        error: { code: "no-credentials", message: "没有找到可用的通行密钥" },
      });
      return;
    }
    if (
      response
      && response.ok === false
      && response.error
      && response.error.code === "selection-required"
      && Array.isArray(response.error.choices)
    ) {
      const choices = response.error.choices;
      if (choices.length === 0) {
        respond(message.requestId, { ok: false, error: { code: "no-credentials", message: "没有找到可用的通行密钥" } });
        return;
      }
      let selected = null;
      if (choices.length === 1) {
        const action = await showPrompt({
          title: "使用飞花通行密钥",
          message: `${rpId || "这个网站"} 请求使用已保存的通行密钥。`,
          detail: choices[0].userName || choices[0].displayName || "",
          confirmLabel: "继续",
          cancelLabel: "取消",
        });
        if (action !== "confirm") {
          respond(message.requestId, { ok: false, error: { code: "denied", message: "已取消使用飞花通行密钥" } });
          return;
        }
        selected = choices[0].id;
      } else {
        const choice = await showPrompt({
          title: "选择通行密钥",
          message: `选择用于 ${rpId || "这个网站"} 的账户。`,
          choices,
          actions: [{ id: "cancel", label: "取消" }],
        });
        if (!choice) {
          respond(message.requestId, { ok: false, error: { code: "denied", message: "已取消使用飞花通行密钥" } });
          return;
        }
        selected = choice;
      }
      response = await requestPasskeySafe(message, selected, false);
      if (response && response.ok === false && response.error && response.error.code === "locked") {
        response = await handleLocked(message, selected, false);
      }
    }
    respond(message.requestId, response || { ok: false, error: { code: "unknown", message: "飞花没有返回通行密钥结果" } });
  }

  root.addEventListener("message", (event) => {
    if (event.source !== root) return;
    const data = event.data;
    if (!data || typeof data !== "object") return;
    if (data.type === "petaldesk.passkey.hello") {
      root.postMessage({ type: "petaldesk.passkey.ready" }, "*");
      return;
    }
    if (data.type !== "petaldesk.passkey.request") return;
    if (typeof data.requestId !== "string" || !data.requestId) return;
    if (data.kind === "create") {
      void handleCreate(data).catch((error) => {
        respond(data.requestId, {
          ok: false,
          error: {
            code: "native-disconnected",
            message: error && error.message ? error.message : "PetalDesk passkey bridge failed",
          },
        });
      });
    } else if (data.kind === "get") {
      void handleGet(data).catch((error) => {
        respond(data.requestId, {
          ok: false,
          error: {
            code: "native-disconnected",
            message: error && error.message ? error.message : "PetalDesk passkey bridge failed",
          },
        });
      });
    }
  });
})(typeof window !== "undefined" ? window : globalThis);
