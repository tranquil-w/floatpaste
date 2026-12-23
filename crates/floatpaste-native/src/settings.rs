//! 设置窗口：打开/水合/800ms 防抖自动保存/运行时联动（热键重注册、自启动
//! 同步、主题应用）+ 标签管理。
//!
//! 数据流对齐旧壳 SettingsShell.tsx：任何字段编辑 → 800ms 防抖 →
//! core.update_settings → 应用运行时副作用（SettingsService::
//! apply_runtime_side_effects 的原生等价：sync_registered_shortcuts +
//! StartupService::sync_from_settings + SETTINGS_CHANGED 主题联动；托盘
//! 菜单文案为右键现建，无需推送刷新）。快捷键冲突时拦截保存并在头部
//! 提示「修改暂未保存」；Esc 关窗前 flush 未落盘修改；X 关闭仅隐藏
//! （防抖定时器仍在，随后台落盘，对齐旧壳 prevent_close+hide）。
//! 侧边导航为 magpie 式分页：页面切换纯 UI 态（active-section），
//! Slint 侧点击直接改页并复位滚动，Rust 不参与。

use std::cell::RefCell;
use std::sync::Mutex;
use std::time::Duration;

use slint::{ComponentHandle, Model, VecModel};
use tracing::{info, warn};

use floatpaste_core::domain::clip_item::{
    PasteMode, TagInfo, FILE_PASTE_MODES, IMAGE_PASTE_MODES, PLAIN_TEXT_PASTE_MODES,
    RICH_TEXT_PASTE_MODES,
};
use floatpaste_core::domain::error::AppError;
use floatpaste_core::domain::settings::{
    normalize_shortcut_for_compare, LogLevel, PasteTrigger, PickerPositionMode,
    SecondaryPasteDefaults, SessionKeys, ThemeMode, UserSetting, WindowMaterial,
};
use floatpaste_core::launch_mode;
use floatpaste_core::platform::windows::active_app::ActiveAppResolver;
use floatpaste_core::platform::windows::elevated_task;
use floatpaste_core::platform::windows::elevation;
use floatpaste_core::platform::windows::picker_position::{
    current_cursor_point, work_area_from_point, ScreenRect,
};
use floatpaste_core::platform::windows::session_keyboard::parse_session_combo;
use floatpaste_core::platform::windows::startup;
use floatpaste_core::platform::windows::window_control;
use floatpaste_core::services::tag_service::TagService;
use floatpaste_core::theme;
use floatpaste_core::theme::ResolvedTheme;

use crate::app::App;
use crate::overlay;
use crate::theme_bridge::hex_color;
use crate::{theme_bridge, win32_ext, winv_takeover};
use crate::{AccentSwatch, PresetCard, SessionKeyRow, SettingsWindow, TagRowData};
use std::sync::atomic::Ordering;

const SAVE_DEBOUNCE: Duration = Duration::from_millis(800);
const NOTICE_TIMEOUT: Duration = Duration::from_millis(1800);
const LOG_LEVELS: [LogLevel; 5] = [
    LogLevel::Error,
    LogLevel::Warn,
    LogLevel::Info,
    LogLevel::Debug,
    LogLevel::Trace,
];
/// 项目主页（设置窗「关于」区打开）
const PROJECT_PAGE_URL: &str = "https://github.com/tranquil-w/floatpaste";

/// 会话键行定义（序号 = SessionKeys 字段序号，顺序即界面行序）
const SESSION_KEY_DEFS: [(&str, &str); 9] = [
    ("上屏", "把选中条目粘贴到目标应用。"),
    (
        "执行默认次级动作",
        "按条目类别执行「速贴与上屏 → 默认次级动作」中配置的动作。",
    ),
    ("编辑内容", "打开编辑窗口，修改文本或管理标签。"),
    ("收藏 / 取消收藏", "切换选中条目的收藏状态。"),
    ("关闭 / 取消", "收起速贴面板或搜索窗口。"),
    ("向上选择", "选中上一条，按住可连续选择。"),
    ("向下选择", "选中下一条，按住可连续选择。"),
    ("删除条目", "删除速贴或搜索窗口中的选中条目，再按一次确认。"),
    (
        "更多操作 / 更多动作",
        "打开当前选中条目的更多操作或更多动作菜单。",
    ),
];

const STATUS_IDLE: i32 = 0;
const STATUS_SAVING: i32 = 1;
const STATUS_SAVED: i32 = 2;
const STATUS_ERROR: i32 = 3;
const STATUS_BLOCKED: i32 = 4;

/// 设置页序号：与 `ui/settings.slint` 的导航数组顺序、页面 `if` 条件与
/// `NavIcon.kind` 一一对应。界面与测试只引用这里的名字，重排页面时改一处。
/// 生产路径目前只落到首屏（QUICK_PASTE），其余页由测试与快照按名引用，
/// 故非测试构建允许未使用——不要据此删除常量，它们是页序的唯一来源
pub(crate) mod section {
    #![allow(dead_code)]

    /// 速贴与上屏（速贴显示/容量 + 上屏触发与默认次级动作）
    pub(crate) const QUICK_PASTE: i32 = 0;
    /// 快捷键（全局热键 + 会话键 + 数字直达）
    pub(crate) const SHORTCUTS: i32 = 1;
    /// 外观（明暗、主题预设、强调色、材质）
    pub(crate) const APPEARANCE: i32 = 2;
    /// 系统（启动与管理员权限）
    pub(crate) const SYSTEM: i32 = 3;
    /// 隐私与数据（采集控制、保留与回收、危险操作）
    pub(crate) const PRIVACY: i32 = 4;
    /// 标签（内容管理，非偏好项）
    pub(crate) const TAGS: i32 = 5;
    /// 关于（非偏好项）
    pub(crate) const ABOUT: i32 = 6;
}

thread_local! {
    // stop() 保留可重启回调；取消或到期必须连同回调持有的 App 一起释放。
    static PAUSE_TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    /// 800ms 防抖保存定时器（单实例，重编辑重置）
    static SAVE_TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    /// 录制非法提示的 1800ms 自动清除定时器
    static NOTICE_TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    /// 最近一次服务端设置：与本地草稿比对判定脏（对齐 lastServerSettingsRef）
    static SAVED: RefCell<Option<UserSetting>> = const { RefCell::new(None) };
    /// explorer 重启后延迟补注册 Win+V 的单发定时器（广播早于系统
    /// 释放热键完成，等一站再注册）
    static EXPLORER_RESYNC_TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
}

pub fn wire(app: &App) {
    let Some(win) = app.settings.upgrade() else {
        return;
    };

    // ── 快捷键字段 ──
    // 录制期间反注册全部全局热键：RegisterHotKey 吞掉命中组合并触发
    // 自家动作（Win+V 弹速贴、旧唤起组合开面板），随后弹窗抢走焦点
    // 把录制取消——录制框必须先拿到原始按键（含想把主快捷键录成
    // Win+V 的接管场景）
    {
        let app_cb = app.clone();
        win.on_any_recording_changed(move |recording| {
            if recording {
                floatpaste_core::platform::windows::hotkey::stop_hotkeys();
            } else {
                crate::sync_global_hotkeys(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_shortcut_edited(move |value| {
            let Some(win) = app_cb.settings.upgrade() else {
                return;
            };
            match normalize_captured(&value) {
                Captured::Value(v) => {
                    win.set_shortcut(v.clone().into());
                    set_parts(&win, false, &v);
                    win.set_shortcut_notice_text("".into());
                    schedule_save(&app_cb);
                }
                Captured::Invalid => {
                    win.set_shortcut_notice_text(
                        "请至少配合 Ctrl、Alt 或 Win 修饰键，避免影响正常打字".into(),
                    );
                    start_notice_timer(&app_cb, false);
                }
                Captured::Cancel => {}
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_shortcut_cancelled(move || {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_shortcut_notice_text("".into());
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_search_shortcut_edited(move |value| {
            let Some(win) = app_cb.settings.upgrade() else {
                return;
            };
            match normalize_captured(&value) {
                Captured::Value(v) => {
                    win.set_search_shortcut(v.clone().into());
                    set_parts(&win, true, &v);
                    win.set_search_notice_text("".into());
                    schedule_save(&app_cb);
                }
                Captured::Invalid => {
                    win.set_search_notice_text(
                        "请至少配合 Ctrl、Alt 或 Win 修饰键，避免影响正常打字".into(),
                    );
                    start_notice_timer(&app_cb, true);
                }
                Captured::Cancel => {}
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_search_shortcut_cancelled(move || {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_search_notice_text("".into());
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_search_shortcut_enabled_toggled(move |enabled| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_search_shortcut_enabled(enabled);
                schedule_save(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_picker_digit_toggled(move |enabled| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_picker_digit_enabled(enabled);
                schedule_save(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_winv_toggled(move |checked| {
            let Some(win) = app_cb.settings.upgrade() else {
                return;
            };
            // 切换只弹确认对话框，不落任何状态：ToggleRow 的 checked
            // 单向绑定 winv-enabled，Rust 不写则开关视觉保持旧值——
            // 取消即无痕回弹，开关状态与实际生效状态始终一致
            if checked {
                win.set_winv_dialog_title("启用 Win+V 唤起速贴？".into());
                win.set_winv_dialog_body(
                    "Win+V 将打开速贴，同时停用系统剪贴板历史。启用时会重启资源管理器，任务栏与桌面会短暂消失并自动恢复。"
                        .into(),
                );
            } else {
                win.set_winv_dialog_title("恢复系统 Win+V？".into());
                win.set_winv_dialog_body(
                    "Win+V 将恢复打开系统剪贴板历史。恢复时会重启资源管理器，任务栏与桌面会短暂消失并自动恢复。"
                        .into(),
                );
            }
            win.set_winv_dialog_open(true);
        });
    }
    {
        let app_cb = app.clone();
        win.on_winv_dialog_restart(move || {
            let Some(win) = app_cb.settings.upgrade() else {
                return;
            };
            win.set_winv_dialog_open(false);
            // 弹窗打开期间 winv-enabled 保持旧值，取反即本次意图
            let enable = !win.get_winv_enabled();
            win.set_winv_enabled(enable);
            // 注册表写/清（ADR-0001：重启 Explorer 生效，可逆），随后
            // 保存并重注册（apply_side_effects 统一联动）、刷新主/搜索
            // 行的注册失败提示，最后重启 Explorer 完成生效/恢复
            let result = if enable {
                winv_takeover::enable_in_registry()
            } else {
                winv_takeover::disable_in_registry()
            };
            if let Err(ref error) = result {
                warn!("Win+V 接管注册表写入失败: {error}");
            }
            perform_save(&app_cb);
            let failures = app_cb.state.hotkey_failures();
            refresh_hotkey_status_hints(&win, &failures);
            if enable {
                info!("用户确认重启资源管理器（Win+V 接管生效）");
            } else {
                info!("用户确认重启资源管理器（恢复系统 Win+V）");
            }
            winv_takeover::restart_explorer();
        });
    }
    {
        let app_cb = app.clone();
        win.on_winv_dialog_cancel(move || {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_winv_dialog_open(false);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_session_key_captured(move |action, value| {
            let Some(win) = app_cb.settings.upgrade() else {
                return;
            };
            let action = action.max(0) as usize;
            if action >= SESSION_KEY_DEFS.len() {
                return;
            }
            match normalize_session_captured(&value) {
                Some(combo) => {
                    // 数字 1-9 直达保留：数字开关开启时拒绝裸数字键位
                    if win.get_picker_digit_enabled() && is_bare_digit(&combo) {
                        update_session_row(
                            &win,
                            action,
                            None,
                            Some("数字 1-9 保留给直达上屏：可先关闭「数字键 1-9 直达」，或改用带修饰键的组合。"),
                        );
                        return;
                    }
                    update_session_row(&win, action, Some(&combo), Some(""));
                    schedule_save(&app_cb);
                }
                None => {
                    update_session_row(&win, action, None, Some("无法识别的键位，请重新录制。"));
                }
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_session_key_cancelled(move |action| {
            if let Some(win) = app_cb.settings.upgrade() {
                update_session_row(&win, action.max(0) as usize, None, Some(""));
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_paste_trigger_selected(move |mode| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_paste_trigger(mode);
                schedule_save(&app_cb);
            }
        });
    }

    // ── 默认次级动作（下拉选项序号与类别目录对应）──
    {
        let app_cb = app.clone();
        win.on_secondary_plain_selected(move |index| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_secondary_plain(index);
                schedule_save(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_secondary_link_selected(move |index| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_secondary_link(index);
                schedule_save(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_secondary_path_selected(move |index| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_secondary_path(index);
                schedule_save(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_secondary_rich_selected(move |index| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_secondary_rich(index);
                schedule_save(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_secondary_image_selected(move |index| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_secondary_image(index);
                schedule_save(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_secondary_file_selected(move |index| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_secondary_file(index);
                schedule_save(&app_cb);
            }
        });
    }

    // ── 数字字段：edited 实时防抖保存（值经 current_draft 钳制兜底，
    // 不依赖失焦——点击普通控件不转移 Slint 焦点）；回车/失焦提交时
    // 才把文本规范化为钳制值 ──
    {
        let app_cb = app.clone();
        win.on_history_limit_edited(move |_| schedule_save(&app_cb));
    }
    {
        let app_cb = app.clone();
        win.on_history_retention_edited(move |_| schedule_save(&app_cb));
        let app_cb = app.clone();
        win.on_history_retention_committed(move |text| {
            if let Some(win) = app_cb.settings.upgrade() {
                commit_number_text(
                    &win,
                    &app_cb,
                    &text,
                    0,
                    3650,
                    0,
                    SettingsWindow::set_history_retention_text,
                );
            }
        });
        let app_cb = app.clone();
        win.on_clear_history_requested(move || request_clear_history(&app_cb));
        let app_cb = app.clone();
        win.on_clear_history_confirmed(move || clear_history(&app_cb));
        let app_cb = app.clone();
        win.on_cleanup_products_requested(move || request_cleanup_products(&app_cb));
        let app_cb = app.clone();
        win.on_cleanup_products_confirmed(move || confirm_cleanup_products(&app_cb));
    }
    {
        let app_cb = app.clone();
        win.on_picker_limit_edited(move |_| schedule_save(&app_cb));
    }
    {
        let app_cb = app.clone();
        win.on_picker_card_height_edited(move |_| schedule_save(&app_cb));
    }
    {
        let app_cb = app.clone();
        win.on_picker_header_hint_toggled(move |checked| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_picker_header_hint_visible(checked);
                schedule_save(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_history_limit_committed(move |text| {
            if let Some(win) = app_cb.settings.upgrade() {
                commit_number_text(
                    &win,
                    &app_cb,
                    &text,
                    100,
                    10_000,
                    1_000,
                    SettingsWindow::set_history_limit_text,
                );
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_picker_limit_committed(move |text| {
            if let Some(win) = app_cb.settings.upgrade() {
                commit_number_text(
                    &win,
                    &app_cb,
                    &text,
                    9,
                    1_000,
                    50,
                    SettingsWindow::set_picker_limit_text,
                );
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_picker_card_height_committed(move |text| {
            if let Some(win) = app_cb.settings.upgrade() {
                commit_number_text(
                    &win,
                    &app_cb,
                    &text,
                    80,
                    160,
                    104,
                    SettingsWindow::set_picker_card_height_text,
                );
            }
        });
    }

    {
        let app_cb = app.clone();
        win.on_log_level_selected(move |level| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_log_level(level);
                schedule_save(&app_cb);
            }
        });
    }

    // ── 外观 ──
    {
        let app_cb = app.clone();
        win.on_theme_mode_selected(move |mode| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_theme_mode(mode);
                schedule_save(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_window_material_selected(move |material| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_window_material(material);
                schedule_save(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_preset_selected(move |index| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_theme_preset(index);
                schedule_save(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_accent_selected(move |accent| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_theme_accent_id(accent);
                schedule_save(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_position_mode_selected(move |mode| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_position_mode(mode);
                schedule_save(&app_cb);
            }
        });
    }

    // ── 行为 ──
    // 自启相关开关只更新 UI 状态并入保存流；任务计划同步在保存后的
    // spawn_autostart_sync 统一执行（失败异步回滚开关并提示）
    {
        let app_cb = app.clone();
        win.on_launch_on_startup_toggled(move |checked| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_launch_on_startup(checked);
                // 关闭自启动时强制关闭静默启动（对齐旧版 onChange）
                if !checked {
                    win.set_silent_on_startup(false);
                }
                schedule_save(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_always_run_elevated_toggled(move |checked| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_always_run_elevated(checked);
                win.set_elevated_status_text("".into());
                schedule_save(&app_cb);
            }
        });
    }
    {
        // 以管理员身份重启：经 UAC 重入自身（--elevated-relaunch，新实例
        // 等旧实例释放单实例互斥量后接管）。确认成功即退出当前进程，
        // main 收尾统一停钩子与监听；失败在状态行提示
        let app_cb = app.clone();
        win.on_restart_as_admin(move || {
            if let Err(error) = elevation::relaunch_elevated(launch_mode::ELEVATED_RELAUNCH_ARG) {
                warn!("提权重启失败: {error}");
                if let Some(win) = app_cb.settings.upgrade() {
                    win.set_elevated_status_text("以管理员身份重启失败，请稍后重试".into());
                }
                return;
            }
            info!("管理员重启获准，请求事件循环退出");
            app_cb.state.core.begin_quit();
            let _ = slint::quit_event_loop();
        });
    }
    {
        let app_cb = app.clone();
        win.on_silent_on_startup_toggled(move |checked| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_silent_on_startup(checked);
                schedule_save(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_restore_clipboard_toggled(move |checked| {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_restore_clipboard(checked);
                schedule_save(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_skip_text_file_naming_toggled(move |checked| {
            if let Err(error) = set_skip_text_file_naming(&app_cb, checked) {
                warn!("保存跳过命名设置失败：{error}");
                crate::tray::notify_failure("保存跳过命名设置失败，请重试。");
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_pause_for_minutes(move |minutes| {
            if matches!(minutes, 5 | 30 | 60) {
                let until = now_seconds() + minutes as u64 * 60;
                save_monitoring_pause(&app_cb, true, Some(until));
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_pause_monitoring_toggled(move |checked| {
            set_monitoring_paused(&app_cb, checked);
        });
    }
    {
        let app_cb = app.clone();
        win.on_excluded_apps_edited(move |_text| {
            schedule_save(&app_cb);
        });
    }

    // ── 保存状态 ──
    {
        let app_cb = app.clone();
        win.on_save_retry(move || {
            perform_save(&app_cb);
        });
    }
    {
        let app_cb = app.clone();
        win.on_save_error_dismiss(move || {
            if let Some(win) = app_cb.settings.upgrade() {
                win.set_save_banner_visible(false);
                win.set_status_kind(STATUS_IDLE);
            }
        });
    }

    // ── 关闭：Esc flush 后停屏；X 仅停屏 ──
    {
        let app_cb = app.clone();
        win.on_request_close(move || {
            flush_pending_save(&app_cb);
            park_settings_window(&app_cb);
        });
    }
    {
        let app_cb = app.clone();
        win.window().on_close_requested(move || {
            // Alt+F4/任务栏「关闭窗口」等 WM_CLOSE 路径同样停屏：默认
            // HideWindow 会销毁 winit 窗口，settings_hwnd 随之失效。防抖
            // 中的修改由仍存活的定时器随后落盘
            park_settings_window(&app_cb);
            slint::CloseRequestResponse::KeepWindowShown
        });
    }
    // ── 自绘标题栏：拖拽手势与窗控 ──
    {
        let app_cb = app.clone();
        win.on_drag_started(move || {
            let hwnd = app_cb.state.settings_hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                window_control::begin_window_gesture(hwnd, window_control::GestureMode::Move, 0, 0);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_drag_moved(move || {
            let hwnd = app_cb.state.settings_hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                window_control::update_window_gesture(hwnd);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_drag_finished(move || {
            let hwnd = app_cb.state.settings_hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                window_control::end_window_gesture(hwnd);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_minimize_requested(move || {
            let hwnd = app_cb.state.settings_hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                let _ = window_control::minimize_window(hwnd);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_max_toggle_requested(move || {
            let hwnd = app_cb.state.settings_hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                let _ = window_control::toggle_maximize_window(hwnd);
                // 切换后回写最大化态，标题栏随之切换还原图标
                if let Some(win) = app_cb.settings.upgrade() {
                    win.set_is_maximized(window_control::is_window_maximized(hwnd));
                }
            }
        });
    }

    // ── 关于 ──
    // 版本是编译期常量，wire 时注入一次即可
    win.set_app_version(env!("CARGO_PKG_VERSION").into());
    win.on_open_project_page(|| {
        if let Err(error) =
            floatpaste_core::platform::windows::shell_open::open_url(PROJECT_PAGE_URL)
        {
            tracing::warn!("打开项目主页失败：{error}");
            crate::tray::notify_failure("打开项目主页失败，请稍后重试");
        }
    });

    // ── 导航与滚动 ──
    // 分页切换是纯 UI 态：Slint 侧点击直接改 active-section 并复位
    // 滚动，无需 Rust 接线
    // ── 标签管理 ──
    {
        let app_cb = app.clone();
        win.on_tag_rename_start(move |index| {
            if let Some(win) = app_cb.settings.upgrade() {
                set_tag_row_state(&win, index as usize, 1);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_tag_rename_draft(move |index, text| {
            if let Some(win) = app_cb.settings.upgrade() {
                update_tag_conflict(&win, index as usize, &text);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_tag_rename_commit(move |index, text| {
            commit_tag_rename(&app_cb, index as usize, &text);
        });
    }
    {
        let app_cb = app.clone();
        win.on_tag_rename_cancel(move || {
            if let Some(win) = app_cb.settings.upgrade() {
                reset_tag_rows(&win);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_tag_delete_request(move |index| {
            if let Some(win) = app_cb.settings.upgrade() {
                set_tag_row_state(&win, index as usize, 2);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_tag_delete_confirm(move |index| {
            let Some(win) = app_cb.settings.upgrade() else {
                return;
            };
            let Some(name) = tag_names(&win).get(index.max(0) as usize).cloned() else {
                return;
            };
            match TagService::delete_tag(&app_cb.state.core, &name) {
                Ok(()) => reload_tags(&app_cb, &win),
                Err(error) => {
                    warn!("删除标签失败: {error}");
                    win.set_tag_error_text("删除标签失败，请重试".into());
                }
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_tag_inspect(move |index| {
            let Some(win) = app_cb.settings.upgrade() else {
                return;
            };
            let Some(name) = tag_names(&win).get(index.max(0) as usize).cloned() else {
                return;
            };
            // 设置窗保持打开；搜索会话目标即设置窗，关闭时前台自然归还
            crate::search::open_with_tags(&app_cb, vec![name]);
        });
    }
    {
        let app_cb = app.clone();
        win.on_tag_delete_cancel(move || {
            if let Some(win) = app_cb.settings.upgrade() {
                reset_tag_rows(&win);
            }
        });
    }
}

/* ───────────────── 打开 / 关闭 / 水合 ───────────────── */

fn resolve_open_bounds(area: ScreenRect, scale: f32) -> (i32, i32, i32, i32) {
    let margin = (24.0 * scale).round() as i32;
    let max_w = (area.width() - margin).max(1).min(area.width().max(1));
    let max_h = (area.height() - margin).max(1).min(area.height().max(1));
    let width_px = ((920.0 * scale).round() as i32).clamp(1, max_w);
    let height_px = ((760.0 * scale).round() as i32).clamp(1, max_h);
    let origin = floatpaste_core::services::picker_position_service::center_in_work_area(
        area, width_px, height_px,
    );
    (origin.x, origin.y, width_px, height_px)
}

/// 打开设置窗口（托盘「打开设置」与窗口 X 的唯一入口语义）。
/// 速贴活跃时先收起（会话快捷键是全局的，不先解除会劫持设置窗口键盘，
/// 对齐旧壳 WindowCoordinator::open_settings）。
pub fn open(app: &App) {
    // 互斥收口：托盘菜单开着时先收（本函数也是菜单「打开设置」项的落点）
    crate::tray_menu::close(app);
    if app.state.is_picker_active() {
        crate::picker::hide(app, true);
    }
    let Some(win) = app.settings.upgrade() else {
        warn!("设置窗口尚未就绪，无法打开");
        return;
    };
    let hwnd = app.state.settings_hwnd.load(Ordering::SeqCst);
    if hwnd == 0 {
        warn!("设置窗口 HWND 尚未就绪，无法打开");
        return;
    }

    hydrate(app, &win);
    // 尺寸走 Win32 直接设物理像素：停屏窗口的 Slint set_size 异步落地，
    // 回读尺寸会错位（首开底部出屏即此因）；尺寸用已知逻辑值 × 缩放
    // 换算，不回读窗口
    let Ok((cursor, area)) = current_cursor_point()
        .and_then(|cursor| work_area_from_point(cursor).map(|area| (cursor, area)))
    else {
        warn!("设置窗口无可用上屏位置，保持停屏");
        return;
    };
    let scale = win32_ext::monitor_dpi_at_point(cursor.x, cursor.y)
        .map(|dpi| dpi as f32 / 96.0)
        .unwrap_or_else(|| win.window().scale_factor());
    let (x, y, width_px, height_px) = resolve_open_bounds(area, scale);
    window_control::set_window_size_no_activate(hwnd, width_px, height_px);
    info!("打开设置窗口");

    // 上屏序列（对齐编辑窗）：SW_SHOW → 重挂材质 → 暖帧 → 移动上屏 →
    // 抢前台。按钮生灭由真实可见性驱动（样式从创建起不变，任务栏在
    // 首次可见的瞬间完成分类，见 silent_assemble_content）；显示发生在
    // 屏外，暖帧与全量重绘渲染出完整内容后再移动上屏，首帧不闪透明，
    // 抢前台激活发生在最终位置
    win32_ext::set_window_visible(hwnd, true);
    win.set_material_active(overlay::apply_material(app, hwnd));
    win32_ext::warm_surface(hwnd);
    win32_ext::force_full_repaint(&win);
    win.window()
        .set_position(slint::PhysicalPosition::new(x, y));
    // 设置窗口需要真实前台（输入框键盘输入），绕前台锁获取
    if !ActiveAppResolver::force_foreground_window(hwnd) {
        warn!("设置窗口获取前台失败");
    }
    overlay::schedule_caption_strip(hwnd);
    // 窗口级键盘（Esc 关窗）挂在 root-scope capture 上，开窗先聚焦
    win.invoke_focus_root_scope();
}

/// 设置窗停屏：真隐藏（任务栏按钮与 Alt+Tab 随可见性消失）+ 平移屏外。
/// 不走 Slint hide——SLINT_DESTROY_WINDOW_ON_HIDE 下 hide 即销毁 winit
/// 窗口，下次打开重建是首开无材质、透明首帧等问题的根源；Win32 隐藏
/// 对 Slint 不可见，Slint 端保持「已显示」，表面与缓冲存活
fn park_settings_window(app: &App) {
    crate::dock::resume(app);
    let hwnd = app.state.settings_hwnd.load(Ordering::SeqCst);
    win32_ext::set_window_visible(hwnd, false);
    if let Some(win) = app.settings.upgrade() {
        // 录制中关窗：复位录制态，any-recording 联动恢复全局热键，
        // 停屏后快捷键不停在反注册状态（false→false 赋值不触发联动）
        win.set_main_recording(false);
        win.set_search_recording(false);
        win.set_session_recorder_id(0);
        win.window()
            .set_position(slint::PhysicalPosition::new(-32000, -32000));
    }
}

/// 把当前持久化设置水合进界面（对齐旧版 applyServerSettings：
/// 外部变更——托盘切换监听等——总是覆盖本地草稿）
fn hydrate(app: &App, win: &SettingsWindow) {
    win.set_tag_action_active(false);
    let settings = app.state.current_settings();
    SAVED.with(|slot| *slot.borrow_mut() = Some(settings.clone()));

    win.set_shortcut(settings.shortcut.clone().into());
    set_parts(win, false, &settings.shortcut);
    win.set_search_shortcut(settings.search_shortcut.clone().into());
    set_parts(win, true, &settings.search_shortcut);
    win.set_search_shortcut_enabled(settings.search_shortcut_enabled);
    win.set_search_notice_text("".into());
    win.set_shortcut_notice_text("".into());
    win.set_search_shortcut_hint("".into());
    win.set_picker_digit_enabled(settings.picker_digit_shortcuts_enabled);
    win.set_session_key_rows(slint::ModelRc::new(VecModel::from(session_key_rows(
        &settings,
    ))));
    win.set_session_recorder_id(0);
    win.set_winv_enabled(settings.takeover_winv);
    win.set_winv_dialog_open(false);
    // 全局快捷键注册状态（启动或保存路径的失败记录在此呈现给用户）
    let failures = app.state.hotkey_failures();
    refresh_hotkey_status_hints(win, &failures);
    win.set_history_limit_text(settings.history_limit.to_string().into());
    win.set_history_retention_text(settings.history_retention_days.to_string().into());
    win.set_deleted_retention_text(settings.deleted_retention_days.to_string().into());
    if !win.get_clear_history_busy() {
        win.set_clear_history_dialog_open(false);
    }
    if !win.get_cleanup_busy() {
        win.set_cleanup_dialog_open(false);
    }
    win.set_picker_limit_text(settings.picker_record_limit.to_string().into());
    win.set_picker_card_height_text(settings.picker_card_height.to_string().into());
    win.set_picker_header_hint_visible(settings.picker_header_hint_visible);
    win.set_position_mode(match settings.picker_position_mode {
        PickerPositionMode::Mouse => 0,
        PickerPositionMode::LastPosition => 1,
        PickerPositionMode::Caret => 2,
    });
    win.set_paste_trigger(match settings.paste_trigger {
        PasteTrigger::Click => 0,
        PasteTrigger::DoubleClick => 1,
    });
    win.set_secondary_plain(paste_mode_index(
        PLAIN_TEXT_PASTE_MODES,
        settings.secondary_paste.plain_text,
        0,
    ));
    win.set_secondary_link(i32::from(
        settings.secondary_paste.link == Some(PasteMode::OpenInBrowser),
    ));
    win.set_secondary_path(i32::from(
        settings.secondary_paste.path == Some(PasteMode::RevealInFolder),
    ));
    win.set_secondary_rich(paste_mode_index(
        RICH_TEXT_PASTE_MODES,
        settings.secondary_paste.rich_text,
        1,
    ));
    win.set_secondary_image(paste_mode_index(
        IMAGE_PASTE_MODES,
        settings.secondary_paste.image,
        1,
    ));
    win.set_secondary_file(paste_mode_index(
        FILE_PASTE_MODES,
        settings.secondary_paste.file,
        1,
    ));
    win.set_theme_mode(match settings.theme_mode {
        ThemeMode::System => 0,
        ThemeMode::Light => 1,
        ThemeMode::Dark => 2,
    });
    win.set_window_material(match settings.window_material {
        WindowMaterial::None => 0,
        WindowMaterial::Mica => 1,
        WindowMaterial::Acrylic => 2,
    });
    win.set_theme_preset(
        theme::THEME_PRESET_IDS
            .iter()
            .position(|id| *id == settings.theme_preset)
            .unwrap_or(0) as i32,
    );
    win.set_theme_accent_id(settings.theme_accent.clone().into());
    win.set_launch_on_startup(settings.launch_on_startup);
    win.set_silent_on_startup(settings.silent_on_startup);
    win.set_log_level(
        LOG_LEVELS
            .iter()
            .position(|level| *level == settings.log_level)
            .expect("日志级别须有对应的设置选项") as i32,
    );
    win.set_always_run_elevated(settings.always_run_elevated);
    win.set_process_elevated(elevation::is_current_process_elevated());
    win.set_elevated_status_text("".into());
    win.set_restore_clipboard(settings.restore_clipboard_after_paste);
    win.set_skip_text_file_naming(settings.skip_text_file_naming);
    win.set_pause_monitoring(settings.pause_monitoring);
    win.set_pause_remaining(remaining_minutes(settings.pause_until_unix));
    win.set_excluded_apps_text(settings.excluded_apps.join("\n").into());

    win.set_status_kind(STATUS_IDLE);
    win.set_status_reasons("".into());
    win.set_save_banner_visible(false);
    win.set_active_section(section::QUICK_PASTE);
    win.set_scroll_y(0.0);

    let resolved = theme::resolve_theme(settings.theme_mode.clone(), theme::system_prefers_dark());
    rebuild_preview_models(win, &settings, resolved);
    reload_tags(app, win);
}

mod autostart;
mod draft;
mod privacy;
mod runtime;
mod tags;

use draft::*;
use privacy::*;
use runtime::*;
use tags::*;

pub use autostart::spawn_autostart_sync;
pub(crate) use draft::{parts_vec, session_key_rows, set_skip_text_file_naming};
pub(crate) use privacy::{
    resume_pause_timer, run_cleanup_products_for_test, set_monitoring_paused,
};
pub use runtime::on_explorer_restarted;
pub(crate) use runtime::on_system_theme_changed;

#[cfg(test)]
pub(crate) mod copy_contract_tests;
#[cfg(test)]
pub(crate) mod privacy_contract_tests;
