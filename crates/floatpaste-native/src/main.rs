// release 不带控制台窗口（日志落文件，debug 保留终端便于排查）
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! FloatPaste 原生壳（Slint + 软件渲染）。
//!
//! 复用 floatpaste-core，启动时继承旧壳的数据。本阶段完成速贴面板、
//! 搜索窗口、编辑窗口、设置窗口与系统托盘的复刻（无焦点会话模型 / 长按
//! 导航 / 外击关闭 / 悬停预览 / 三种定位 / 尺寸记忆 / 主题 / 搜索会话 /
//! 两段式删除 / 文本编辑与标签管理 / 设置防抖自动保存与运行时联动）。

mod app;
mod app_icon;
mod app_state;
mod batch;
#[cfg(test)]
mod desktop_test_guard;
mod dock;
mod editor;
mod overlay;
mod paste_actions;
mod paste_flow;
mod picker;
mod redraw_drain;
mod search;
mod settings;
mod system;
mod text_file;
mod theme_bridge;
mod thumbnails;
mod tooltip;
mod tray;
mod tray_menu;
mod undo_delete;
mod win32_ext;

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use slint::ComponentHandle;

use floatpaste_core::domain::error::AppError;
use floatpaste_core::domain::settings::DEFAULT_MAIN_SHORTCUT;
use floatpaste_core::launch_mode::{self, LaunchMode};
use floatpaste_core::platform::windows::clipboard_monitor::ClipboardMonitor;
use floatpaste_core::platform::windows::elevated_task;
use floatpaste_core::platform::windows::elevation;
use floatpaste_core::platform::windows::hotkey;
use floatpaste_core::platform::windows::mouse_monitor;
use floatpaste_core::platform::windows::session_keyboard;
use floatpaste_core::platform::windows::single_instance;
use floatpaste_core::platform::windows::winv_takeover;
use floatpaste_core::theme;

use app::App;
use app_state::SharedState;

slint::include_modules!();

/// ERROR_HOTKEY_ALREADY_REGISTERED：组合键已被其他程序（或系统）注册
pub(crate) const ERROR_HOTKEY_OCCUPIED: u32 = 1409;
/// 哨兵码：Win+V 与本应用主/搜索快捷键组合相同而跳过注册（非系统占用，
/// 与 1409 区分开供设置页给出不同指引）
pub(crate) const HOTKEY_ERROR_WINV_SELF_CONFLICT: u32 = u32::MAX;
/// 全局快捷键 id：速贴唤起 / 搜索窗口 / Win+V 接管（均唤起速贴面板）
pub(crate) const HOTKEY_ID_MAIN: u32 = 1;
pub(crate) const HOTKEY_ID_SEARCH: u32 = 2;
pub(crate) const HOTKEY_ID_WINV: u32 = 3;

fn main() {
    // Slint 内置开关：Windows 上隐藏窗口即销毁 winit 窗口与软渲染帧缓冲，
    // 下次显示自动重建。编辑/设置窗口关闭即回收内存；overlay 装配窗口
    // （速贴/搜索/tooltip）显隐走停屏与 Win32 路径，不触发此行为
    std::env::set_var("SLINT_DESTROY_WINDOW_ON_HIDE", "1");
    let args: Vec<String> = std::env::args().collect();

    // 运行产物清理辅助路径：删除数据目录等产物时不得持有其日志句柄，
    // 必须先于文件日志初始化路由；结果走报告文件而非日志
    if let Some(exit_code) = run_cleanup_sidecar(&args) {
        std::process::exit(exit_code);
    }

    let logging = system::init_logging();
    install_panic_hook();

    // 提权辅助路径（UAC 重入自身）：完成管理员自启任务的注册/卸载后以
    // 退出码报告结果。必须先于单实例检查——旧实例正持锁等待本进程结果
    if let Some(exit_code) = run_elevated_sidecar(&args) {
        drop(logging);
        std::process::exit(exit_code);
    }

    // 提权重启：新实例（经 UAC 启动）先等旧实例释放单实例互斥量再正常
    // 接管；等待超时则照常继续，由单实例检查兜底（唤醒旧实例）
    if args
        .iter()
        .any(|arg| arg == launch_mode::ELEVATED_RELAUNCH_ARG)
    {
        single_instance::wait_mutex_release(std::time::Duration::from_secs(5));
    }

    let launch_mode = LaunchMode::from_env();

    // 单实例：已有实例时通过命名事件唤醒其速贴会话并退出当前进程
    let _single_instance = match single_instance::acquire_or_focus_existing(launch_mode, || {
        single_instance::signal_wake_event()
    }) {
        Ok(Some(guard)) => Some(guard),
        Ok(None) => return,
        Err(error) => {
            tracing::error!("单实例检查失败，退出当前实例: {error}");
            return;
        }
    };

    let core = match system::init_core() {
        Ok(core) => core,
        Err(error) => {
            tracing::error!("初始化核心状态失败: {error}");
            return;
        }
    };
    if let Some(logging) = &logging {
        match core.current_settings() {
            Ok(settings) => logging.finish_startup(settings.log_level),
            Err(error) => tracing::warn!("读取日志级别失败: {error}"),
        }
    }

    if let Err(error) =
        floatpaste_core::services::history_service::HistoryService::ensure_welcome_item(
            &core.repository,
        )
    {
        tracing::warn!("写入欢迎条目失败: {error}");
    }

    let redraw_app = Rc::new(RefCell::new(None));
    if let Err(error) = slint::BackendSelector::new()
        .with_winit_custom_application_handler(redraw_drain::RedrawDrain::new(redraw_app.clone()))
        .select()
    {
        tracing::error!("初始化 Slint winit 后端失败: {error}");
        return;
    }

    // ── 窗口创建 ──
    let picker_win = match QuickPasteWindow::new() {
        Ok(win) => win,
        Err(error) => {
            tracing::error!("创建速贴窗口失败: {error}");
            return;
        }
    };
    let tooltip_win = match TooltipWindow::new() {
        Ok(win) => win,
        Err(error) => {
            tracing::error!("创建预览窗口失败: {error}");
            return;
        }
    };
    let tray_menu_win = match TrayMenuWindow::new() {
        Ok(win) => win,
        Err(error) => {
            tracing::error!("创建托盘菜单窗口失败: {error}");
            return;
        }
    };
    let search_win = match SearchWindow::new() {
        Ok(win) => win,
        Err(error) => {
            tracing::error!("创建搜索窗口失败: {error}");
            return;
        }
    };
    // 编辑窗口：普通带框窗（任务栏可见、可缩放），启动即建、按需显示
    let editor_win = match EditorWindow::new() {
        Ok(win) => win,
        Err(error) => {
            tracing::error!("创建编辑窗口失败: {error}");
            return;
        }
    };
    // 设置窗口：普通带框窗（同旧版 label=manager），启动即建、按需显示
    let settings_win = match SettingsWindow::new() {
        Ok(win) => win,
        Err(error) => {
            tracing::error!("创建设置窗口失败: {error}");
            return;
        }
    };

    let state = Arc::new(SharedState::new(core));

    let app = App {
        state: state.clone(),
        picker: picker_win.as_weak(),
        tooltip: tooltip_win.as_weak(),
        tray_menu: tray_menu_win.as_weak(),
        search: search_win.as_weak(),
        editor: editor_win.as_weak(),
        settings: settings_win.as_weak(),
    };
    redraw_app.replace(Some(app.clone()));

    // ── 二次启动唤醒：打开速贴会话（等价于按下主快捷键）──
    {
        let app_for_wake = app.clone();
        if let Err(error) =
            floatpaste_core::platform::windows::single_instance::listen_wake(move || {
                let triggered = std::time::Instant::now();
                tracing::info!("收到二次启动唤醒");
                let app = app_for_wake.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    tracing::debug!(
                        queue_ms = triggered.elapsed().as_millis(),
                        "处理二次启动唤醒"
                    );
                    picker::toggle(&app);
                });
            })
        {
            tracing::warn!("装载唤醒事件失败，二次启动将无法唤起面板: {error}");
        }
    }

    // ── 系统明暗变化：跟随系统模式下即时重应用全窗主题 ──
    {
        let app_for_theme = app.clone();
        if let Err(error) =
            floatpaste_core::platform::windows::theme_change::listen_system_theme_change(
                move || {
                    let app = app_for_theme.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        settings::on_system_theme_changed(&app);
                    });
                },
            )
        {
            tracing::warn!("装载系统明暗监听失败，跟随系统模式回落为开窗/保存时重读: {error}");
        }
    }

    // ── E2E 优雅退出：测试收尾经命名事件请求退出，走与托盘退出相同的
    //    收尾路径（强杀被测实例若撞上其剪贴板临界区会把系统剪贴板锁死；
    //    未设置 FLOATPASTE_INSTANCE_ID 时为空操作）──
    {
        let core_for_exit = state.core.clone();
        if let Err(error) =
            floatpaste_core::platform::windows::single_instance::listen_test_exit(move || {
                tracing::info!("收到测试退出事件，请求事件循环退出");
                core_for_exit.begin_quit();
                let _ = slint::quit_event_loop();
            })
        {
            tracing::warn!("装载测试退出事件失败: {error}");
        }
    }

    // ── 安装器退出请求：覆盖安装时按当前程序路径请求本实例退出，
    //    走与托盘退出相同的收尾路径，避免强杀锁死系统剪贴板 ──
    {
        let core_for_shutdown = state.core.clone();
        if let Err(error) =
            floatpaste_core::platform::windows::single_instance::listen_install_shutdown(
                move || {
                    tracing::info!("收到安装器退出请求，请求事件循环退出");
                    core_for_shutdown.begin_quit();
                    let _ = slint::quit_event_loop();
                },
            )
        {
            tracing::warn!("装载安装器退出监听失败: {error}");
        }
    }

    // ── E2E 托盘命令：测试经命名事件驱动「切换监听」，走与托盘菜单选择
    //    相同的处理路径（模态菜单点击无法可靠自动化；未设置
    //    FLOATPASTE_INSTANCE_ID 时为空操作）──
    {
        let app_for_toggle = app.clone();
        if let Err(error) =
            floatpaste_core::platform::windows::single_instance::listen_test_toggle_monitoring(
                move || {
                    tracing::info!("收到测试监听切换事件");
                    let app = app_for_toggle.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        tray::toggle_monitoring(&app);
                    });
                },
            )
        {
            tracing::warn!("装载测试监听切换事件失败: {error}");
        }
    }

    // ── E2E 托盘命令：测试经命名事件驱动「打开搜索」，走与托盘菜单
    //    「打开搜索」相同的动作路径（搜索窗几何断言依赖真窗口；未设置
    //    FLOATPASTE_INSTANCE_ID 时为空操作）──
    {
        let app_for_open_search = app.clone();
        if let Err(error) =
            floatpaste_core::platform::windows::single_instance::listen_test_open_search(
                move || {
                    tracing::info!("收到测试打开搜索事件");
                    let app = app_for_open_search.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        search::open_global(&app);
                    });
                },
            )
        {
            tracing::warn!("装载测试打开搜索事件失败: {error}");
        }
    }

    // ── E2E 键盘路径：测试经命名事件触发搜索窗 key-close 回调（与 Esc
    //    按键经键位解析后的终点相同），供真进程断言关闭后的前台还原；
    //    未设置 FLOATPASTE_INSTANCE_ID 时为空操作──
    {
        let app_for_escape = app.clone();
        if let Err(error) =
            floatpaste_core::platform::windows::single_instance::listen_test_search_escape(
                move || {
                    let app = app_for_escape.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        // 真实 Esc 只在搜索窗活跃时可达（FocusScope 收到按键
                        // 的前提），未活跃时忽略以对齐该语义
                        if app.state.is_search_active() {
                            app.with_search(|win| win.invoke_key_close());
                        }
                    });
                },
            )
        {
            tracing::warn!("装载测试搜索 Esc 事件失败: {error}");
        }
    }

    // ── E2E 运行产物清理：测试经命名事件驱动设置页同一条请求+确认路径；
    //    确认框点击依赖真实交互，测试经此入口覆盖退出后的删除与重启 ──
    {
        let app_for_cleanup = app.clone();
        if let Err(error) =
            floatpaste_core::platform::windows::single_instance::listen_test_cleanup_products(
                move || {
                    tracing::info!("收到测试清理运行产物事件");
                    let app = app_for_cleanup.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        settings::run_cleanup_products_for_test(&app);
                    });
                },
            )
        {
            tracing::warn!("装载测试清理运行产物事件失败: {error}");
        }
    }

    // ── E2E 键盘路径：测试经命名事件触发速贴收藏切换（与会话键处理后的
    //    终点相同，仅绕过按键分发层）；未设置 FLOATPASTE_INSTANCE_ID 时为
    //    空操作──
    {
        let app_for_favorite = app.clone();
        if let Err(error) =
            floatpaste_core::platform::windows::single_instance::listen_test_picker_favorite(
                move || {
                    let app = app_for_favorite.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        // 收藏键只在速贴会话内可达（FocusScope 前提）
                        if app.state.is_picker_active() {
                            picker::toggle_favorite(&app);
                        }
                    });
                },
            )
        {
            tracing::warn!("装载测试速贴收藏事件失败: {error}");
        }
    }

    // ── E2E 键盘路径：测试经命名事件触发搜索窗两段式删除（与删除键处理
    //    后的终点相同，仅绕过按键分发层）；未设置 FLOATPASTE_INSTANCE_ID
    //    时为空操作──
    {
        let app_for_delete = app.clone();
        if let Err(error) =
            floatpaste_core::platform::windows::single_instance::listen_test_search_delete(
                move || {
                    let app = app_for_delete.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if app.state.is_search_active() {
                            let index = app
                                .with_search(|win| win.get_selected().max(0) as usize)
                                .unwrap_or(0);
                            search::request_delete(&app, index);
                        }
                    });
                },
            )
        {
            tracing::warn!("装载测试搜索删除事件失败: {error}");
        }
    }

    {
        let app_for_delete = app.clone();
        if let Err(error) =
            floatpaste_core::platform::windows::single_instance::listen_test_picker_delete(
                move || {
                    let app = app_for_delete.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        picker::handle_session_action(
                            &app,
                            floatpaste_core::platform::windows::session_keyboard::SessionAction::DeleteEntry,
                        );
                    });
                },
            )
        {
            tracing::warn!("装载测试速贴删除事件失败: {error}");
        }
    }

    picker::wire(&app);
    search::wire(&app);
    editor::wire(&app);
    settings::wire(&app);
    settings::resume_pause_timer(&app);
    tray_menu::wire(&app);

    // ── 窗口句柄与浮层样式：事件循环首轮装配（winit 惰性建窗，
    // show/停屏舞蹈统一在 overlay::silent_assemble）──
    // 主题写入放在停屏之后：属性变化使窗口变脏，Slint 在屏外完成首帧
    // 渲染与呈现——表面内容就绪后，任何上屏移动都立即有内容，开窗不闪
    // 透明（写在建窗之前不会触发屏外渲染，表面是空的）
    let app_for_init = app.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(picker_win) = app_for_init.picker.upgrade() else {
            return;
        };
        let Some(tooltip_win) = app_for_init.tooltip.upgrade() else {
            return;
        };
        let Some(tray_menu_win) = app_for_init.tray_menu.upgrade() else {
            return;
        };
        let Some(search_win) = app_for_init.search.upgrade() else {
            return;
        };
        let editor_win = app_for_init.editor.upgrade();
        let settings_win = app_for_init.settings.upgrade();

        if let Some(hwnd) = overlay::silent_assemble_parked(&tooltip_win) {
            app_for_init
                .state
                .tooltip_hwnd
                .store(hwnd, Ordering::SeqCst);
            // 穿透位守护：winit 异步样式重排会剥掉 TRANSPARENT/LAYERED，
            // 剥掉后 tooltip 盖在条目上吞点击（点铅笔无响应的根因）
            win32_ext::install_click_through_subclass(hwnd);
        }
        // 托盘菜单：无焦点停屏浮层（同 tooltip 装配；柔影为窗口内自绘，
        // 不挂 DWM 阴影），打开/关闭走 tray_menu 模块
        if let Some(hwnd) = overlay::silent_assemble_parked(&tray_menu_win) {
            app_for_init
                .state
                .tray_menu_hwnd
                .store(hwnd, Ordering::SeqCst);
        }
        // 搜索窗口可聚焦（需要真实键盘焦点），装配变体不带 NOACTIVATE
        match overlay::silent_assemble_focusable(&search_win) {
            Some(hwnd) => {
                app_for_init.state.search_hwnd.store(hwnd, Ordering::SeqCst);
            }
            None => tracing::error!("获取搜索窗口句柄失败，搜索会话不可用"),
        }
        // 编辑/设置窗：内容窗停屏装配（带系统标题栏；屏外保持 Slint 可见
        // 与表面有效，显隐走平移不销毁重建）。图标施加在装配内 show 前
        // 完成（见 silent_assemble_content 的首接触缓存说明）
        if let Some(win) = editor_win.as_ref() {
            match editor::assemble_window(win) {
                Some(hwnd) => {
                    app_for_init.state.editor_hwnd.store(hwnd, Ordering::SeqCst);
                }
                None => tracing::error!("获取编辑窗口句柄失败，编辑会话不可用"),
            }
        }
        if let Some(win) = settings_win.as_ref() {
            match overlay::silent_assemble_content(win) {
                Some(hwnd) => {
                    app_for_init
                        .state
                        .settings_hwnd
                        .store(hwnd, Ordering::SeqCst);
                }
                None => tracing::error!("获取设置窗口句柄失败，设置会话不可用"),
            }
        }

        // 速贴装配（屏外停屏）：模糊底为唤起时自绘烘焙（core::backdrop），
        // 不挂 DWM SystemBackdrop（Acrylic 模糊是激活态特权，无焦点窗
        // 拿不到玻璃感）
        match overlay::silent_assemble_parked(&picker_win) {
            Some(hwnd) => {
                win32_ext::use_client_side_shadow(hwnd);
                app_for_init.state.picker_hwnd.store(hwnd, Ordering::SeqCst);
            }
            None => tracing::error!("获取速贴窗口句柄失败，会话功能不可用"),
        }
        // 最小化恢复 → 重挂材质：DWM 偶发不重新应用 SystemBackdrop（实测
        // 编辑窗最小化再恢复后整窗失材质）。两个内容窗共用一个分派
        // 闭包，按 hwnd 认领窗口（材质策略已全局统一）
        let app_for_restore = app_for_init.clone();
        let restore_material = move |hwnd: isize| {
            let app = app_for_restore.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if hwnd == app.state.editor_hwnd.load(Ordering::SeqCst) {
                    if let Some(win) = app.editor.upgrade() {
                        win.set_material_active(overlay::apply_material(&app, hwnd));
                    }
                } else if hwnd == app.state.settings_hwnd.load(Ordering::SeqCst) {
                    if let Some(win) = app.settings.upgrade() {
                        win.set_material_active(overlay::apply_material(&app, hwnd));
                    }
                }
            });
        };
        // hwnd 非零即装配成功（装配失败时保持 0），可直接据此安装
        let editor_hwnd = app_for_init.state.editor_hwnd.load(Ordering::SeqCst);
        if editor_hwnd != 0 {
            win32_ext::install_material_restore_subclass(editor_hwnd, restore_material.clone());
        }
        let settings_hwnd = app_for_init.state.settings_hwnd.load(Ordering::SeqCst);
        if settings_hwnd != 0 {
            win32_ext::install_material_restore_subclass(settings_hwnd, restore_material.clone());
        }

        let settings = app_for_init.state.current_settings();
        let resolved =
            theme::resolve_theme(settings.theme_mode.clone(), theme::system_prefers_dark());
        let tokens = theme::derive_tokens(&settings.theme_preset, &settings.theme_accent, resolved);
        let editor_for_theme = app_for_init.editor.upgrade();
        let settings_for_theme = app_for_init.settings.upgrade();
        theme_bridge::apply_theme(
            Some(&picker_win),
            Some(&tooltip_win),
            Some(&tray_menu_win),
            Some(&search_win),
            editor_for_theme.as_ref(),
            settings_for_theme.as_ref(),
            &tokens,
        );
        app_for_init.state.set_applied_theme(tokens);

        // 主题写入后同步暖一次表面：停屏窗口收不到自发 WM_PAINT，
        // 不主动泵一次呈现，上屏首帧会是透明的
        win32_ext::warm_surface(app_for_init.state.picker_hwnd.load(Ordering::SeqCst));
        win32_ext::warm_surface(app_for_init.state.search_hwnd.load(Ordering::SeqCst));

        // 窗口句柄、主题与表面齐备后才接受热键，冷启动不依赖先打开设置。
        sync_global_hotkeys(&app_for_init);
        // 固定显示需要速贴 HWND 和已暖好的窗口表面。
        dock::restore(&app_for_init);
    });

    // ── 剪贴板监听：录入成功后同步刷新速贴列表与搜索结果 ──
    {
        let app_for_sink = app.clone();
        let on_upsert: floatpaste_core::platform::windows::clipboard_monitor::ClipUpsertSink =
            Arc::new(move |_detail| {
                let app = app_for_sink.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    picker::refresh_list_changed(&app);
                    search::notify_clips_changed(&app);
                });
            });
        let app_for_session = app.clone();
        let on_session_changed = Arc::new(move |locked| {
            if locked {
                let app = app_for_session.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    undo_delete::clear(&app);
                    batch::clear(&app);
                    text_file::close(false);
                    picker::hide(&app, false);
                    app.state.set_picker_session(Default::default());
                    search::hide(&app, false);
                    tooltip::cancel(&app);
                    tray_menu::close(&app);
                });
            }
        });
        if let Err(error) =
            ClipboardMonitor::start(state.core.clone(), on_upsert, on_session_changed)
        {
            tracing::error!("启动剪贴板监听失败: {error}");
            tray::notify_failure(
                "无法建立剪贴板及锁屏监听，已暂停采集和上屏。请重启 FloatPaste 后重试。",
            );
        }
    }

    // ── 历史保留策略：定期回收软删记录、按 history_limit 压缩未收藏历史 ──
    floatpaste_core::services::retention_service::RetentionService::start(state.core.clone());

    // 启动时同步一次自启任务（Run 键存量迁移 + 任务缺失自愈；不弹 UAC，
    // 缺提权任务时留待用户改动设置时确认）
    settings::spawn_autostart_sync(&app, false);
    tray::start(app.clone());

    // 「始终以管理员身份运行」启动期自检：任务计划只覆盖登录自启，手动
    // 启动（图标/命令行）经 asInvoker manifest 拿不到提权。预期提权而
    // 实际未提权时经 UAC 重入自身（复用 --elevated-relaunch 闭环：本
    // 进程退出释放单实例互斥量，提权新实例接管）；UAC 取消则照常以
    // 普通权限运行，托盘气泡说明一次
    if launch_mode::needs_elevated_relaunch(
        app.state.current_settings().always_run_elevated,
        elevation::is_current_process_elevated(),
        &args,
    ) {
        // 透传原启动参数（--silent 等），提权接管后保持同一启动模式
        let mut relaunch_args: Vec<String> = args.iter().skip(1).cloned().collect();
        relaunch_args.push(launch_mode::ELEVATED_RELAUNCH_ARG.to_string());
        match elevation::relaunch_elevated(&relaunch_args.join(" ")) {
            Ok(()) => {
                tracing::info!("提权重启已获确认，退出当前实例交由提权实例接管");
                session_keyboard::end_session();
                mouse_monitor::end_session();
                floatpaste_core::platform::windows::picker_dismiss::end_session();
                ClipboardMonitor::stop();
                hotkey::stop_hotkeys();
                app.state.core.begin_quit();
                return;
            }
            Err(error) => {
                tracing::warn!("提权重启未获确认，继续以普通权限运行: {error}");
                tray::notify_elevation_declined();
            }
        }
    }

    // 清理重启后的首次启动：报告托盘气泡一次性说明结果
    show_cleanup_report(&args);

    // 必须用 until_quit 变体：Slint 默认在最后一个窗口关闭/隐藏时退出事件循环，
    // 而"隐藏窗口"是速贴应用的常态操作（Esc/粘贴/热键），会让整个进程静默退出。
    // 正常返回也要留痕：托盘常驻场景下"事件循环悄悄返回"与"进程崩溃"在
    // 用户侧都表现为快捷键全灭，日志必须能区分两者
    match slint::run_event_loop_until_quit() {
        Ok(()) => tracing::info!("事件循环已返回（收到 quit 或窗口 keepalive 归零），进入退出收尾"),
        Err(error) => tracing::error!("事件循环异常退出: {error}"),
    }

    dock::stop(&app);
    // 退出收尾：先停输入拦截与监听，再置退出标志
    session_keyboard::end_session();
    mouse_monitor::end_session();
    floatpaste_core::platform::windows::picker_dismiss::end_session();
    ClipboardMonitor::stop();
    hotkey::stop_hotkeys();
    state.core.begin_quit();
}

/// panic 默认钩子只写 stderr：release 是 windows_subsystem 应用无控制台，
/// panic 痕迹随 stderr 丢失，进程死得无声（日志戛然而止无法与崩溃区分）。
/// 这里转写 tracing 落日志文件；stderr 照写一份保住 debug 终端输出
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map(|location| {
                format!(
                    "{}:{}:{}",
                    location.file(),
                    location.line(),
                    location.column()
                )
            })
            .unwrap_or_else(|| "未知位置".to_string());
        let payload = if let Some(text) = info.payload().downcast_ref::<&str>() {
            (*text).to_string()
        } else if let Some(text) = info.payload().downcast_ref::<String>() {
            text.clone()
        } else {
            "非字符串载荷".to_string()
        };
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("unnamed");
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!(
            thread = thread_name,
            location,
            payload,
            backtrace = %backtrace,
            "panic"
        );
        eprintln!("panic 于 {location}: {payload}\n{backtrace}");
    }));
}

/// UAC 重入自身的辅助路径：按参数执行自启任务的注册/删除，退出码 0/1
/// 报告结果（等待方 run_elevated_and_wait 读取）。返回 Some(码) 表示本次
/// 进程就是辅助进程，不进 GUI。
fn run_elevated_sidecar(args: &[String]) -> Option<i32> {
    // 删除兜底：本地删除失败（任务 ACL 异常等）时经 UAC 重入删除
    if args
        .iter()
        .any(|arg| arg == launch_mode::REMOVE_ELEVATED_AUTOSTART_ARG)
    {
        let result = elevated_task::uninstall();
        if let Err(error) = &result {
            tracing::error!("自启任务删除失败: {error}");
        }
        return Some(if result.is_ok() { 0 } else { 1 });
    }
    if !args
        .iter()
        .any(|arg| arg == launch_mode::SETUP_ELEVATED_AUTOSTART_ARG)
    {
        return None;
    }
    // 注册 HIGHEST 任务（需提权）；任务动作参数 = SETUP 标记之外的剩余
    // 参数（当前只有 --silent，对应「开机时静默启动」设置）
    let task_arguments = args
        .iter()
        .filter(|arg| arg.as_str() != launch_mode::SETUP_ELEVATED_AUTOSTART_ARG)
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    let result = std::env::current_exe()
        .map_err(AppError::from)
        .and_then(|exe| elevated_task::install(&exe.to_string_lossy(), &task_arguments, true));
    if let Err(error) = &result {
        tracing::error!("自启任务注册失败: {error}");
    }
    Some(if result.is_ok() { 0 } else { 1 })
}

/// 运行产物清理辅助路径：按计划文件等旧实例退出、受限删除产物目录、写
/// 报告并重启主程序（带报告参数）。返回 Some(码) 表示本次进程就是辅助
/// 进程，不进 GUI。文件日志不初始化（不得占用待删除目录）；诊断信息走
/// 报告文件与 stderr
fn run_cleanup_sidecar(args: &[String]) -> Option<i32> {
    let index = args
        .iter()
        .position(|arg| arg == launch_mode::CLEANUP_RUN_ARG)?;
    let Some(plan_path) = args.get(index + 1) else {
        eprintln!("{} 缺少计划文件参数", launch_mode::CLEANUP_RUN_ARG);
        return Some(1);
    };
    // 发起实例的 PID：日志等句柄要到进程终止才由系统关闭，先等完全退出
    // 再删除；PID 缺失或解析失败按超时路径继续（占用失败由报告呈现）
    let owner_pid = args
        .get(index + 2)
        .and_then(|value| value.parse::<u32>().ok());
    let plan = match floatpaste_core::services::runtime_cleanup::read_plan(Path::new(plan_path)) {
        Ok(plan) => plan,
        Err(error) => {
            eprintln!("读取清理计划失败: {error}");
            // 发起实例已退出：尽力把主程序带回来（无报告可展示），避免
            // 应用静默消失；等不到退出则由单实例检查兜底
            if let Some(pid) = owner_pid {
                single_instance::wait_process_exit(pid, std::time::Duration::from_secs(30));
            }
            if let Ok(exe) = std::env::current_exe() {
                let _ = std::process::Command::new(exe).spawn();
            }
            return Some(1);
        }
    };
    if let Some(pid) = owner_pid {
        single_instance::wait_process_exit(pid, std::time::Duration::from_secs(30));
    }
    // 单实例互斥量兜底等待；超时仍尝试，占用失败写入报告
    single_instance::wait_mutex_release(std::time::Duration::from_secs(5));
    let results = floatpaste_core::services::runtime_cleanup::execute(&plan);
    if let Err(error) =
        floatpaste_core::services::runtime_cleanup::write_report(&plan.report_path, &results)
    {
        eprintln!("写入清理报告失败: {error}");
    }
    let _ = std::fs::remove_file(plan_path);
    match std::env::current_exe() {
        Ok(exe) => {
            if let Err(error) = std::process::Command::new(exe)
                .arg(launch_mode::CLEANUP_REPORT_ARG)
                .arg(&plan.report_path)
                .spawn()
            {
                eprintln!("重启 FloatPaste 失败: {error}");
                return Some(2);
            }
        }
        Err(error) => {
            eprintln!("无法定位可执行文件，重启失败: {error}");
            return Some(2);
        }
    }
    Some(0)
}

/// 清理重启后的主程序：读取报告并经托盘气泡说明结果，通知提交成功后才
/// 删除报告文件（托盘线程异步建窗，先等就绪；未送达时保留报告并留痕，
/// 避免结果在呈现前丢失）。报告缺失（辅助进程未产出）时静默跳过
fn show_cleanup_report(args: &[String]) {
    let Some(index) = args
        .iter()
        .position(|arg| arg == launch_mode::CLEANUP_REPORT_ARG)
    else {
        return;
    };
    let Some(report_path) = args.get(index + 1) else {
        tracing::warn!("{} 缺少报告文件参数", launch_mode::CLEANUP_REPORT_ARG);
        return;
    };
    let results =
        match floatpaste_core::services::runtime_cleanup::read_report(Path::new(report_path)) {
            Ok(results) => results,
            Err(error) => {
                tracing::warn!("读取清理报告失败: {error}");
                return;
            }
        };
    tracing::info!(?results, "运行产物清理报告");
    let notified = if tray::wait_ready(std::time::Duration::from_secs(2)) {
        match floatpaste_core::services::runtime_cleanup::CleanupItemResult::failure_summary(
            &results,
        ) {
            // 重试提示放在前缀，避免长失败列表经 200 字符截断吃掉指引
            None => tray::notify_info("运行产物已全部清理，FloatPaste 已按全新状态启动。"),
            Some(failures) => tray::notify_failure(&format!(
                "运行产物清理未全部完成，可在设置中再次执行清理重试。未清理：{failures}"
            )),
        }
    } else {
        false
    };
    if notified {
        let _ = std::fs::remove_file(report_path);
    } else {
        tracing::warn!(
            report = %report_path,
            "清理结果气泡未送达，报告文件保留在原位置"
        );
    }
}

/// 注册全局快捷键（主快捷键=速贴开关，搜索快捷键=搜索开关，Win+V 接管
/// 开启时追加速贴唤起入口）。设置保存后的重注册复用此函数：注册层同步
/// 注销并回收旧线程；外部占用导致的注册失败按 150ms 最多重试三次，
/// 末次仍有失败的 id 记入 state 供设置页展示
/// （1409=组合被其他程序占用，用户可见反馈）。
pub(crate) fn sync_global_hotkeys(app: &App) {
    let settings = app.state.current_settings();
    let shortcut_text = {
        let configured = settings.shortcut;
        if configured.trim().is_empty() {
            DEFAULT_MAIN_SHORTCUT.to_string()
        } else {
            configured
        }
    };
    let search_shortcut_text = settings.search_shortcut;
    let search_shortcut_enabled = settings.search_shortcut_enabled;
    // 快捷键无法解析时只跳过注册，不退出进程：剪贴板监听与
    // 二次启动唤起仍可用
    let main_spec = hotkey::parse_hotkey(&shortcut_text)
        .or_else(|| hotkey::parse_hotkey(DEFAULT_MAIN_SHORTCUT));
    let Some(main_spec) = main_spec else {
        tracing::error!("主快捷键无法解析（配置值与默认值均失败），跳过注册");
        return;
    };
    let mut specs: Vec<(u32, hotkey::HotkeySpec)> = vec![(HOTKEY_ID_MAIN, main_spec)];
    // 搜索快捷键与主快捷键相同时跳过（同组合键 RegisterHotKey 必失败）
    if search_shortcut_enabled {
        match hotkey::parse_hotkey(&search_shortcut_text) {
            Some(search_spec) if search_spec != main_spec => {
                specs.push((HOTKEY_ID_SEARCH, search_spec));
            }
            Some(_) => tracing::warn!("搜索快捷键与主快捷键相同，跳过注册"),
            None => tracing::warn!("搜索快捷键无法解析，跳过注册"),
        }
    }
    // Win+V 接管（ADR-0001）：先自愈注册表（设置开启但值被外部清除时
    // 补写）；与主/搜索快捷键相同则不注册（失败记录让设置页给出
    // 「与自身快捷键冲突」指引，区别于系统占用）
    let mut winv_self_conflict = false;
    if settings.takeover_winv {
        let winv_spec = hotkey::parse_hotkey("Win+V");
        match winv_takeover::is_enabled_in_registry() {
            Ok(true) => {}
            Ok(false) => {
                if let Err(error) = winv_takeover::enable_in_registry() {
                    tracing::warn!("补写 Win+V 接管注册表失败: {error}");
                }
            }
            Err(error) => tracing::warn!("读取 Win+V 接管注册表状态失败: {error}"),
        }
        let occupied =
            |spec: &hotkey::HotkeySpec| specs.iter().any(|(_, existing)| existing == spec);
        match winv_spec {
            Some(spec) if !occupied(&spec) => specs.push((HOTKEY_ID_WINV, spec)),
            Some(_) => {
                tracing::warn!("Win+V 与已有全局快捷键相同，跳过接管注册");
                winv_self_conflict = true;
            }
            None => tracing::warn!("Win+V 组合无法解析，跳过接管注册"),
        }
    }

    let mut last_failures: Vec<(u32, u32)> = Vec::new();
    let mut last_hard_error = false;
    for attempt in 0..3 {
        let app_for_hotkey = app.clone();
        let on_trigger = move |id: u32| {
            let triggered = std::time::Instant::now();
            tracing::info!("命中全局快捷键 id={id}");
            let app = app_for_hotkey.clone();
            let result = slint::invoke_from_event_loop(move || {
                tracing::debug!(
                    id,
                    queue_ms = triggered.elapsed().as_millis(),
                    "处理全局快捷键"
                );
                // 不做命中防抖：MOD_NOREPEAT 已在注册层过滤按住连发，
                // 人工连按每击必响应（开/关由击数次序决定）
                if id == HOTKEY_ID_SEARCH {
                    search::toggle_from_shortcut(&app);
                } else {
                    // 主快捷键与 Win+V 接管均打开速贴面板
                    picker::toggle(&app);
                }
            });
            if let Err(error) = result {
                tracing::error!("全局快捷键 id={id} 转发到事件循环失败: {error}");
            }
        };
        match hotkey::register_hotkeys(specs.clone(), on_trigger) {
            Ok(outcome) if outcome.failed.is_empty() => {
                last_failures.clear();
                last_hard_error = false;
                break;
            }
            Ok(outcome) => {
                // 部分失败：可用热键照常工作；重试等待外部组合键释放，
                // 每轮由注册层同步替换旧线程，末次结果记录。
                // 连续两轮失败集相同 = 非瞬态（如系统未释放 Win+V），
                // 不再空转第三轮
                if outcome.failed == last_failures {
                    break;
                }
                last_failures = outcome.failed;
                last_hard_error = false;
            }
            // 线程启动失败等硬错误：保留鼠标路径
            Err(error) if attempt < 2 => {
                tracing::warn!("注册全局快捷键失败（第 {} 次）：{error}", attempt + 1);
                last_hard_error = true;
                std::thread::sleep(std::time::Duration::from_millis(150));
                continue;
            }
            Err(error) => {
                tracing::error!("注册全局快捷键失败: {error}");
                last_hard_error = true;
            }
        }
        if attempt < 2 {
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    }
    if last_hard_error {
        last_failures = specs.iter().map(|(id, _)| (*id, 0)).collect();
    }
    // 自身冲突的跳过项不进 specs，注册循环覆盖不到，统一在出口并入
    if winv_self_conflict {
        last_failures.push((HOTKEY_ID_WINV, HOTKEY_ERROR_WINV_SELF_CONFLICT));
    }
    app.state.set_hotkey_failures(last_failures);
}

/// L2 无头 UI 测试总入口：Slint 平台绑定首个初始化线程且 winit 事件
/// 循环是进程级单例，各窗口契约必须在本函数（同一线程）内串行多段
/// 执行（docs/testing.md）
#[cfg(test)]
#[test]
fn l2_headless_ui_contracts() {
    desktop_test_guard::assert_allowed("L2 l2_headless_ui_contracts");
    // 搜索换词和命名上屏都使用系统剪贴板，由串行入口统一持有会话直到收尾。
    let _daily_instance_slot = single_instance::reserve_clipboard_test_session()
        .expect("无法确认日常实例是否运行，禁止开始 L2 桌面测试")
        .expect("日常 FloatPaste 或另一桌面测试正在运行，请在专用 Windows 会话中运行 L2");
    settings_page_tests::run();
    settings::copy_contract_tests::run();
    search::scroll_reset_tests::run();
    search::page_append_tests::run();
    search::height_ratchet_tests::run();
    search::filter_scroll_tests::run();
    search::refresh_after_editor_tests::run();
    // 同进程重复场景，核对临时库和跨段异步状态不会复用上次结果。
    search::refresh_after_editor_tests::run();
    search::action_menu_tests::run();
    tray_menu::headless_contract_tests::run();
    win32_ext::repaint_contract_tests::run();
    picker::reveal_contract_tests::run();
    picker::action_sheet_tests::run();
    tooltip::headless_contract_tests::run();
    settings::privacy_contract_tests::run();
}

#[cfg(test)]
fn ui_snapshot_dir() -> std::path::PathBuf {
    std::env::var_os("FLOATPASTE_UI_SNAPSHOT_DIR").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.artifacts/snapshot"),
        std::path::PathBuf::from,
    )
}

#[cfg(test)]
mod settings_page_tests {
    //! 设置窗分页导航（magpie 式：点击侧边项切页）+ 自管滚动
    //! （弃 Flickable，编辑窗同款方案，docs/editor-window.md）的行为契约：
    //! 滚轮事件即时驱动 content-y，触底 clamp；切页复位滚动。
    //! 单测试函数串行：winit 事件循环全局单例，多测试并行实例化会
    //! 抢建失败（"EventLoop can't be recreated"）

    use floatpaste_core::domain::settings::UserSetting;
    use slint::ComponentHandle;

    /// 由 l2_headless_ui_contracts 单线程串行调用（不再挂 #[test]，
    /// 独立跑会与其他 UI 测试抢 Slint 平台线程绑定）
    pub(crate) fn run() {
        let win = crate::SettingsWindow::new().expect("实例化设置窗失败");
        // set_size 同步驱动布局求解（winit 的实际 resize 走事件循环，等不到），
        // 未布局时元素几何为 0，滚轮命中落空
        win.window().set_size(slint::LogicalSize::new(920.0, 760.0));

        // ── 滚轮即时性与 clamp（快捷键页：内容最高的页面）──
        // 会话键行是页面主体（8 行），未注入模型时该卡为空、整页不足一屏，
        // 滚轮无从产生偏移——先按真实开窗路径水合行模型
        win.set_session_key_rows(slint::ModelRc::new(slint::VecModel::from(
            crate::settings::session_key_rows(&UserSetting::default()),
        )));
        win.set_active_section(crate::settings::section::SHORTCUTS);
        let window = win.window();
        let pos = slint::LogicalPosition::new(500.0, 400.0);
        let scroll = |dy: f32| {
            window.dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                position: pos,
                delta_x: 0.0,
                delta_y: dy,
            });
        };
        scroll(-180.0);
        assert_eq!(
            win.get_scroll_y(),
            -180.0,
            "一格滚轮应即时滚动 180 逻辑像素（无动画追赶）"
        );

        // 超大滚动量应 clamp 到当前页内容底部，不越界
        scroll(-1_000_000.0);
        let max = (win.get_content_height() - win.get_view_height()).max(0.0);
        assert_eq!(win.get_scroll_y(), -max, "触底应 clamp 到 -最大滚动量");
        assert!(max > 180.0, "快捷键页内容应高于一屏（否则滚动测试无意义）");

        // 回滚到顶：向上滚超大值应 clamp 回 0
        scroll(1_000_000.0);
        assert_eq!(win.get_scroll_y(), 0.0, "回顶应 clamp 到 0");

        use slint::platform::{PointerEventButton, WindowEvent};
        let click = |x, y| {
            let position = slint::LogicalPosition::new(x, y);
            window.dispatch_event(WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            });
            window.dispatch_event(WindowEvent::PointerReleased {
                position,
                button: PointerEventButton::Left,
            });
        };

        // 滚动槽在设置窗口右边距 20px 的内侧，正好对准 895px。
        let track_x = 895.0;
        click(track_x, 700.0);
        assert!(win.get_scroll_y() < 0.0, "点击轨道应滚动内容");
        scroll(1_000_000.0);
        let thumb_top = slint::LogicalPosition::new(track_x, 110.0);
        window.dispatch_event(WindowEvent::PointerPressed {
            position: thumb_top,
            button: PointerEventButton::Left,
        });
        let drag_to = |y| {
            window.dispatch_event(WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(track_x, y),
            });
        };
        drag_to(130.0);
        let first = win.get_scroll_y();
        assert!(-max < first && first < 0.0, "轻拖拇指应部分滚动");
        drag_to(718.0);
        assert_eq!(win.get_scroll_y(), -max, "连续下拖应停在底部");
        drag_to(thumb_top.y);
        assert_eq!(win.get_scroll_y(), 0.0, "同一次拖动返回锚点应回顶");
        window.dispatch_event(WindowEvent::PointerReleased {
            position: thumb_top,
            button: PointerEventButton::Left,
        });
        scroll(-180.0);
        assert_eq!(win.get_scroll_y(), -180.0, "拖动收尾后滚轮应继续生效");

        // ── 侧边导航点击切页并复位滚动 ──
        // 导航项几何：标题栏 32 + 头部 41 + 侧栏内边距 10 起、行高 30
        // 间距 2；第 5 项（隐私与数据，idx=4）中心 x=90, y=73+10+4*32+15=226
        win.set_scroll_y(-max);
        click(90.0, 226.0);
        assert_eq!(
            win.get_active_section(),
            crate::settings::section::PRIVACY,
            "点击侧边第 5 项应切到隐私与数据页"
        );
        assert_eq!(win.get_scroll_y(), 0.0, "切页应复位该页滚动");
        assert!(
            win.get_content_height() <= win.get_view_height(),
            "隐私与数据页内容应在一屏内（整页呈现，无需滚动）"
        );
        // 外观页四行一卡，同样整页呈现；切到它核对更短页面的
        // 「内容不超视口即无滚动条」性质
        click(90.0, 73.0 + 10.0 + 2.0 * 32.0 + 15.0);
        assert_eq!(
            win.get_active_section(),
            crate::settings::section::APPEARANCE,
            "点击侧边第 3 项应切到外观页"
        );
        assert!(
            win.get_content_height() <= win.get_view_height(),
            "外观页内容应在一屏内（整页呈现，无需滚动）"
        );
    }
}
