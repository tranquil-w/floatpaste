# 剪贴采集与隐私

剪贴采集与隐私覆盖日常监听开关持久化、排除应用、系统剪贴板写入触发录入与去重，以及锁屏停止采集等隐私边界，验证时必须严格保护用户个人数据库与系统剪贴板。

## 子功能

- `monitoring-toggle-persist`：在不写系统剪贴板的前提下切换监听状态，验证 `user_settings.pauseMonitoring` 在只读 SQLite 中即时落盘。
- `clipboard-ingest-and-retention`：在 Windows Sandbox 内写系统剪贴板，触发真实录入、去重、溢出清理与快照恢复。

## 用户入口（用户视角）

- 右键系统托盘图标 → 点击「暂停监听」/「恢复监听」，或设置窗口「隐私与数据」页切换「暂停监听」。
- 在任意应用中执行复制（`Ctrl+C`），触发 FloatPaste 监听入库。

## 驱动配方

前置条件（`monitoring-toggle-persist`，不碰剪贴板，可与日常实例并行）：

- 隔离实例已启动且通过 `doctor`。

- **暂停监听并核对落盘。** 先运行 `fp_verify.py db --mode summary` 确认初始 `pause_monitoring == false`；运行 `fp_verify.py signal toggle-monitoring`，等待 300ms 后重查 `fp_verify.py db --mode summary`，断言 `pause_monitoring == true`（也可用 `fp_verify.py db --mode settings` 查看完整 `user_settings`）。
- **恢复监听并核对落盘。** 再次运行 `fp_verify.py signal toggle-monitoring`，等待 300ms 后重查 `fp_verify.py db --mode summary`，断言 `pause_monitoring == false`。

- **在 Windows Sandbox 执行系统剪贴板 E2E。** 在仓库根目录运行 `powershell -NoProfile -File .\scripts\test-sandbox.ps1`，按本轮报告目录中的 `result.json`、`stdout.log` 和 `stderr.log` 核对结果。沙盒剪贴板与宿主隔离，日常实例可继续运行。

## 注意点与已知边界

- `APPDATA` 重定向无法阻止用户日常实例监听同一系统剪贴板，因此任何写入系统剪贴板的测试绝不能在日常实例运行时偷跑。
- 若需要手动验证宿主剪贴板，且日常实例正开启「始终以管理员身份启动」（UAC）或常规退出超时，`daily pause` 会返回退出码 `2` 并拒绝强杀，须由用户在托盘手动退出后继续。
- 真实 Windows `Win+L` 锁屏停采边界与第三方富文本目标程序（Word/Excel/浏览器）粘贴格式兼容性仍依赖真机桌面样本验收，不能仅靠 L3 合成 `WM_WTSSESSION_CHANGE` 推断。
