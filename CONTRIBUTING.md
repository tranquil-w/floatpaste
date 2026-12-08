# 开发与贡献

本文提供开发环境、常用命令、验证方式和贡献要求。理解模块关系从 [架构概览](docs/architecture.md) 开始；术语使用 [CONTEXT.md](CONTEXT.md) 的命名。

## 环境与常用命令

使用 Windows 10/11 x64 和 Rust MSVC 工具链（含 C++ 构建工具与 Windows SDK）。统一检查入口使用 PowerShell 7.2+（`pwsh`）；发布说明与检查入口的回归脚本使用 Node.js 22，无需安装 npm 依赖。

| 命令 | 说明 |
|------|------|
| `pwsh -NoProfile -File scripts/check.ps1` | 完整检查入口，在已就绪的后台 Windows Sandbox 中运行 L2 和 L3；范围与报告见下文 |
| `cargo run -p floatpaste-native --bin floatpaste` | 启动桌面应用（debug） |
| `cargo test` | 运行 Rust 测试（覆盖 `floatpaste-core` 与 `floatpaste-native`）。在日常桌面直接调用时，L2 入口与 L3 会在接触桌面前报错 |
| `pwsh -NoProfile -File scripts/test-sandbox.ps1 -Prepare` | 首次准备交互沙盒，会打开沙盒窗口。准备好后切回日常应用，保持沙盒窗口非最小化。见 [沙盒测试](docs/testing.md#本地沙盒-e2e) |
| `pwsh -NoProfile -File scripts/test-sandbox.ps1` | 只运行沙盒桌面测试，在已就绪的后台沙盒中运行 bin 单元测试（含 L2 入口）与严格 L3，日常实例可继续运行 |
| `cargo test -p floatpaste-native --test e2e_smoke` | 在隔离的 Windows 会话直接运行真进程 E2E，需先设置 `FLOATPASTE_ALLOW_HOST_DESKTOP_TESTS=1`。见 [测试隔离](docs/testing.md#隔离) |
| `cargo build -p floatpaste-native` | 独立构建原生程序（debug），与测试构建分别核对 |
| `cargo build --release -p floatpaste-native` | 发布构建 |
| `cargo run -p floatpaste-native --bin picker-snapshot -- <light\|dark> <tag> [hover-y] [blur]` | 无头渲染速贴观感快照到 `.artifacts/snapshot/`（诊断工具，不模拟桌面输入） |

`package.json` 保留发版 tag 校验所用的版本号和测试快捷命令。`npm run test:rust` 在宿主运行 Rust 测试，跳过 L2 入口与 L3 冒烟入口。快照工具的完整参数见 [picker-snapshot.rs](crates/floatpaste-native/src/bin/picker-snapshot.rs) 头部说明，验收场景见 [测试体系](docs/testing.md)。

### 环境限制（WSL）

本项目依赖 Windows 原生 API（剪贴板、系统托盘、全局快捷键）。在 WSL 中开发时，用 `./scripts/win-cargo <cargo 子命令与参数>` 把命令转发到 Windows 工具链执行（如 `./scripts/win-cargo build -p floatpaste-native`）。

## 验证与交付

Rust 改动须通过格式检查、完整 Rust 测试（含 L2 入口与严格 L3）和独立 native 构建。日常桌面上使用统一检查入口，桌面测试在 Windows Sandbox 内执行。测试分层、共享资源串行、隔离钩子和失败排查遵循 [测试体系](docs/testing.md)；针对当前改动补足对应风险证据，不能用局部检查替代必需门槛。

迭代时先完成最小回归和受影响的桌面验收，方案收敛后再跑三项门槛；需要定位全局回归时可提前运行完整检查。验证后若行为变化，按影响补跑相关检查；提交动作本身不要求重跑仍有效的验证。视觉缺陷的取证与断言原则见 [缺陷复现与验收](docs/testing.md#缺陷复现与验收)。

| 改动范围 | 需要核对的证据 |
| --- | --- |
| 规则、状态、持久化与资源生命周期 | 在合适的单元或 L1 层核对正常、边界及失败条件；服务契约经过公开业务入口 |
| 窗口、交互与观感 | 相关 L2 契约与截图；焦点、真实按键、上屏注入、材质和第三方接收按影响在交互桌面验证 |
| 发布说明脚本与模板 | `node --test scripts/release-notes.test.mjs`；其他发布流程改动按发布指南验收 |
| 仅文档或导航 | 核对事实、命令来源、路径、入站引用和读者阅读路径；不因纯文档修改强制运行 Rust 测试或构建 |

日常 CI 使用 `-NoSandbox` 在 GitHub 托管的临时 Windows runner 上按锁定依赖执行相同门槛。E2E 以严格模式运行，主要业务段必须执行，焦点段跳过会单独报告，失败实例日志作为 Artifact 保留。发版步骤、交付程序验收与失败恢复统一见 [发布流程](docs/release/process.md)。

交付说明对应实际文件、版本或程序，区分实现进展与验收结果；必要覆盖缺失时说明原因和剩余动作。具体结果状态与授权边界遵循 [协作约定](AGENTS.md#执行与验证)。

### 统一检查入口

本地与日常 CI 共用 `scripts/check.ps1`，从任意工作目录调用均以脚本所在仓库为准；不依赖用户 skill。开发流程 skill 可读取本仓库规范并调用此入口，业务契约与验收门槛始终由仓库维护。

| 命令参数 | 检查范围 |
| --- | --- |
| 无参数或 `-Scope All` | 脚本回归 → Rust 格式 → 宿主 Rust 测试 → 独立 native 构建 → Windows Sandbox 桌面测试 |
| `-Scope Rust` | 执行格式检查、宿主 Rust 测试、独立 native 构建和 Windows Sandbox 桌面测试 |
| `-Scope Scripts` | 仅执行 `node --test scripts/check.test.mjs scripts/release-notes.test.mjs` |
| `-NoSandbox` | 在当前 Windows 会话显式放行 L2 与 L3。用于 GitHub 托管 runner 或专用 Windows 会话 |
| `-NoDesktop` | 只做非桌面检查，保留所选范围的脚本、Rust 格式、非桌面 Rust 测试与独立构建。报告标明 L2 和 L3 跳过 |
| `-UiSnapshots` | 在所选范围后追加 100%、125%、150% 三档 L2 截图。默认在沙盒内执行，只有与 `-NoSandbox` 同用时才使用当前会话 |

默认沙盒路径只复用已就绪的后台测试沙盒。沙盒缺失、在前台、被最小化或失去响应时，桌面步骤失败。`-ReuseOnly` 保留为兼容参数，与默认行为相同。宿主路径的桌面许可仅在显式指定 `-NoSandbox` 时生效，脚本退出时恢复调用环境。常规 Rust 门槛使用 `--locked`、严格 E2E、默认缩放和当前源码构建的测试程序。准备专用 Windows 会话和判断各模式的覆盖范围，见 [测试隔离](docs/testing.md#隔离)。

每次运行独占创建 `.artifacts/checks/<时间>-<随机后缀>/`，保存逐步日志和 `result.json`。报告记录 `desktop_mode`、执行范围、命令、退出码、覆盖提示及执行前后的 Git 状态和源码 SHA256。`sandbox` 引用常规沙盒桌面测试的访客和宿主报告，记录测试退出码、焦点还原、速贴与搜索上屏，以及后台运行记录。`snapshots` 记录各档 PNG 目录、文件数及适用的沙盒报告。后台运行记录或测试证据缺失时检查失败，首个失败停止后续步骤。报告残留 `running` 或执行期间源码发生变化时，需按影响重新验证。

日常 CI 传入 `-NoSandbox`，始终上传报告和隔离实例日志到 `ci-checks` Artifact。脚本回归在独立临时仓库内替换外部命令，仅验证调度、失败与证据语义，不替代真实 Rust 检查。修改入口时运行 `node --test scripts/check.test.mjs`，涉及实际门槛或 CI 接线时再运行完整入口。

需要在 GitHub runner 上生成截图时，在 Actions 手动运行 `CI` 并勾选 `ui_snapshots`。同一 runner 会先准备 1920×1080 桌面，离线安装 Windows 简体中文补充字体，并在原有字体之后加入等线回退，然后执行 `-NoSandbox -UiSnapshots`。三档 PNG、会话环境和字体安装日志与完整检查报告一同保存到 `ci-checks` Artifact。

### 交付前自审

- 审查本任务的最终 diff（含新增文件），确认改动与目标、验收一致；检查遗漏调用方或活文档、无关修改、调试代码与临时内容，保留协作者已有改动。
- 检查新增状态、依赖、配置、抽象和兼容分支是否有当前用途，是否重复已有能力；检查吞错、默认成功及遗漏取消或资源回收的路径，按目标简化，保留必要的失败处理。
- 确认验证结果对应最终代码或交付程序及实际环境；复跑范围按上方验证要求判断，旧快照的通过结果不能代替新行为验收。

自审须完整执行，通常在内部完成；交付时汇报影响结果的问题与修正、验证结果和未覆盖行为，无需逐项复述已通过的清单。

## 调试与诊断

- 应用日志的过滤与重启生效规则见 [日志级别](docs/runtime-behavior.md#日志级别)。
- 日志写入 `%APPDATA%\floatpaste\logs`，文件以 `floatpaste-native.log` 为前缀按天滚动，最多保留 15 个文件；主目录不可用时写入 `%TEMP%\FloatPaste\logs`。
- 默认不记录窗口标题或 UIA 元素名称；设置 `FLOATPASTE_DIAGNOSTIC_LOG=1` 后启用这些字段，耗时日志只记录阶段与数量。共享诊断日志前检查其中的敏感信息。
- 窗口生命周期用 `session_id` 关联，上屏异步操作同时记录 `operation_id`；日志队列丢弃计数每 30 秒检查并在新增丢弃时报告，日志基建见 [system.rs](crates/floatpaste-native/src/system.rs)。panic 日志包含线程名与堆栈，钩子在 [main.rs](crates/floatpaste-native/src/main.rs)。
- 「应用启动诊断」记录版本、PID、实际 exe 路径与敏感文本诊断开关，用于核对提权接管后实际运行的程序与开关状态；面板隐藏后下次呼出的 `idle_ms` 表示实际闲置时长，首次呼出为空。
- 静默启动使用 `--silent`；二次启动通过单实例命名事件唤醒已有实例的速贴后退出。

## 代码与文档

- Rust 遵循 `rustfmt` 默认格式，模块与函数使用 `snake_case`，类型使用 `PascalCase`。
- 文档语言、领域术语与同步维护要求遵循 [协作约定](AGENTS.md)；按 [文档地图](docs/README.md) 找到对应位置，避免无关样式改动。
- 本文档维护环境、命令、验证门槛与贡献流程；实现新增的行为细节、日志字段与配置项在代码注释或对应专题文档就近说明，不随实现提交在本文件逐项登记。

## 提交与 Pull Request

- 操作前查看 `git status --short`、`git diff` 和 `git diff --cached`，确认工作区与暂存区中的改动归属。提交时用 `git add -- <本任务文件路径>` 明确选择文件，并检查暂存 diff；同一文件混有其他任务修改时按 hunk 暂存。未获授权，不提交已有的其他修改。
- 混合工作区不使用 `git add .`、`git add -A`、`git commit -a`，也不执行整仓恢复、清理或 stash（如 `git reset --hard`、`git restore .`、`git checkout -- .`、`git clean -fd`、`git stash`）；不要为方便验证而收走或丢弃协作者的修改。
- 评审先使用 `git diff`、`git show` 等只读方式；除非任务需要切换检出，不为查看另一个分支或 PR 直接切换当前工作树。
- 提交信息与 PR 标题统一使用 `type(scope): 中文摘要`；`type` 使用 `feat`、`fix`、`perf`、`docs`、`refactor`、`test`、`build`、`ci`、`chore` 或 `revert`，按实际变化选择。`scope` 可省略，按受影响模块填写，如 `core`、`native`、`hotkey`、`ui`、`release`。
- 摘要简短说明实际变化，不加句号，例如 `fix(hotkey): 防止 Alt 快捷键触发菜单`、`docs: 完善贡献指南`。
- 破坏性变化使用 `!` 或 `BREAKING CHANGE:` 标记，并说明影响与迁移方式；发布说明的分类与生成规则见 [发布流程](docs/release/process.md#发布说明)。
- PR 说明用户可见变化、涉及模块与关联问题，附自动检查结果；自动化未覆盖的相关行为提供手动验证步骤及结果。
- 界面改动附截图或录屏。
- 涉及数据库、快捷键或系统权限时，说明迁移与回退影响。
