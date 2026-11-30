## 主要更新

- 截图标注工具条更新：
  - 第 5 个马赛克按钮换成九宫格图标，与工具实际功能对应。
  - 线型新增「实心箭头」并设为默认：箭头从尾部收尖，逐渐加粗，末端是宽三角箭头，不再使用圆头细线；箭头会随线宽等比缩放，短箭头自动缩小箭头部分。
  - 箭头工具后新增「标序号」工具：点击一次放置一个实心圆圈序号，自动递增 1、2、3……；工具参数可调整大小，并可点「重置序号」让下一次点击重新从 1 开始。普通截图与长截图工具条同步支持，序号支持撤销、重做、拖动和删除。
- 置顶贴图尺寸修复：贴图窗口改为按截图的物理像素 1:1 创建，不再受系统缩放比例和旧的 720×520 初始上限影响；在 150% 缩放、远程桌面等场景下不会缩小或放大，图片解码完成前也不会被比例修正逻辑压扁。只有截图超过屏幕 90% 时才等比缩小。
- 新增 Passkey（通行密钥）支持。Windows 桌面端配合 Firefox/Chrome/Edge 扩展，在顶层页面接管 WebAuthn：网页调用 `navigator.credentials.create/get` 时，扩展显示飞花确认框，桌面端校验 `rpId` 必须是页面 origin 的可注册后缀，再用密码保险库中的 P-256 私钥生成或签名。私钥与断言结果只存在于本机加密密码库和内存通道，不写入扩展存储、磁盘或日志。
- MFA 验证器图标从 Emoji 升级为 17 个内置品牌 LOGO：阿里云、腾讯云、华为云、GitHub、GitLab、Google、Gmail、微软、AWS、Azure、Amazon、网易、Cloudflare、币安、火币、火狐、欧易。编辑账户、导入识别结果和手动输入都能直接选择；账户列表图标放大，LOGO 占比提高，宽版 LOGO 会自动占满更多图标区域。

## Passkey 当前边界

- 仅处理顶层页面；跨域 iframe、conditional/silent mediation、direct/enterprise attestation、cross-platform attachment、非 ES256 算法和扩展未连接等情况会回退浏览器原生 WebAuthn。
- 仅支持 ES256（COSE `-7`）与 `attestation: "none"`；暂不支持 PRF、largeBlob、credBlob 和跨设备 hybrid/CTAP2 转发。
- 需要桌面端飞花正在运行、浏览器扩展已安装、密码库已解锁。macOS 当前版本不提供密码管理器，因此 Passkey 也只在 Windows 生效。

## 兼容

- 截图标注只存在于当前截图会话，不写入磁盘，不涉及数据格式变更；置顶贴图只改变窗口尺寸计算，不改变图片内容。
- 现有密码保险库可直接读取；Passkey 作为新字段写入同一加密密码库，旧版本仍能读取原有密码数据。
- MFA 保险库格式未变，旧 Emoji 图标继续显示；新品牌 LOGO 以 `logo:<id>` 形式存储在原有图标字段中。
- 没有改变恢复密码、数据存储路径或跨设备恢复规则。

## 验证

- `cargo test --lib`：462 passed，3 ignored（含截图几何、置顶贴图尺寸、Passkey、MFA 图标与更新器）。
- `pnpm test`：47 个测试文件、427 个测试全部通过（含截图标注、序号重置与贴图比例）。
- `npm --prefix browser-extension test`：180 passed。
- `pnpm check`：0 errors / 0 warnings。
- `pnpm build`：构建成功。
