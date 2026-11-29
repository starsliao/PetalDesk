## 主要更新

- 新增 Passkey（通行密钥）支持。Windows 桌面端配合 Firefox/Chrome/Edge 扩展，在顶层页面接管 WebAuthn：网页调用 `navigator.credentials.create/get` 时，扩展显示飞花确认框，桌面端校验 `rpId` 必须是页面 origin 的可注册后缀，再用密码保险库中的 P-256 私钥生成或签名。私钥与断言结果只存在于本机加密密码库和内存通道，不写入扩展存储、磁盘或日志。
- MFA 验证器图标从 Emoji 升级为 17 个内置品牌 LOGO：阿里云、腾讯云、华为云、GitHub、GitLab、Google、Gmail、微软、AWS、Azure、Amazon、网易、Cloudflare、币安、火币、火狐、欧易。编辑账户、导入识别结果和手动输入都能直接选择；账户列表图标放大，LOGO 占比提高，宽版 LOGO 会自动占满更多图标区域。
- 截图窗口按捕获内容的真实比例计算高度，避免置顶贴图被拉伸变形。

## Passkey 当前边界

- 仅处理顶层页面；跨域 iframe、conditional/silent mediation、direct/enterprise attestation、cross-platform attachment、非 ES256 算法和扩展未连接等情况会回退浏览器原生 WebAuthn。
- 仅支持 ES256（COSE `-7`）与 `attestation: "none"`；暂不支持 PRF、largeBlob、credBlob 和跨设备 hybrid/CTAP2 转发。
- 需要桌面端飞花正在运行、浏览器扩展已安装、密码库已解锁。macOS 当前版本不提供密码管理器，因此 Passkey 也只在 Windows 生效。

## 兼容

- 现有密码保险库可直接读取；Passkey 作为新字段写入同一加密密码库，旧版本仍能读取原有密码数据。
- MFA 保险库格式未变，旧 Emoji 图标继续显示；新品牌 LOGO 以 `logo:<id>` 形式存储在原有图标字段中。
- 没有改变恢复密码、数据存储路径或跨设备恢复规则。

## 验证

- `cargo test --lib`：462 passed，3 ignored（含 Passkey 创建/断言、`rpId` 校验、加密存储与 MFA 图标归一化）。
- `pnpm test`：47 个测试文件、426 个测试全部通过（含 MFA 品牌图标选择、显示与回退）。
- `npm --prefix browser-extension test`：180 passed（含主世界 WebAuthn 序列化、`PublicKeyCredential` 重建、原生回退与后台转发）。
- `pnpm check`：0 errors / 0 warnings；`pnpm build` 构建成功。
- `web-ext lint`：0 errors、0 notices、0 warnings；Firefox AMO 上传包与审核源码包已生成。
