## 主要更新

- 新增「AI会话」小工具（小工具菜单 / 托盘菜单）：完整移植 cc-switch 的会话管理功能，点开即最大化窗口，界面与 cc-switch 一致。
- 支持全部 17 个会话来源：Claude Code、Codex、OpenCode、Hermes、Gemini CLI、Pi、Oh My Pi、Grok Build、OpenClaw、MiniMax Code、Kimi Code、CodeBuddy、DeepSeek Harness、Antigravity、Copilot CLI、WorkBuddy、ZCode。
- 会话列表支持全部应用/单应用切换、按时间/按项目分组、相对时间、项目路径、最后消息摘要；支持按标题、目录、首末消息、会话 ID 搜索，以及消息正文全文搜索。
- 阅读页支持执行过程折叠、工具调用参数/输出、思考内容、diff、Markdown、代码块、图片、右侧对话目录、全部/对话/改动过滤、会话内查找、上一条/下一条切换。
- 顶部菜单提供复制整段为 Markdown、导出为 Markdown 文件、复制时包含思考、复制会话 ID、复制源文件路径、重新读取、删除；恢复操作提供复制恢复命令（macOS 保留一键终端恢复）。
- 支持多选批量删除、刷新列表、会话记录位置说明。

## 兼容

- 会话扫描为只读；正文搜索索引写入 `%LOCALAPPDATA%\PetalDesk\ai-sessions`，不修改各应用自身的会话文件。
- 便签、密码、MFA、截图等现有数据格式不变。
- Windows 下「恢复」按钮与 cc-switch 原版一致，为复制恢复命令；一键终端恢复仅 macOS 支持。

## 验证

- `cargo test --lib`：473 passed，3 ignored。
- `pnpm test`：47 个测试文件、427 个测试全部通过。
- `npm --prefix browser-extension test`：180 passed。
- `pnpm check`：0 errors / 0 warnings。
- `pnpm build`：构建成功。
- Tauri 开发版冒烟验证：会话列表、按项目分组、正文搜索、阅读页、顶部菜单、应用下拉均正常。
