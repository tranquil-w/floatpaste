# FloatPaste 架构概览

本文说明模块边界、主要数据流和窗口职责，帮助定位改动入口。领域术语见 [CONTEXT.md](../CONTEXT.md)，行为细节由 [运行行为与数据约定](runtime-behavior.md) 和各专题维护。

## 产品约束

- Windows 10/11 x64 桌面剪贴板工具，业务数据保存在本机，剪贴内容不发送给外部服务。
- 速贴优先保持目标应用的输入焦点；自由文本搜索、编辑和设置由正常获焦窗口承担。
- Rust 单进程、Slint 软件渲染，平台集成直接使用 Win32。

## 模块与依赖

Cargo workspace 包含两个 crate：

| 模块 | 职责与依赖约束 |
|------|----------------|
| `floatpaste-core/domain` | 数据、业务概念与错误类型，不执行数据库、文件或 Win32 操作；`AppError` 保留 rusqlite、IO、JSON 与 Windows 错误转换 |
| `floatpaste-core/repository` | rusqlite 数据访问、FTS5 与数据库迁移 |
| `floatpaste-core/services` | 业务规则、存储服务与平台流程编排；上屏、定位等流程直接调用 platform/windows |
| `floatpaste-core/platform/windows` | 剪贴板、快捷键、单实例、窗口控制等 Win32 集成，通过回调暴露事件，不反向依赖窗口框架 |
| `floatpaste-core/theme.rs` | 色板、语义 token 派生与对比度校正 |
| `floatpaste-native/src` | 窗口会话与回调装配；各窗口提供 `wire()`，`main.rs` 负责启动顺序与模块接线 |
| `floatpaste-native/ui` | Slint 界面与共享主题全局 |

core 不依赖 Slint；不依赖 Slint 类型的纯逻辑（如展示格式化）放在 core，以便脱离 GUI 测试。

core 的 `repository/sqlite_repository.rs` 为仓储入口，维护 `SqliteRepository` 结构、主/只读连接与搜索会话控制；`repository/sqlite_repository/` 下的 `items.rs`、`search.rs`、`tags.rs`、`maintenance.rs`、`fts.rs`、`mapping.rs` 分别承担条目读写、搜索与翻页快照、标签管理、清理与压缩、FTS 索引维护和行映射（外部调用方仍经 `sqlite_repository::SqliteRepository` 访问；配置与窗口状态位于同级 `repository/settings.rs`，建表与迁移位于 `repository/schema.rs`）。

native 的 `app.rs` 持有各窗口共享的应用上下文，窗口弱引用只在事件循环线程升级；`app_state.rs` 维护可跨线程访问的会话与缓存数据。纯列表导航由 core 的 `services/list_navigation.rs` 共用，Slint 上屏菜单模型由 native 的 `paste_actions.rs` 投影，避免让一个窗口模块成为其他窗口的公共依赖入口。

`main.rs` 在创建窗口前接线 `redraw_drain.rs`，处理器经 `app.rs` 的应用上下文读取 `app_state.rs` 中的速贴会话状态和编辑、设置窗口句柄。

## 主要数据流

```mermaid
flowchart LR
    Clipboard[Windows 剪贴板] --> Monitor[Win32 监听]
    Monitor --> Services[core 业务服务]
    Services --> Repository[SQLite / FTS5 / 图片文件]
    Services --> Session[native 窗口会话]
    UI[Slint 界面回调] --> Session
    Session --> Services
    Session --> Paste[上屏编排]
    Paste --> Clipboard
    Paste --> Target[恢复目标窗口并注入 Ctrl+V]
```

平台回调和后台结果转发到事件循环后更新窗口属性与模型；缩略图与速贴底图跨线程传原始像素，Slint 图像在 UI 线程创建。速贴与搜索共用缩略图缓存和同条目的在途解码。剪贴板消息线程同时处理 Windows 会话通知，core 的共享隐私代际串联录入、发布、注入与恢复；窗口收口回到事件循环执行。清理服务经仓储事务登记待删除图片，再由文件存储完成回收和重试；具体边界见[运行行为](runtime-behavior.md#隐私边界与输入上限)。速贴定位与底图准备在后台执行，采用时限与回退规则见 [无焦点速贴指南](no-focus-picker.md)。

### 列表与预览的后台工作

- 搜索首页需要刷新筛选项时，在同一个后台请求中先读取标签和来源再查询条目，事件循环按同一请求序号接收两者。磁盘库搜索、标签与来源统计使用独立只读连接（带单槽翻页快照），改条件或关闭搜索时通过 SQLite 中断中止陈旧查询并在关闭时释放快照。搜索排序和失败处理见[搜索排序](runtime-behavior.md#搜索排序)。
- 速贴只提交可见范围及相邻行，搜索先预取首页前 12 行，其余图片接近视口时按实际行位置请求。事件循环管理两条等待队列，各保留最多 50 项，优先派发速贴。最多两批并行，每批最多三张，回填后再派发。关闭窗口时撤掉该窗口等待项，删除和清除同时作废解码凭据。已启动批次可运行至结束；只按有效凭据和当前行 ID 回填，缓存淘汰时同步释放行持有的旧图。
- 悬浮气泡的文本、文件详情读取和图片预览共用一个后台任务和最新一个等待项，独立于列表缩略图。切换目标或取消时撤掉等待项，已启动任务结束后按悬停令牌和宿主状态检查是否仍可显示。静态提示不占用后台任务。
- 速贴呼出时列表查询与定位/底图准备并行在后台执行，后台完成后通过事件循环回调通知界面线程；速贴与搜索的常规单条上屏载荷读取收口在 `paste_flow.rs` 的后台只读线程（`paste-load`），回界面线程校验会话代际、活跃态与隐私代际后再趁属主窗口存活发布剪贴板。

## 窗口职责

| 窗口 | 焦点 | 职责 |
|------|------|------|
| 速贴 | 无焦点 | 最近条目、会话键导航、收藏、两段式删除与上屏 |
| 搜索窗口 | 正常获焦 | 全文搜索、类型/标签/来源筛选、分页、收藏、两段式删除与进入编辑 |
| 编辑窗口 | 正常获焦 | 当前条目的内容编辑与标签管理，关闭返回来源窗口 |
| 设置窗口 | 正常获焦 | 设置保存与运行时联动、排除应用、标签管理 |
| 悬浮气泡 | 无焦点、点击穿透 | 条目预览与提示 |
| 托盘 | — | 打开窗口、暂停/恢复监听与退出 |

五窗口启动即建，共享事件循环。文本「粘贴为文件…」的命名窗口按需创建，确认或取消后释放；来源会话与上屏目标由共享上屏流程保留。速贴、搜索窗口与悬浮气泡平时停在屏外；编辑与设置窗口通过 Win32 真隐藏进入停屏，Slint 侧保持窗口存活。显隐、前台归还、置顶和定位约束统一见 [无焦点速贴指南](no-focus-picker.md)。

速贴窗口以 `picker.rs` 为入口，负责会话生命周期、输入会话、窗口显隐与回调接线。`picker/` 下的 `rows.rs` 维护列表刷新、预览裁排与缩略图回填，`actions.rs` 负责确认上屏、更多操作菜单、收藏与两段式删除，`preparation.rs` 处理尺寸定位、后台准备与底图烘焙。

搜索窗口以 `search.rs` 为入口，负责会话、共享状态和回调接线。`search/` 下的 `query.rs` 执行查询调度、分页与结果回写，`filters.rs` 处理关键词防抖和筛选，`rows.rs` 维护行模型、选中与缩略图，`actions.rs` 负责上屏、动作菜单、收藏与删除，`geometry.rs` 处理高度同步与拖动。

编辑窗口以 `editor.rs` 为入口，负责窗口装配、会话显隐、源窗让位与回调接线。`editor/` 下的 `content.rs` 处理加载、草稿编辑、保存关闭与删除，`tags.rs` 负责标签增删与建议补全，`draft_history.rs` 与 `text_cleanup.rs` 分别维护撤销重做与文本清理。

设置窗口以 `settings.rs` 为入口，负责分页常量、窗口打开水合与回调接线。`settings/` 下的 `draft.rs` 处理草稿收集、冲突检测、防抖保存与按键录制工具，`privacy.rs` 负责监听暂停、清除历史与数据清理，`runtime.rs` 处理运行时联动、系统主题变化、Explorer 重启与预览模型，`tags.rs` 负责标签管理，`autostart.rs` 负责自启动任务同步。

以上窗口外的调用方仍经对应入口模块访问。各组测试放在对应子目录，桌面契约仍由单个 L2 入口串行执行。

固定显示由 `dock.rs` 管理停靠位置、窗口区域和指针计时，键盘接管及窗口生命周期仍由 `picker.rs` 负责。搜索多选由 `batch.rs` 保存有序 ID，在后台读取或组合载荷，回到事件循环校验会话后交给 `paste_flow.rs` 统一发布。见[连续粘贴与多选合并](runtime-behavior.md#连续粘贴与多选合并)。

跨窗口滚动条由速贴、搜索窗口和设置窗口共用，速贴和搜索窗口共用上屏动作菜单及其尺寸。两项共享组件定义在 `ui/common.slint`。

### 设置页结构

设置窗口按「设置作用于哪个对象或流程」分页，不设「通用」「行为」一类兜底桶——兜底桶没有判定规则，新设置只能按历史惯例落位。页序即导航顺序：Slint 侧由导航数组顺序决定页面 `if` 条件与 `NavIcon.kind`，Rust 侧以 `settings.rs::section` 的常量命名同一序号；重排页面时两处一起改，界面与测试只引用名字，不再出现散落的数字。

| 页 | 归入的判断 | 当前内容 |
|----|------------|----------|
| 速贴与上屏 | 只影响速贴显示，或影响条目写出去的方式（对速贴与搜索共用） | 条目数、卡片高度、显示位置、粘贴触发、恢复剪贴板、默认次级动作（展开后逐项配置） |
| 快捷键 | 键位本身，含全局热键、会话键与其开关 | 打开速贴、Win+V 接管、搜索窗口、会话键、数字直达 |
| 外观 | 观感 token 与窗口材质 | 界面模式、主题预设、强调色、背景材质 |
| 系统 | 进程如何启动、以什么权限运行、输出多少诊断日志 | 自启、静默启动、管理员权限（动作与启动策略分行）、日志级别 |
| 隐私与数据 | 不采集什么、留多久、怎么清 | 手动与定时暂停监听、排除应用、历史保留设置、普通删除回收期限、危险区清除 |

标签与关于不是偏好项，在导航分隔线下单列：前者是内容管理（动态列表），后者是版本与项目信息。新增设置先回答「作用于谁 / 是偏好还是状态 / 后果是否可逆」再定页；不可逆动作独立成卡（危险区），不与配置行同卡同权。

## 改动入口

Rust 文件路径相对于对应 crate 的 `src/`；Slint 界面位于 native 的 `ui/`：

| 改动范围 | 主要入口 | 当前约束 |
|----------|----------|----------|
| 单条删除与撤销 | native 的 `undo_delete.rs` 维护短时撤销入口，core 的 `services/clip_service.rs` 与仓储负责数据恢复 | [单条删除与撤销](runtime-behavior.md#单条删除与撤销) |
| 录入、去重、搜索与标签 | core 的 `services/`、`repository/sqlite_repository.rs` | [运行行为与数据约定](runtime-behavior.md) |
| 采集隐私、保留与清除 | core 的 `state.rs`、`platform/windows/clipboard_monitor.rs`、`session_privacy.rs`、`services/privacy_service.rs`、`input_limits.rs`、`clip_service.rs`、`retention_service.rs`；native 的 `settings.rs` | [隐私边界](runtime-behavior.md#隐私边界与输入上限)与[数据模型](runtime-behavior.md#数据模型) |
| HTML 采集、发布与恢复 | core 的 `platform/windows/clipboard_formats.rs`、`services/html_format.rs`、`services/paste_support.rs` | 白名单同会话采集，解析在锁外；HTML 只作载荷，不交界面执行，见 [运行行为与数据约定](runtime-behavior.md) |
| 文本用途识别与内容身份 | core 的 `services/text_kind.rs`、`services/text_identity.rs` | 识别与搜索归一化分离；用途不参与 hash，见 [运行行为与数据约定](runtime-behavior.md) |
| 启动、日志与共享状态 | native 的 `main.rs`、`system.rs`、`app.rs`、`app_state.rs` | [开发与诊断](../CONTRIBUTING.md) |
| 窗口与上屏 | native 的 `picker.rs`、`search.rs`、`overlay.rs`、`redraw_drain.rs`、`paste_flow.rs`、`text_file.rs`；core 的 `services/text_file_storage.rs` | [窗口时序与防坑](no-focus-picker.md) |
| 会话键与外部操作退出 | core 的 `platform/windows/session_keyboard.rs`（RegisterHotKey）、`mouse_monitor.rs`（LL 鼠标钩子）、`picker_dismiss.rs`（键盘旁路与前台通知） | [速贴会话退出](no-focus-picker.md#速贴会话退出) |
| 插入符定位 | core 的 `platform/windows/picker_position.rs`、`uia_caret.rs`、`services/picker_position_service.rs` | [窗口时序与防坑](no-focus-picker.md) |
| 编辑交互 | native 的 `editor.rs` 与 `ui/editor.slint` | [编辑窗口规格](editor-window.md) |
| 主题与材质 | core 的 `theme.rs`、`backdrop.rs`；native 的 `theme_bridge.rs`、`overlay.rs` | [主题系统](theme-system.md) |
| 自启与提权 | core 的 `launch_mode.rs`、`platform/windows/startup.rs`、`elevated_task.rs` | [运行行为与数据约定](runtime-behavior.md) |

重要方案的背景和取舍由 [文档地图中的 ADR](README.md#决策依据) 索引；测试与发布分别见 [测试体系](testing.md) 和 [发布流程](release/process.md)。
