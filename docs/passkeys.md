# Passkey（通行密钥）支持

## 结论：不是必须浏览器插件

“浏览器插件”不是实现 Passkey 的唯一方式，但它是最快、最跨浏览器的方式。当前存在两条可行路线：

| 路线 | 是否需要浏览器扩展 | 适用平台 | 用户体验 | 实现成本 |
| --- | --- | --- | --- | --- |
| **A. 扩展拦截 WebAuthn**（本次实现） | 需要 Chrome/Edge/Firefox 扩展 | Windows（桌面端密码库）+ 任意支持扩展的浏览器 | 网页调用 `navigator.credentials.create/get` 时，扩展弹出飞花的确认框，桌面端生成/签名 | 低，复用现有 Native Messaging 通道 |
| **B. Windows 原生 Passkey Provider** | 不需要扩展 | Windows 11 24H2+（2025 年 11 月更新） | Chrome/Edge 调起 Windows 通行密钥选择器，里面出现“飞花” | 高，需要 MSIX 打包 + COM + `IPluginAuthenticator` |

LastPass 浏览器插件的做法属于路线 A：扩展在页面主世界接管 `navigator.credentials.create/get`，把 WebAuthn 请求转给本地密码库。它不需要操作系统级注册，因此 Chrome、Edge、Firefox 都能用。

如果希望“不装浏览器插件，飞花后台驻留就能用”，路线 B 在 Windows 11 24H2+ 上可行。微软在 2025 年 11 月的安全更新中正式提供了 Passkey Plugin API，1Password 和 Bitwarden 已经用这种方式出现在 Windows 通行密钥选择器里。它要求：

- 应用必须以 **MSIX** 包安装（当前飞花是 NSIS 安装包，需要新增 MSIX 打包/签名流程）；
- 在 `Package.appxmanifest` 中声明 COM 类，并实现 `IPluginAuthenticator`；
- 调用 `WebAuthNPluginAddAuthenticator` 注册，使用 `WebAuthNPluginAuthenticatorAddCredentials` 同步凭据元数据；
- 用户验证走 `WebAuthNPluginPerformUserVerification`（Windows Hello）；
- Windows SDK 10.0.26100.7175+，系统为 Windows 11 24H2+ 且安装 2025 年 11 月更新；
- 仅 Windows；macOS 需要另做 Authentication Services 的 Credential Provider Extension。

因此建议分两期：**先用路线 A 覆盖现有浏览器扩展用户**（本次已完成），**再把路线 B 作为“无扩展模式”的第二阶段**。需要注意：Windows 原生 Provider 能覆盖 Chrome/Edge 以及使用 Windows WebAuthn 栈的浏览器和原生应用；Firefox 是否能走到同一个 Provider 取决于其 WebAuthn 实现，因此 Firefox 仍建议保留扩展路径。

## 本次实现：扩展拦截 WebAuthn（路线 A）

### 组成

| 文件 | 作用 |
| --- | --- |
| `src-tauri/src/passkeys.rs` | 纯 Rust 的 WebAuthn 客户端：生成 P-256 密钥、构造 attestation/assertion、CBOR/COSE 编码、rpId 与 origin 校验 |
| `src-tauri/src/passwords.rs` | Passkey 存入现有加密密码保险库（`passkeys` 字段），提供创建、断言、列表、删除 |
| `src-tauri/src/password_browser.rs` | 处理扩展事件 `passkeyRequest`，调用密码库并回传 `password.passkeyResult` |
| `browser-extension/src/shared/webauthn-hook.js` | 在页面主世界（`world: "MAIN"`，`document_start`）接管 `navigator.credentials.create/get` |
| `browser-extension/src/content/passkey-bridge.js` | 隔离世界：显示确认框/账户选择框，转发到后台 |
| `browser-extension/src/background/password-bridge.js` | 扩展后台：挂起请求、转发 Native Messaging 事件、接收桌面结果 |
| `src/lib/passwords.ts` / `PasswordManagerTool.svelte` | 桌面端 Passkey 列表与删除 |

### 流程

1. 网页调用 `navigator.credentials.create({ publicKey })`。
2. 主世界脚本把 `challenge`、`user.id`、`rp.id`、`pubKeyCredParams`、`excludeCredentials` 等序列化为 base64url/JSON。
3. 隔离世界显示“创建通行密钥”确认框；用户确认后发消息到扩展后台。
4. 后台通过现有 Native Messaging 通道发送 `passkeyRequest` 事件（带 `origin`、`tabId`、`frameId`）。
5. 桌面端校验 `rpId` 必须是页面 origin 的可注册后缀，生成 P-256 密钥并把私钥写入加密密码库，返回 attestation。
6. 结果经 `password.passkeyResult` 回到扩展，再回到页面主世界，重建 `PublicKeyCredential` 对象。

登录（`navigator.credentials.get`）流程相同，但返回 assertion；多账户时桌面端返回 `selection-required` 和账户列表，由扩展显示选择框后再签名。

### 安全边界

- **rpId 绑定**：桌面端用 `validate_rp_id` 校验页面 origin 的 host 必须等于 `rpId`，或是 `rpId` 的子域；防止页面为别的网站创建/读取通行密钥。
- **只处理顶层页面**：子帧中的 WebAuthn 请求直接回退浏览器原生实现。
- **必须解锁**：桌面端只接受密码库已解锁的会话；锁定时返回 `locked`，扩展提示打开飞花并重试。
- **私钥不落地明文**：私钥以 base64url 存在现有 XChaCha20-Poly1305 加密密码库中，内存中的 `StoredPasskey` 在 Drop 时 zeroize。
- **扩展不持久化**：私钥、签名、断言结果不写扩展 storage、磁盘或日志。
- **不劫持原生验证器**：`conditional`/`silent` mediation、`direct`/`enterprise` attestation、`cross-platform` attachment、非 ES256 算法、扩展未连接、没有匹配凭据等情况都回退浏览器原生 WebAuthn，避免把用户锁在门外。

### 当前限制

- 仅 ES256（COSE `-7`）和 `attestation: "none"`；不支持 PRF、largeBlob、credBlob、企业 attestation。
- 不实现跨设备 hybrid/CTAP2 转发；这些请求回退浏览器原生实现。
- 仅顶层页面；跨域 iframe 不接管。
- 需要桌面端飞花正在运行、浏览器扩展已安装、密码库已解锁。
- 通行密钥随密码库备份/恢复；目前没有单独的 Passkey 导出/导入 UI。
- macOS 当前版本的密码管理器本身未启用，因此本次 Passkey 也只在 Windows 桌面端生效。

### 验证

- `cargo test --lib`：454 passed, 3 ignored（含 Passkey 加密存储、创建/断言、多账户选择、rpId 校验）。
- `browser-extension: npm test`：180 passed（含主世界序列化、`PublicKeyCredential` 重建、回退、后台转发与结果回传）。
- `pnpm check`：0 errors / 0 warnings。
- `pnpm vitest run --no-file-parallelism`：411 passed（完整前端测试套件）。
- 浏览器端到端（真实 Chrome/Edge + 真实 Google Passkey 页面）尚未在本机执行；需要安装未打包扩展并运行桌面端后手工验证。

## 第二阶段：Windows 原生 Passkey Provider（路线 B）

目标：不安装浏览器扩展，让 Windows 通行密钥选择器直接出现“飞花”。

需要新增：

1. **MSIX 打包**：Tauri 产物 + `Package.appxmanifest` + 代码签名证书；安装后注册 `windows.packagedCredentialManager` 扩展点。
2. **COM 服务器**：实现 `IPluginAuthenticator`（`PluginAuthenticatorImpl`），处理 `MakeCredential`/`GetAssertion`、凭据元数据增删、锁定状态。
3. **注册**：调用 `WebAuthNPluginAddAuthenticator`（或 `WebAuthNPluginAddAuthenticator2`）注册 AAGUID、名称、RpId；用 `WebAuthNPluginAuthenticatorAddCredentials` 同步凭据缓存。
4. **用户验证**：`WebAuthNPluginPerformUserVerification` 走 Windows Hello；验证成功后才允许签名/导出公钥。
5. **与飞花密码库通信**：COM 服务器与飞花主进程通过现有的本机 named pipe 或新的本地 IPC 通信，私钥仍只存在于加密密码库。
6. **打包/发布**：MSIX 需要签名和安装；更新器与安装向导需要适配。

参考：Microsoft Learn “Plugin passkey manager support”、`Microsoft/windows-classic-samples` 的 PasskeyManager 示例、`Microsoft/webauthn` 头文件中的 `WebAuthNPlugin*` API。
