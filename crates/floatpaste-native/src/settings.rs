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

/* ───────────────── 草稿与保存 ───────────────── */

/// 类别目录 → 下拉选项序号；模式不在目录（异常残留）时回退默认序号
fn paste_mode_index(catalog: &[PasteMode], mode: PasteMode, default_index: i32) -> i32 {
    catalog
        .iter()
        .position(|candidate| *candidate == mode)
        .map_or(default_index, |index| index as i32)
}

/// 下拉选项序号 → 类别目录模式；越界（异常残留）时回退类别内置默认
fn paste_mode_at(catalog: &[PasteMode], index: i32, fallback: PasteMode) -> PasteMode {
    catalog
        .get(index.max(0) as usize)
        .copied()
        .unwrap_or(fallback)
}

/// 从界面属性收集当前草稿（字段语义对齐旧版 toSettingsPayload）
fn current_draft(win: &SettingsWindow) -> UserSetting {
    let launch_on_startup = win.get_launch_on_startup();
    let always_run_elevated = win.get_always_run_elevated();
    let history = clamp_number_text(&win.get_history_limit_text(), 100, 10_000, 1_000)
        .parse::<u32>()
        .unwrap_or(1_000);
    let picker_limit = clamp_number_text(&win.get_picker_limit_text(), 9, 1_000, 50)
        .parse::<u32>()
        .unwrap_or(50);
    let picker_card_height = clamp_number_text(&win.get_picker_card_height_text(), 80, 160, 104)
        .parse::<u32>()
        .unwrap_or(104);
    UserSetting {
        shortcut: win.get_shortcut().to_string(),
        launch_on_startup,
        log_level: LOG_LEVELS
            .get(win.get_log_level() as usize)
            .copied()
            .unwrap_or_default(),
        // 关闭自启动时静默启动强制为 false（对齐 toSettingsPayload）
        silent_on_startup: if launch_on_startup {
            win.get_silent_on_startup()
        } else {
            false
        },
        always_run_elevated,
        history_limit: history,
        history_retention_days: clamp_number_text(&win.get_history_retention_text(), 0, 3650, 0)
            .parse()
            .unwrap_or(0),
        deleted_retention_days: clamp_number_text(&win.get_deleted_retention_text(), 0, 365, 30)
            .parse()
            .unwrap_or(30),
        picker_record_limit: picker_limit,
        picker_card_height,
        picker_header_hint_visible: win.get_picker_header_hint_visible(),
        picker_position_mode: match win.get_position_mode() {
            1 => PickerPositionMode::LastPosition,
            2 => PickerPositionMode::Caret,
            _ => PickerPositionMode::Mouse,
        },
        paste_trigger: match win.get_paste_trigger() {
            1 => PasteTrigger::DoubleClick,
            _ => PasteTrigger::Click,
        },
        secondary_paste: SecondaryPasteDefaults {
            plain_text: paste_mode_at(
                PLAIN_TEXT_PASTE_MODES,
                win.get_secondary_plain(),
                PasteMode::Original,
            ),
            link: (win.get_secondary_link() == 1).then_some(PasteMode::OpenInBrowser),
            path: (win.get_secondary_path() == 1).then_some(PasteMode::RevealInFolder),
            rich_text: paste_mode_at(
                RICH_TEXT_PASTE_MODES,
                win.get_secondary_rich(),
                PasteMode::PlainText,
            ),
            image: paste_mode_at(
                IMAGE_PASTE_MODES,
                win.get_secondary_image(),
                PasteMode::PathText,
            ),
            file: paste_mode_at(
                FILE_PASTE_MODES,
                win.get_secondary_file(),
                PasteMode::PathText,
            ),
        },
        excluded_apps: win
            .get_excluded_apps_text()
            .to_string()
            .split('\n')
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect(),
        restore_clipboard_after_paste: win.get_restore_clipboard(),
        skip_text_file_naming: win.get_skip_text_file_naming(),
        pause_monitoring: win.get_pause_monitoring(),
        pause_until_unix: SAVED.with(|slot| {
            slot.borrow()
                .as_ref()
                .and_then(|saved| saved.pause_until_unix)
        }),
        theme_mode: match win.get_theme_mode() {
            1 => ThemeMode::Light,
            2 => ThemeMode::Dark,
            _ => ThemeMode::System,
        },
        window_material: match win.get_window_material() {
            0 => WindowMaterial::None,
            1 => WindowMaterial::Mica,
            _ => WindowMaterial::Acrylic,
        },
        search_shortcut: win.get_search_shortcut().to_string(),
        search_shortcut_enabled: win.get_search_shortcut_enabled(),
        picker_digit_shortcuts_enabled: win.get_picker_digit_enabled(),
        takeover_winv: win.get_winv_enabled(),
        session_keys: session_keys_from_rows(win),
        theme_preset: theme::THEME_PRESET_IDS
            .get(win.get_theme_preset().max(0) as usize)
            .map(|id| id.to_string())
            .unwrap_or_else(|| "default".to_string()),
        theme_accent: win.get_theme_accent_id().to_string(),
        ..UserSetting::default()
    }
}

/// 快捷键冲突（对齐旧版 shortcutConflict：搜索键启用且与主键相同）
fn shortcut_conflict(win: &SettingsWindow) -> bool {
    win.get_search_shortcut_enabled()
        && !win.get_shortcut().trim().is_empty()
        && normalize_shortcut_for_compare(&win.get_shortcut())
            == normalize_shortcut_for_compare(&win.get_search_shortcut())
}

/// 会话键冲突：行间键位重复，或与全局快捷键相同。返回首个冲突的提示
/// 文案（无冲突为 None）。归一口径与全局冲突一致（忽略大小写与修饰键
/// 顺序）
fn session_conflict_reason(win: &SettingsWindow) -> Option<String> {
    let keys = session_keys_from_rows(win);
    let entries: Vec<(&str, String)> = SESSION_KEY_DEFS
        .iter()
        .enumerate()
        .map(|(action, (title, _))| (*title, normalize_shortcut_for_compare(keys.field(action))))
        .collect();

    for i in 0..entries.len() {
        for j in (i + 1)..entries.len() {
            if !entries[i].1.is_empty() && entries[i].1 == entries[j].1 {
                return Some(format!(
                    "「{}」与「{}」键位相同。",
                    entries[i].0, entries[j].0
                ));
            }
        }
    }
    let main = normalize_shortcut_for_compare(&win.get_shortcut());
    let search_enabled = win.get_search_shortcut_enabled();
    let search = normalize_shortcut_for_compare(&win.get_search_shortcut());
    for (title, normalized) in &entries {
        if !main.is_empty() && *normalized == main {
            return Some(format!("「{title}」与速贴唤起快捷键相同。"));
        }
        if search_enabled && !search.is_empty() && *normalized == search {
            return Some(format!("「{title}」与搜索窗口快捷键相同。"));
        }
    }
    None
}

/// 会话键行模型（按当前设置构建，打开设置窗口时整体水合）
pub(crate) fn session_key_rows(settings: &UserSetting) -> Vec<SessionKeyRow> {
    SESSION_KEY_DEFS
        .iter()
        .enumerate()
        .map(|(action, (title, description))| {
            let value = settings.session_keys.field(action);
            SessionKeyRow {
                action: action as i32,
                title: (*title).into(),
                description: (*description).into(),
                value: value.into(),
                parts: slint::ModelRc::new(VecModel::from(parts_vec(value))),
                notice: "".into(),
            }
        })
        .collect()
}

/// 界面行 → SessionKeys（保存草稿回读）
fn session_keys_from_rows(win: &SettingsWindow) -> SessionKeys {
    let mut keys = SessionKeys::default();
    let model = win.get_session_key_rows();
    for index in 0..model.row_count() {
        if let Some(row) = model.row_data(index) {
            keys.set_field(row.action.max(0) as usize, row.value.to_string());
        }
    }
    keys
}

/// 更新会话键行：value 传 None 表示只改提示（录制取消/拒绝时保留原值）
fn update_session_row(
    win: &SettingsWindow,
    action: usize,
    value: Option<&str>,
    notice: Option<&str>,
) {
    let model = win.get_session_key_rows();
    if action >= model.row_count() {
        return;
    }
    if let Some(mut row) = model.row_data(action) {
        if let Some(value) = value {
            row.value = value.into();
            row.parts = slint::ModelRc::new(VecModel::from(parts_vec(value)));
        }
        if let Some(notice) = notice {
            row.notice = notice.into();
        }
        model.set_row_data(action, row);
    }
}

/// 编辑后重置防抖定时器；冲突时拦截保存并置头部提示
fn schedule_save(app: &App) {
    let Some(win) = app.settings.upgrade() else {
        return;
    };
    stop_save_timer();
    if shortcut_conflict(&win) {
        win.set_status_kind(STATUS_BLOCKED);
        win.set_status_reasons("快捷键冲突".into());
        win.set_search_shortcut_hint("与「打开速贴」快捷键相同，请换一组；修改尚未保存。".into());
        return;
    }
    if let Some(reason) = session_conflict_reason(&win) {
        win.set_status_kind(STATUS_BLOCKED);
        win.set_status_reasons(reason.into());
        return;
    }
    win.set_search_shortcut_hint("".into());
    let app_cb = app.clone();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::SingleShot, SAVE_DEBOUNCE, move || {
        perform_save(&app_cb)
    });
    SAVE_TIMER.with(|slot| *slot.borrow_mut() = Some(timer));
}

pub(crate) fn set_skip_text_file_naming(app: &App, checked: bool) -> Result<(), AppError> {
    let mut settings = app.core().current_settings()?;
    settings.skip_text_file_naming = checked;
    let saved = app.core().update_settings(settings)?;
    if let Some(win) = app.settings.upgrade() {
        win.set_skip_text_file_naming(saved.skip_text_file_naming);
    }
    SAVED.with(|slot| {
        if let Some(settings) = slot.borrow_mut().as_mut() {
            settings.skip_text_file_naming = saved.skip_text_file_naming;
        }
    });
    crate::picker::refresh_copy(app);
    crate::search::refresh_copy(app);
    Ok(())
}

fn stop_save_timer() {
    SAVE_TIMER.with(|slot| *slot.borrow_mut() = None);
}

/// 暂停必须立即生效，并且不被其他草稿中的快捷键冲突阻塞。
pub(crate) fn set_monitoring_paused(app: &App, paused: bool) {
    save_monitoring_pause(app, paused, None);
}

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn remaining_minutes(until: Option<u64>) -> i32 {
    until
        .map(|end| {
            end.saturating_sub(now_seconds())
                .div_ceil(60)
                .min(i32::MAX as u64) as i32
        })
        .unwrap_or(0)
}

/// 启动时和定时器唤醒时复核持久化截止时间。休眠、重启不延长暂停。
pub(crate) fn resume_pause_timer(app: &App) {
    PAUSE_TIMER.with(|slot| *slot.borrow_mut() = None);
    let settings = app.state.current_settings();
    let Some(until) = settings
        .pause_until_unix
        .filter(|_| settings.pause_monitoring)
    else {
        return;
    };
    let remaining = until.saturating_sub(now_seconds());
    if remaining == 0 {
        save_monitoring_pause(app, false, None);
        return;
    }
    if let Some(win) = app.settings.upgrade() {
        win.set_pause_remaining(remaining_minutes(Some(until)));
    }
    let app = app.clone();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::SingleShot,
        Duration::from_secs(remaining.min(30)),
        move || resume_pause_timer(&app),
    );
    PAUSE_TIMER.with(|slot| *slot.borrow_mut() = Some(timer));
}

fn save_monitoring_pause(app: &App, paused: bool, until: Option<u64>) {
    let result = app.core().current_settings().and_then(|mut settings| {
        settings.pause_monitoring = paused;
        settings.pause_until_unix = until;
        app.core().update_settings(settings)
    });
    match result {
        Ok(saved) => {
            if let Some(win) = app.settings.upgrade() {
                win.set_pause_monitoring(saved.pause_monitoring);
                win.set_pause_remaining(remaining_minutes(saved.pause_until_unix));
            }
            SAVED.with(|slot| {
                if let Some(settings) = slot.borrow_mut().as_mut() {
                    settings.pause_monitoring = saved.pause_monitoring;
                    settings.pause_until_unix = saved.pause_until_unix;
                }
            });
            crate::picker::refresh_copy(app);
            crate::search::refresh_copy(app);
            crate::tray::update_monitoring_state(saved.pause_monitoring);
            crate::tray_menu::refresh_monitoring(app, &saved);
            resume_pause_timer(app);
            info!(
                pause_monitoring = saved.pause_monitoring,
                "监听状态已立即保存"
            );
        }
        Err(error) => {
            warn!(error = %error, "切换监听失败");
            if let Some(win) = app.settings.upgrade() {
                let current = app.state.current_settings();
                win.set_pause_monitoring(current.pause_monitoring);
                win.set_pause_remaining(remaining_minutes(current.pause_until_unix));
                win.set_privacy_notice("切换监听失败，请重试。".into());
            }
            crate::tray::notify_failure("切换监听失败，请重试。");
        }
    }
}

fn request_clear_history(app: &App) {
    if let Some(win) = app.settings.upgrade() {
        if crate::editor::editor_is_active(app) {
            win.set_privacy_notice("请先保存或放弃编辑并关闭编辑窗口，再清除历史。".into());
            return;
        }
        if !win.get_clear_history_busy() {
            win.set_clear_history_dialog_open(true);
        }
    }
}

fn clear_history(app: &App) {
    let Some(win) = app.settings.upgrade() else {
        return;
    };
    if !win.get_clear_history_dialog_open()
        || win.get_clear_history_busy()
        || crate::editor::editor_is_active(app)
    {
        return;
    }
    win.set_clear_history_busy(true);
    let app = app.clone();
    std::thread::spawn(move || {
        let generation = app.core().privacy_generation();
        let result =
            floatpaste_core::services::clip_service::ClipService::clear_history(app.core());
        let _ = slint::invoke_from_event_loop(move || {
            if app.core().privacy_generation() != generation {
                crate::picker::discard_history_view(&app);
                crate::search::discard_history_view(&app);
                crate::editor::discard_history_view(&app);
                crate::text_file::close(false);
                crate::undo_delete::clear(&app);
                crate::thumbnails::clear();
                crate::tooltip::discard_history_view(&app);
            }
            let Some(win) = app.settings.upgrade() else {
                return;
            };
            win.set_clear_history_busy(false);
            win.set_clear_history_dialog_open(false);
            match result {
                Ok(result) => {
                    let mut message =
                        "历史已清除，设置、系统剪贴板及用户源文件已保留。".to_string();
                    if result.pending_images > 0 {
                        message.push_str(&format!(
                            "仍有 {} 个应用图片待重试清理。",
                            result.pending_images
                        ));
                    }
                    if result.pending_text_files > 0 {
                        message.push_str(&format!(
                            "仍有 {} 组文本附件待清理，可重试清除历史。",
                            result.pending_text_files
                        ));
                    }
                    if !result.storage_compacted {
                        message.push_str("数据库压缩未完成；不影响历史移除。 ");
                    }
                    win.set_privacy_notice(message.into());
                }
                Err(error) => {
                    warn!(error = %error, "清除历史未全部完成");
                    win.set_privacy_notice("清除未全部完成，请重试；图片清理任务会保留。".into());
                }
            }
            reload_tags(&app, &win);
        });
    });
}

fn request_cleanup_products(app: &App) {
    let Some(win) = app.settings.upgrade() else {
        return;
    };
    if crate::editor::editor_is_active(app) {
        win.set_privacy_notice("请先保存或放弃编辑并关闭编辑窗口，再清理运行产物。".into());
        return;
    }
    if win.get_clear_history_busy() {
        win.set_privacy_notice("正在清除历史，请等清除完成后再清理运行产物。".into());
        return;
    }
    if win.get_cleanup_busy() {
        return;
    }
    match crate::system::cleanup_targets() {
        Ok(targets) => {
            win.set_cleanup_targets_text(format_cleanup_targets(&targets).into());
            win.set_cleanup_dialog_open(true);
        }
        Err(error) => {
            warn!(error = %error, "解析运行产物位置失败");
            win.set_privacy_notice("无法解析运行产物位置，请重试。".into());
        }
    }
}

fn confirm_cleanup_products(app: &App) {
    let Some(win) = app.settings.upgrade() else {
        return;
    };
    if !win.get_cleanup_dialog_open()
        || win.get_cleanup_busy()
        || crate::editor::editor_is_active(app)
    {
        return;
    }
    win.set_cleanup_busy(true);
    match start_cleanup() {
        Ok(()) => {
            info!("清理运行产物已确认，退出当前实例交由清理辅助进程接管");
            // 走托盘退出相同的收尾：main 在事件循环退出后停监听、停热键
            app.state.core.begin_quit();
            let _ = slint::quit_event_loop();
        }
        Err(error) => {
            warn!(error = %error, "启动清理辅助进程失败");
            win.set_cleanup_busy(false);
            win.set_cleanup_dialog_open(false);
            win.set_privacy_notice("未能启动清理，本实例未退出，请重试。".into());
        }
    }
}

/// 构建清理计划并启动脱离的辅助进程；本实例随后退出，由辅助进程等待
/// 互斥量释放后删除产物目录并重启主程序。
fn start_cleanup() -> Result<(), AppError> {
    use floatpaste_core::launch_mode;
    use floatpaste_core::services::runtime_cleanup::{self, CleanupPlan};

    let targets = crate::system::cleanup_targets()?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| AppError::Message(error.to_string()))?
        .as_millis();
    let temp = std::env::temp_dir();
    let plan_path = temp.join(format!(
        "floatpaste-cleanup-plan-{}-{stamp}.json",
        std::process::id()
    ));
    let report_path = temp.join(format!(
        "floatpaste-cleanup-report-{}-{stamp}.json",
        std::process::id()
    ));
    let plan = CleanupPlan {
        targets,
        report_path,
    };
    runtime_cleanup::write_plan(&plan_path, &plan)?;
    let executable = std::env::current_exe()?;
    let spawn_result = std::process::Command::new(executable)
        .arg(launch_mode::CLEANUP_RUN_ARG)
        .arg(&plan_path)
        .arg(std::process::id().to_string())
        .spawn();
    if let Err(error) = spawn_result {
        // 本实例留在运行中：不留孤儿计划文件，报告错误回弹 UI
        let _ = std::fs::remove_file(&plan_path);
        return Err(AppError::from(error));
    }
    info!(plan = %plan_path.display(), "清理辅助进程已启动");
    Ok(())
}

/// 确认框正文：逐行列出实际将删除的位置与内容说明
fn format_cleanup_targets(
    targets: &[floatpaste_core::services::runtime_cleanup::CleanupTarget],
) -> String {
    targets
        .iter()
        .map(|target| {
            let note = match target.kind {
                floatpaste_core::services::runtime_cleanup::CleanupTargetKind::LegacyData => {
                    "（旧版本数据目录；不清理会在下次启动重新迁入）"
                }
                floatpaste_core::services::runtime_cleanup::CleanupTargetKind::FallbackLogs => {
                    "（主数据目录不可用时的日志回退位置）"
                }
                floatpaste_core::services::runtime_cleanup::CleanupTargetKind::Data => {
                    "（历史数据库、设置、图片、文本附件、日志）"
                }
            };
            format!("- {}{note}", target.path.display())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// E2E 驱动：合并请求与确认，走设置页同一条回调路径（确认框交互本身
/// 依赖真实点击，自动化经此入口覆盖后续全链路）
pub(crate) fn run_cleanup_products_for_test(app: &App) {
    request_cleanup_products(app);
    confirm_cleanup_products(app);
}

/// 立即保存当前草稿并应用运行时副作用（防抖回调 / 重试 / Esc flush 共用）
fn perform_save(app: &App) {
    let Some(win) = app.settings.upgrade() else {
        return;
    };
    stop_save_timer();
    if shortcut_conflict(&win) || session_conflict_reason(&win).is_some() {
        return;
    }
    let payload = current_draft(&win);
    win.set_status_kind(STATUS_SAVING);
    match app.state.core.update_settings(payload) {
        Ok(saved) => {
            SAVED.with(|slot| *slot.borrow_mut() = Some(saved));
            apply_side_effects(app);
            if let Some(win) = app.settings.upgrade() {
                win.set_status_kind(STATUS_SAVED);
                win.set_save_banner_visible(false);
            }
        }
        Err(error) => {
            warn!("保存设置失败: {error}");
            if let Some(win) = app.settings.upgrade() {
                win.set_status_kind(STATUS_ERROR);
                win.set_save_banner_visible(true);
            }
        }
    }
}

/// Esc 关窗前把防抖中未落盘的修改立即保存（对齐 flushPendingSave）
fn flush_pending_save(app: &App) {
    let Some(win) = app.settings.upgrade() else {
        return;
    };
    if shortcut_conflict(&win) || session_conflict_reason(&win).is_some() {
        return;
    }
    let payload = current_draft(&win);
    // JSON 序列化比较（UserSetting 未实现 PartialEq；与旧版
    // isSameSettings 的 JSON.stringify 口径一致）
    let saved_json = SAVED
        .with(|slot| slot.borrow().clone())
        .and_then(|saved| serde_json::to_string(&saved).ok());
    let payload_json = serde_json::to_string(&payload).ok();
    let unchanged = saved_json.is_some() && saved_json == payload_json;
    if unchanged {
        return;
    }
    perform_save(app);
}

/// 保存后的运行时联动（对齐旧壳 SettingsService::apply_runtime_side_effects；
/// 托盘「切换监听」等外部路径也复用）：
/// 热键重注册 + 自启动同步 + 主题 token 全窗重应用 + 预览模型刷新。
/// 托盘菜单文案右键现建，无需推送刷新。
pub fn apply_side_effects(app: &App) {
    let settings = app.state.current_settings();
    crate::tooltip::cancel(app);
    crate::search::refresh_copy(app);
    crate::picker::refresh_copy(app);
    crate::editor::refresh_copy(app);
    crate::tray::update_monitoring_state(settings.pause_monitoring);
    crate::sync_global_hotkeys(app);
    // 自启任务同步（后台线程，串行锁防并发重建；失败异步回滚开关）
    spawn_autostart_sync(app, true);
    let resolved = reapply_theme_and_material(app);
    if let Some(win) = app.settings.upgrade() {
        rebuild_preview_models(&win, &settings, resolved);
        // 保存路径可能改变快捷键（含 Win+V 接管），注册结果即时呈现
        let failures = app.state.hotkey_failures();
        refresh_hotkey_status_hints(&win, &failures);
    }
}

/// 主题（设置或系统明暗）变化后的全窗重应用：token 写入 + 补挂常驻
/// 设置/编辑窗的材质，并刷新「最近应用的系统明暗」快照（供
/// [`on_system_theme_changed`] 对通知去重）。主线程调用，设置保存路径
/// 与系统明暗监听共用。
fn reapply_theme_and_material(app: &App) -> theme::ResolvedTheme {
    let settings = app.state.current_settings();
    let system_dark = theme::system_prefers_dark();
    let resolved = theme::resolve_theme(settings.theme_mode.clone(), system_dark);
    let tokens = theme::derive_tokens(&settings.theme_preset, &settings.theme_accent, resolved);
    theme_bridge::reapply_theme(app, &tokens);
    // 明暗切换后可见窗的 DWM 材质按新明暗重挂：Mica/Acrylic 的 tint
    // 明暗跟随 DWMWA_USE_IMMERSIVE_DARK_MODE，仅换 token 不重挂会让
    // 可见窗残留旧明暗的材质底（浅色下透出深色 Mica，实测灰环）。
    // 停屏窗在各自 show 路径重挂，此处补挂常驻的设置/编辑/搜索窗
    // （改材质档位时对可见窗即时生效）
    if let Some(win) = app.settings.upgrade() {
        let hwnd = app.state.settings_hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            win.set_material_active(overlay::apply_material(app, hwnd));
        }
    }
    if let Some(win) = app.editor.upgrade() {
        let hwnd = app.state.editor_hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            win.set_material_active(overlay::apply_material(app, hwnd));
        }
    }
    if let Some(win) = app.search.upgrade() {
        let hwnd = app.state.search_hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            win.set_material_active(overlay::apply_material(app, hwnd));
        }
    }
    LAST_SYSTEM_DARK.with(|slot| *slot.borrow_mut() = Some(system_dark));
    resolved
}

// 最近一次主题应用时读到的系统明暗快照（与设置窗同主线程）：系统切
// 明暗时监听通知连发多轮，按快照去重，未变的翻转不重挂可见窗材质
thread_local! {
    static LAST_SYSTEM_DARK: std::cell::RefCell<Option<bool>> =
        const { std::cell::RefCell::new(None) };
}

/// 系统明暗变化通知抵达主线程（监听器见
/// `platform::windows::theme_change`）：仅在跟随系统模式下行动；
/// 设置窗可见时预览同步刷新
pub(crate) fn on_system_theme_changed(app: &App) {
    let settings = app.state.current_settings();
    if !matches!(settings.theme_mode, ThemeMode::System) {
        return;
    }
    let system_dark = theme::system_prefers_dark();
    if LAST_SYSTEM_DARK.with(|slot| *slot.borrow() == Some(system_dark)) {
        return;
    }
    let resolved = reapply_theme_and_material(app);
    if let Some(win) = app.settings.upgrade() {
        rebuild_preview_models(&win, &settings, resolved);
    }
}

/// explorer 已重启（托盘 TaskbarCreated 广播）：系统对 Win+V 的持有
/// 状态随之翻转——接管开启则延迟补注册；若重启引导对话框还开着则收起
pub fn on_explorer_restarted(app: &App) {
    if let Some(win) = app.settings.upgrade() {
        win.set_winv_dialog_open(false);
    }
    if !app.state.current_settings().takeover_winv {
        return;
    }
    // 广播早于系统释放热键完成，延迟一站再注册；定时器挂线程局部
    // 保活，重复广播只保留最后一枚
    let app_resync = app.clone();
    EXPLORER_RESYNC_TIMER.with(|slot| {
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(1500),
            move || apply_side_effects(&app_resync),
        );
        *slot.borrow_mut() = Some(timer);
    });
}

/// 全局快捷键注册失败的用户可见反馈（1409=组合被其他程序占用）。
/// 空串 = 该键位注册正常。Win+V 被系统占用时按接管开关状态给出指引。
fn refresh_hotkey_status_hints(win: &SettingsWindow, failures: &[(u32, u32)]) {
    let uses_winv = |text: &str| {
        floatpaste_core::platform::windows::hotkey::parse_hotkey(text)
            == floatpaste_core::platform::windows::hotkey::parse_hotkey("Win+V")
    };
    let text_for = |id: u32, text: &str| {
        failures
            .iter()
            .find(|(failed_id, _)| *failed_id == id)
            .map(|(_, code)| {
                if *code == crate::ERROR_HOTKEY_OCCUPIED && uses_winv(text) {
                    if win.get_winv_enabled() {
                        "Win+V 为系统保留组合，接管尚未生效：重启资源管理器后即可使用（见下方「Win+V 唤起速贴」）。".to_string()
                    } else {
                        "Win+V 为系统保留组合：需先开启下方「Win+V 唤起速贴」接管后方可使用。".to_string()
                    }
                } else if *code == crate::ERROR_HOTKEY_OCCUPIED {
                    "注册失败：组合键已被其他程序占用，请换一组组合。".to_string()
                } else {
                    "注册失败，请重试或换一组组合。".to_string()
                }
            })
            .unwrap_or_default()
    };
    win.set_main_hotkey_status(text_for(crate::HOTKEY_ID_MAIN, &win.get_shortcut()).into());
    win.set_search_hotkey_status(
        text_for(crate::HOTKEY_ID_SEARCH, &win.get_search_shortcut()).into(),
    );
}

/* ───────────────── 预览模型（主题预设卡 / 强调色） ───────────────── */

/// 重建主题预设卡与强调色色点模型：预览颜色用 core derive_tokens 按
/// 「该预设 + 当前强调色 + 当前明暗模式」派生，所见即所得（对齐
/// ThemePresetPicker 的 resolveSemanticTokens 用法）。
fn rebuild_preview_models(win: &SettingsWindow, settings: &UserSetting, resolved: ResolvedTheme) {
    let preset_index = theme::THEME_PRESET_IDS
        .iter()
        .position(|id| *id == settings.theme_preset)
        .unwrap_or(0);
    let preset_names = [
        ("默认", "简洁的中性灰配色。"),
        ("Catppuccin", "柔和低饱和的社区配色，亮暗为 Latte / Mocha。"),
        ("Tokyo Night", "蓝墨夜色风格，亮暗为 day / night。"),
    ];
    let cards: Vec<PresetCard> = theme::THEME_PRESET_IDS
        .iter()
        .enumerate()
        .map(|(index, id)| {
            let tokens = theme::derive_tokens(id, &settings.theme_accent, resolved);
            let (name, description) = preset_names.get(index).copied().unwrap_or((*id, ""));
            PresetCard {
                name: name.into(),
                description: description.into(),
                canvas_default: hex_color(&tokens.canvas_default),
                canvas_subtle: hex_color(&tokens.canvas_subtle),
                border_muted: hex_color(tokens.border_muted),
                fg_default: hex_color(&tokens.fg_default),
                fg_muted: hex_color(&tokens.fg_muted),
                accent_emphasis: hex_color(&tokens.accent_emphasis),
                fg_on_emphasis: hex_color(&tokens.fg_on_emphasis),
                selected: index == preset_index,
            }
        })
        .collect();
    win.set_preset_cards(slint::ModelRc::new(VecModel::from(cards)));

    // 强调色：跟随预设 + 8 档安全列表（旧版迁移保留的自定义 hex 显示为
    // 无选中态，点任一档即覆盖）
    let dark = matches!(resolved, ResolvedTheme::Dark);
    let mut swatches = vec![AccentSwatch {
        id: "default".into(),
        hex: hex_color(&theme::resolve_accent_hex(
            "default",
            &settings.theme_preset,
            resolved,
        )),
        selected: settings.theme_accent == "default",
    }];
    swatches.extend(theme::ACCENT_CHOICES.iter().map(|choice| AccentSwatch {
        id: choice.id.into(),
        hex: hex_color(if dark { choice.dark } else { choice.light }),
        selected: settings.theme_accent == choice.id,
    }));
    win.set_accent_swatches(slint::ModelRc::new(VecModel::from(swatches)));
}

/* ───────────────── 标签管理 ───────────────── */

fn tag_names(win: &SettingsWindow) -> Vec<String> {
    let model = win.get_tag_rows();
    (0..model.row_count())
        .filter_map(|index| model.row_data(index).map(|row| row.name.to_string()))
        .collect()
}

fn reload_tags(app: &App, win: &SettingsWindow) {
    win.set_tag_action_active(false);
    win.set_tag_error_text("".into());
    match app.state.core.repository.list_tags() {
        Ok(tags) => {
            let rows: Vec<TagRowData> = tags
                .into_iter()
                .map(|tag: TagInfo| TagRowData {
                    name: tag.name.clone().into(),
                    count_text: format!("{} 个条目", tag.item_count).into(),
                    count: tag.item_count as i32,
                    state: 0,
                    conflict: false,
                })
                .collect();
            win.set_tag_rows(slint::ModelRc::new(VecModel::from(rows)));
        }
        Err(error) => {
            warn!("加载标签失败: {error}");
            win.set_tag_error_text("标签加载失败，请重试".into());
        }
    }
}

fn set_tag_row_state(win: &SettingsWindow, index: usize, state: i32) {
    let model = win.get_tag_rows();
    if index >= model.row_count() {
        return;
    }
    if let Some(mut row) = model.row_data(index) {
        win.set_tag_action_active(matches!(state, 1 | 2));
        row.state = state;
        model.set_row_data(index, row);
    }
}

fn reset_tag_rows(win: &SettingsWindow) {
    win.set_tag_action_active(false);
    let model = win.get_tag_rows();
    for index in 0..model.row_count() {
        if let Some(mut row) = model.row_data(index) {
            if row.state != 0 {
                row.state = 0;
                model.set_row_data(index, row);
            }
        }
    }
    win.invoke_focus_root_scope();
}

/// 重命名草稿变化：与其他标签同名（忽略大小写）时提示将合并
/// （对齐旧版 renameConflict）
fn update_tag_conflict(win: &SettingsWindow, index: usize, text: &str) {
    let name = tag_names(win).get(index).cloned();
    let Some(name) = name else {
        return;
    };
    let trimmed = text.trim();
    let conflict = !trimmed.is_empty()
        && trimmed != name
        && tag_names(win)
            .iter()
            .any(|other| other != &name && other.to_lowercase() == trimmed.to_lowercase());
    let model = win.get_tag_rows();
    if index < model.row_count() {
        if let Some(mut row) = model.row_data(index) {
            row.conflict = conflict;
            model.set_row_data(index, row);
        }
    }
}

fn commit_tag_rename(app: &App, index: usize, text: &str) {
    let Some(win) = app.settings.upgrade() else {
        return;
    };
    let Some(name) = tag_names(&win).get(index).cloned() else {
        return;
    };
    let new_name = text.trim();
    // 空名或未变化直接退出编辑态（对齐旧版 commitRename 前置检查）
    if new_name.is_empty() || new_name == name {
        reset_tag_rows(&win);
        return;
    }
    match TagService::rename_tag(&app.state.core, &name, new_name) {
        Ok(()) => reload_tags(app, &win),
        Err(error) => {
            warn!("重命名标签失败: {error}");
            win.set_tag_error_text("重命名标签失败，请重试".into());
        }
    }
}

/* ───────────────── 工具 ───────────────── */

/// 录制结果归一化：单字母主键转大写（Slint 侧按下档字母原样上报）
enum Captured {
    Value(String),
    Invalid,
    Cancel,
}

/// 自启任务同步的串行锁：并发触发的同步在锁上排队，醒来后重读最新设置，
/// 一次同步即收敛到最新期望
static AUTOSTART_SYNC_LOCK: Mutex<()> = Mutex::new(());

/// 自启任务同步失败时回滚哪个开关：Launch=开机自启，Elevated=管理员启动
enum AutostartError {
    Launch(String),
    Elevated(String),
}

impl std::fmt::Display for AutostartError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Launch(message) | Self::Elevated(message) => formatter.write_str(message),
        }
    }
}

/// 在后台线程把自启任务同步到设置期望的状态（行为逻辑：
/// 任务计划是开机自启的唯一载体，「开机自启」决定任务有无、「以管理员
/// 权限启动」决定任务 RunLevel，两开关独立互不牵动）。失败时异步回滚
/// 对应开关并提示。`allow_prompt`：缺 HIGHEST 任务时是否允许经 UAC 弹窗
/// 补装（启动期传 false，只记录留待用户改动设置时同步）。
pub fn spawn_autostart_sync(app: &App, allow_prompt: bool) {
    let app_cb = app.clone();
    std::thread::spawn(move || {
        // E2E 隔离钩子：自启同步操作的是真实系统的 Run 键与任务计划，
        // 不随 APPDATA 重定向隔离，被测实例必须整体跳过
        if std::env::var("FLOATPASTE_SKIP_AUTOSTART_SYNC").as_deref() == Ok("1") {
            return;
        }
        let _guard = AUTOSTART_SYNC_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let settings = app_cb.state.current_settings();
        if let Err(error) = sync_autostart_task(&settings, allow_prompt) {
            warn!("自启任务同步失败: {error}");
            let app = app_cb.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(win) = app.settings.upgrade() else {
                    return;
                };
                match &error {
                    AutostartError::Launch(message) => {
                        warn!("开机自启设置失败: {message}");
                        win.set_launch_on_startup(false);
                        win.set_elevated_status_text("开机自启设置失败，请稍后重试".into());
                    }
                    AutostartError::Elevated(message) => {
                        warn!("管理员自启设置失败: {message}");
                        win.set_always_run_elevated(false);
                        win.set_elevated_status_text("设置失败，请稍后重试".into());
                    }
                }
                // 回滚后的期望再落盘，保存后的联动会按回滚值收敛任务状态
                schedule_save(&app);
            });
        }
    });
}

/// 按设置同步自启任务（调用方须在后台线程；UAC 重入在此阻塞等待）
fn sync_autostart_task(settings: &UserSetting, allow_prompt: bool) -> Result<(), AutostartError> {
    // Run 键自启已退役（载体统一为任务计划）：无条件清理存量条目
    let _ = startup::sync_run_entry(startup::RUN_ENTRY_NAME, None);

    let expected_arguments = if settings.silent_on_startup {
        "--silent".to_string()
    } else {
        String::new()
    };
    let snapshot =
        elevated_task::query().map_err(|error| AutostartError::Launch(error.to_string()))?;

    // 关自启 = 无任务（提权偏好保留，下次开启自启时按其生效）
    if !settings.launch_on_startup {
        if snapshot.present {
            elevated_task::uninstall()
                .map_err(|error| AutostartError::Launch(error.to_string()))?;
        }
        return Ok(());
    }
    // 普通自启 = LUA 任务；已是期望形态则不动（避免无谓重建）
    if !settings.always_run_elevated {
        if snapshot.present && !snapshot.highest && snapshot.arguments == expected_arguments {
            return Ok(());
        }
        return install_autostart_task(&expected_arguments, false)
            .map_err(|error| AutostartError::Launch(error.to_string()));
    }
    // 提权自启 = HIGHEST 任务
    if snapshot.present && snapshot.highest && snapshot.arguments == expected_arguments {
        return Ok(());
    }
    if elevation::is_current_process_elevated() {
        return install_autostart_task(&expected_arguments, true)
            .map_err(|error| AutostartError::Elevated(error.to_string()));
    }
    if !allow_prompt {
        info!("管理员自启任务待确认（需 UAC），跳过启动期同步");
        return Ok(());
    }
    let mut arguments = launch_mode::SETUP_ELEVATED_AUTOSTART_ARG.to_string();
    if !expected_arguments.is_empty() {
        arguments.push(' ');
        arguments.push_str(&expected_arguments);
    }
    let exe =
        std::env::current_exe().map_err(|error| AutostartError::Elevated(error.to_string()))?;
    let code = elevation::run_elevated_and_wait(&exe.to_string_lossy(), &arguments)
        .map_err(|error| AutostartError::Elevated(error.to_string()))?;
    if code != 0 {
        return Err(AutostartError::Elevated(format!(
            "任务计划操作未完成（退出码 {code}）"
        )));
    }
    Ok(())
}

fn install_autostart_task(arguments: &str, highest: bool) -> Result<(), AppError> {
    let exe = std::env::current_exe()?;
    elevated_task::install(&exe.to_string_lossy(), arguments, highest)
}

fn normalize_captured(value: &str) -> Captured {
    if let Some(main) = value.strip_prefix('!') {
        // 非法主键（缺修饰键）：仅产生提示，不改值
        let _ = main;
        return Captured::Invalid;
    }
    if value.is_empty() {
        return Captured::Cancel;
    }
    Captured::Value(uppercase_main_key(value))
}

/// 数字输入钳制：越界或非法值收敛到边界/回退值（对齐 toBoundedNumber）
fn clamp_number_text(text: &str, min: u32, max: u32, fallback: u32) -> String {
    let parsed: Option<f64> = text.trim().parse().ok();
    let value = match parsed {
        Some(value) if value.is_finite() => {
            (value.round() as f64).clamp(min as f64, max as f64) as u32
        }
        _ => fallback,
    };
    value.to_string()
}

/// 数字输入提交（回车/失焦）的规范化结果：文本与规范串不一致（空、
/// 越界、带空白或前导零）时返回钳制值供回写并保存，已是规范值则跳过
fn normalized_number(text: &str, min: u32, max: u32, fallback: u32) -> Option<String> {
    let clamped = clamp_number_text(text, min, max, fallback);
    (clamped != text).then_some(clamped)
}

/// 数字输入的提交收口：仅当文本需要规范化时回写并安排保存，
/// 未修改的失焦/回车不触发保存
fn commit_number_text(
    win: &SettingsWindow,
    app: &App,
    text: &str,
    min: u32,
    max: u32,
    fallback: u32,
    apply: fn(&SettingsWindow, slint::SharedString),
) {
    if let Some(clamped) = normalized_number(text, min, max, fallback) {
        apply(win, clamped.into());
        schedule_save(app);
    }
}

/// 录制结果归一化公共步：单字母主键转大写（Slint 侧按下档字母原样上报）
fn uppercase_main_key(value: &str) -> String {
    let mut parts: Vec<String> = value.split('+').map(str::to_string).collect();
    if let Some(last) = parts.last_mut() {
        let chars: Vec<char> = last.chars().collect();
        if chars.len() == 1 && chars[0].is_ascii_alphabetic() {
            *last = chars[0].to_ascii_uppercase().to_string();
        }
    }
    parts.join("+")
}

/// 会话键录制结果归一化：组合本身不可解析时返回 None（录制端正常不会
/// 产生），单字母主键转大写（与全局快捷键录制一致）
fn normalize_session_captured(value: &str) -> Option<String> {
    parse_session_combo(value)?;
    Some(uppercase_main_key(value))
}

/// 裸数字键位（无修饰键的 0-9）：数字直达开关开启时保留给 1-9 直达
fn is_bare_digit(combo: &str) -> bool {
    parse_session_combo(combo).is_some_and(|parsed| {
        !parsed.ctrl
            && !parsed.alt
            && !parsed.shift
            && !parsed.win
            && parsed.key.chars().all(|char| char.is_ascii_digit())
    })
}

/// 键位串 → 键帽展示拆分（"Ctrl+Enter" → ["Ctrl","Enter"]）
pub(crate) fn parts_vec(value: &str) -> Vec<slint::SharedString> {
    if value.is_empty() {
        Vec::new()
    } else {
        value.split('+').map(slint::SharedString::from).collect()
    }
}

fn set_parts(win: &SettingsWindow, search: bool, value: &str) {
    let parts = parts_vec(value);
    if search {
        win.set_search_shortcut_parts(slint::ModelRc::new(VecModel::from(parts)));
    } else {
        win.set_shortcut_parts(slint::ModelRc::new(VecModel::from(parts)));
    }
}

fn start_notice_timer(app: &App, search: bool) {
    let app_cb = app.clone();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::SingleShot, NOTICE_TIMEOUT, move || {
        if let Some(win) = app_cb.settings.upgrade() {
            if search {
                win.set_search_notice_text("".into());
            } else {
                win.set_shortcut_notice_text("".into());
            }
        }
    });
    NOTICE_TIMER.with(|slot| *slot.borrow_mut() = Some(timer));
}

#[cfg(test)]
pub(crate) mod copy_contract_tests {
    use super::*;

    #[test]
    fn open_bounds_center_and_fit_cursor_work_area() {
        for (left, top, w, h, scale, expected) in [
            (0, 0, 1920, 1080, 1.0, (500, 160, 920, 760)),
            (0, 0, 1920, 1008, 1.5, (270, 18, 1380, 972)),
            (0, 0, 1366, 728, 1.0, (223, 12, 920, 704)),
            (-1280, -100, 1280, 960, 1.5, (-1262, -82, 1244, 924)),
        ] {
            let area = ScreenRect {
                left,
                top,
                right: left + w,
                bottom: top + h,
            };
            let (x, y, width, height) = resolve_open_bounds(area, scale);
            assert_eq!((x, y, width, height), expected);
            assert!(x >= left && y >= top);
            assert!(x + width <= area.right && y + height <= area.bottom);
        }
    }

    pub(crate) fn run() {
        let win = SettingsWindow::new().expect("实例化设置窗失败");

        // 数字输入提交规范化（回车/失焦收口；编辑中间态不回写，
        // 多位数如 150 不再被逐键钳制成 80/160）
        assert_eq!(normalized_number("104", 80, 160, 104), None);
        for (text, expected) in [("1", "80"), ("999", "160"), ("", "104"), (" 150 ", "150")] {
            assert_eq!(
                normalized_number(text, 80, 160, 104).as_deref(),
                Some(expected)
            );
        }

        let failures = [(crate::HOTKEY_ID_MAIN, crate::ERROR_HOTKEY_OCCUPIED)];
        win.set_shortcut("Win+Q".into());
        refresh_hotkey_status_hints(&win, &failures);
        assert!(!win.get_main_hotkey_status().contains("Win+V"));
        assert!(win.get_main_hotkey_status().contains("占用"));

        win.set_shortcut("Win+V".into());
        refresh_hotkey_status_hints(&win, &failures);
        assert!(win.get_main_hotkey_status().contains("Win+V"));
        assert!(win.get_main_hotkey_status().contains("先开启"));
        win.set_winv_enabled(true);
        refresh_hotkey_status_hints(&win, &failures);
        assert!(win.get_main_hotkey_status().contains("重启资源管理器"));

        win.set_tag_rows(slint::ModelRc::new(VecModel::from(vec![
            crate::TagRowData {
                name: "Work".into(),
                ..Default::default()
            },
            crate::TagRowData {
                name: "Life".into(),
                ..Default::default()
            },
        ])));
        update_tag_conflict(&win, 0, "work");
        assert!(!win.get_tag_rows().row_data(0).unwrap().conflict);
        update_tag_conflict(&win, 0, "life");
        assert!(win.get_tag_rows().row_data(0).unwrap().conflict);

        win.window().set_size(slint::LogicalSize::new(880.0, 760.0));
        win.set_session_key_rows(slint::ModelRc::new(VecModel::from(session_key_rows(
            &UserSetting::default(),
        ))));
        win.set_history_retention_text("0".into());
        win.set_deleted_retention_text("30".into());
        let draft = current_draft(&win);
        assert_eq!(draft.history_retention_days, 0);
        assert_eq!(draft.deleted_retention_days, 30);
        win.set_history_retention_text("9999".into());
        win.set_deleted_retention_text("9999".into());
        assert_eq!(current_draft(&win).history_retention_days, 3650);
        assert_eq!(current_draft(&win).deleted_retention_days, 365);
        win.set_history_retention_text("0".into());
        win.set_deleted_retention_text("30".into());
        win.set_main_hotkey_status("".into());
        win.set_search_hotkey_status("".into());
        win.set_winv_enabled(false);
        // 快捷键页整体高度：分页后 content-height 即当前页内容高，
        // 错误提示换行撑高行卡应体现在页高上
        win.set_active_section(section::SHORTCUTS);
        let section_height = || {
            let _ = win.window().take_snapshot().unwrap();
            win.get_content_height()
        };
        let baseline = section_height();
        let occupied = "注册失败：组合键已被其他程序占用，请换一组组合。";
        win.set_main_hotkey_status(occupied.into());
        assert!(
            section_height() > baseline + 1.0,
            "速贴快捷键的多行错误提示应撑高行卡，不能向上溢出被裁切"
        );
        win.set_main_hotkey_status("".into());
        win.set_search_hotkey_status(occupied.into());
        assert!(
            section_height() > baseline + 1.0,
            "搜索快捷键的多行错误提示应撑高行卡"
        );
        win.set_search_hotkey_status("".into());
        update_session_row(&win, 0, None, Some(occupied));
        assert!(
            section_height() > baseline + 1.0,
            "会话快捷键的多行错误提示应撑高行卡"
        );
        update_session_row(&win, 0, None, Some(""));

        // 最窄窗口中通过指针打开实际选择框；方向键预选、Esc 取消、
        // Enter 确认，不绕过弹层分发。坐标对应「速贴与上屏」页默认
        // 次级动作卡的普通文本行（页首 → 该卡需滚动到视口内）。
        win.set_active_section(section::QUICK_PASTE);
        assert!(!win.get_secondary_expanded());
        let collapsed_height = section_height();
        win.set_secondary_expanded(true);
        assert!(section_height() > collapsed_height);
        win.set_scroll_y(-360.0);
        // 滚动后重解一次布局：指针命中的行位置以新偏移为准
        let _ = win.window().take_snapshot().unwrap();
        let weak = win.as_weak();
        win.on_secondary_plain_selected(move |index| {
            weak.unwrap().set_secondary_plain(index);
        });
        let closed = std::rc::Rc::new(std::cell::Cell::new(false));
        let closed_cb = closed.clone();
        win.on_request_close(move || closed_cb.set(true));
        let click = |x, y| {
            use slint::platform::{PointerEventButton, WindowEvent};
            let position = slint::LogicalPosition::new(x, y);
            win.window().dispatch_event(WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            });
            win.window().dispatch_event(WindowEvent::PointerReleased {
                position,
                button: PointerEventButton::Left,
            });
        };
        let send_key = |text: slint::SharedString| {
            win.window()
                .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
            win.window()
                .dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
        };
        // 坐标来源：880×760 窗口、本页滚到 -360 时，「普通文本」下拉框
        // 中心 (730, 263)；弹层第二项中心 (730, 339)（按快照量测）。上方
        // 「显示速贴顶栏提示」开关行（54px + 1px 分割线）已计入行位
        click(730.0, 263.0);
        send_key(slint::platform::Key::DownArrow.into());
        assert_eq!(win.get_secondary_plain(), 0, "预选不应保存");
        send_key(slint::platform::Key::Escape.into());
        assert_eq!(win.get_secondary_plain(), 0, "Esc 取消选择");
        assert!(!closed.get(), "弹层 Esc 不得关闭设置窗口");
        click(730.0, 263.0);
        send_key(slint::platform::Key::DownArrow.into());
        send_key(slint::platform::Key::Return.into());
        assert_eq!(win.get_secondary_plain(), 1, "确认应选择文本文件");
        win.set_secondary_plain(0);
        click(730.0, 263.0);
        click(730.0, 339.0);
        assert_eq!(win.get_secondary_plain(), 1, "指针选择第二项应保存");
        win.set_secondary_plain(0);
        click(730.0, 263.0);
        click(400.0, 350.0);
        assert_eq!(win.get_secondary_plain(), 0, "点击外部取消，不应保存");
        send_key(slint::platform::Key::Escape.into());
        assert!(closed.get(), "弹层关闭后 Esc 应恢复窗口级处理");

        win.set_active_section(section::TAGS);
        win.set_scroll_y(0.0);
        let weak = win.as_weak();
        win.on_tag_delete_cancel(move || reset_tag_rows(&weak.unwrap()));
        let weak = win.as_weak();
        win.on_tag_rename_cancel(move || reset_tag_rows(&weak.unwrap()));
        let row_state = || win.get_tag_rows().row_data(0).unwrap().state;
        set_tag_row_state(&win, 0, 2);
        section_height();
        // 首行右侧「取消」，标题换行时沿按钮列查找。
        for y in (145..215).step_by(8) {
            click(794.0, y as f32);
            if row_state() == 0 {
                break;
            }
        }
        assert_eq!(row_state(), 0, "删除确认的取消按钮应恢复常规行");
        assert!(!win.get_tag_action_active());
        section_height();
        for state in [1, 2] {
            closed.set(false);
            set_tag_row_state(&win, 0, state);
            section_height();
            assert!(win.get_tag_action_active());
            send_key(slint::platform::Key::Escape.into());
            assert_eq!(row_state(), 0);
            assert!(!closed.get(), "首次 Esc 只取消标签操作");
            send_key(slint::platform::Key::Escape.into());
            assert!(closed.get(), "再次 Esc 关闭设置");
        }

        closed.set(false);
        win.set_active_section(section::SHORTCUTS);
        section_height();
        let recording = std::rc::Rc::new(std::cell::Cell::new(false));
        let observed = recording.clone();
        win.on_any_recording_changed(move |active| observed.set(active));
        let captured = std::rc::Rc::new(RefCell::new(None));
        let observed = captured.clone();
        win.on_session_key_captured(move |action, value| {
            observed.replace(Some((action, value)));
        });
        // 从全局快捷键卡下沿向下找首个会话键，兼容不同字体行高。
        for y in (274..410).step_by(8) {
            click(730.0, y as f32);
            slint::platform::update_timers_and_animations();
            if win.get_session_recorder_id() > 0 {
                break;
            }
        }
        assert_eq!(win.get_session_recorder_id(), 1);
        assert!(recording.get());
        send_key(slint::platform::Key::Escape.into());
        assert_eq!(*captured.borrow(), Some((0, "Escape".into())));
        assert!(!closed.get(), "录制上屏键时 Esc 不应关闭设置");
        assert_eq!(win.get_session_key_rows().row_count(), 9);
        assert_eq!(
            win.get_session_key_rows().row_data(8).unwrap().value,
            "Ctrl+K"
        );

        // 破坏性弹窗默认聚焦「取消」，直接回车只取消不清除；Tab 切到确认再回车才触发。
        let confirmed = std::rc::Rc::new(std::cell::Cell::new(false));
        let observed = confirmed.clone();
        win.on_clear_history_confirmed(move || observed.set(true));
        win.set_active_section(section::PRIVACY);
        win.set_clear_history_dialog_open(true);
        section_height();
        send_key(slint::platform::Key::Return.into());
        assert!(!confirmed.get(), "清除历史弹窗直接回车不得触发确认");
        assert!(
            !win.get_clear_history_dialog_open(),
            "默认聚焦取消时回车应关闭弹窗"
        );
        win.set_clear_history_dialog_open(true);
        section_height();
        send_key(slint::platform::Key::Tab.into());
        send_key(slint::platform::Key::Return.into());
        assert!(confirmed.get(), "Tab 移到确认钮后回车应触发清除回调");
        win.set_clear_history_dialog_open(false);

        win.set_active_section(section::SYSTEM);
        win.set_scroll_y(0.0);
        let _ = win.window().take_snapshot().unwrap();
        let weak = win.as_weak();
        win.on_log_level_selected(move |index| weak.unwrap().set_log_level(index));
        // 用键盘展开高级系统设置，再进入日志级别下拉框。
        win.invoke_focus_root_scope();
        send_key(slint::platform::Key::Tab.into());
        send_key(slint::platform::Key::Return.into());
        send_key(slint::platform::Key::Tab.into());
        send_key(slint::platform::Key::Return.into());
        send_key(slint::platform::Key::UpArrow.into());
        send_key(slint::platform::Key::Return.into());
        assert_eq!(current_draft(&win).log_level, LogLevel::Info);
        win.set_log_level(3);

        if std::env::var_os("FLOATPASTE_UI_SNAPSHOTS").is_some() {
            let dir = crate::ui_snapshot_dir();
            std::fs::create_dir_all(&dir).unwrap();
            win.set_status_kind(STATUS_SAVED);
            // 分页快照：逐页存图（页顶 + 超页内容补底），深浅主题各一轮
            let save_snap = |file: String| {
                std::thread::sleep(Duration::from_millis(150));
                slint::platform::update_timers_and_animations();
                let pixels = win.window().take_snapshot().unwrap();
                image::save_buffer(
                    dir.join(file),
                    pixels.as_bytes(),
                    pixels.width(),
                    pixels.height(),
                    image::ColorType::Rgba8,
                )
                .unwrap();
            };
            // 直设 scroll-y 不经滚轮钳制，触底量按当前页内容高计算
            //（先 take_snapshot 迫使布局求解出最新页高）
            let scroll_bottom = || {
                let _ = win.window().take_snapshot().unwrap();
                -((win.get_content_height() - win.get_view_height()).max(0.0))
            };
            let scale = (win.window().scale_factor() * 100.0).round() as u32;
            for (name, resolved) in [
                ("light", ResolvedTheme::Light),
                ("dark", ResolvedTheme::Dark),
            ] {
                slint::platform::update_timers_and_animations();
                let tokens = theme::derive_tokens("default", "", resolved);
                theme_bridge::apply_theme(None, None, None, None, None, Some(&win), &tokens);
                win.set_session_key_rows(slint::ModelRc::new(VecModel::from(session_key_rows(
                    &UserSetting::default(),
                ))));
                // ── 速贴与上屏页（数字框给真实值，验证行排布而非空框）──
                win.set_history_limit_text("1000".into());
                win.set_picker_limit_text("50".into());
                win.set_picker_card_height_text("104".into());
                win.set_app_version(env!("CARGO_PKG_VERSION").into());
                win.set_active_section(section::QUICK_PASTE);
                win.set_scroll_y(0.0);
                let _ = win.window().take_snapshot().unwrap();
                save_snap(format!("settings-page-quick-paste-{name}-{scale}.png"));
                // ── 快捷键页：页顶错误提示 + 底部会话键 ──
                win.set_active_section(section::SHORTCUTS);
                win.set_scroll_y(0.0);
                win.set_main_hotkey_status(occupied.into());
                win.set_search_hotkey_status(occupied.into());
                win.set_shortcut_parts(slint::ModelRc::new(VecModel::from(parts_vec(
                    &UserSetting::default().shortcut,
                ))));
                win.set_search_shortcut_parts(slint::ModelRc::new(VecModel::from(parts_vec(
                    &UserSetting::default().search_shortcut,
                ))));
                update_session_row(&win, 0, None, Some(occupied));
                let _ = win.window().take_snapshot().unwrap();
                save_snap(format!("shortcut-errors-{name}-{scale}.png"));
                win.set_scroll_y(scroll_bottom());
                let _ = win.window().take_snapshot().unwrap();
                save_snap(format!("shortcut-errors-session-{name}-{scale}.png"));
                win.set_main_hotkey_status("".into());
                win.set_search_hotkey_status("".into());
                update_session_row(&win, 0, None, Some(""));
                // ── 外观页（预设卡与强调色按当前明暗主题派生）──
                rebuild_preview_models(&win, &UserSetting::default(), resolved);
                win.set_active_section(section::APPEARANCE);
                win.set_scroll_y(0.0);
                let _ = win.window().take_snapshot().unwrap();
                save_snap(format!("settings-page-appearance-{name}-{scale}.png"));
                // ── 系统页（启动与管理员权限）──
                win.set_active_section(section::SYSTEM);
                win.set_scroll_y(0.0);
                let _ = win.window().take_snapshot().unwrap();
                save_snap(format!("settings-page-system-{name}-{scale}.png"));
                // ── 速贴与上屏页默认次级动作：两组说明状态（最小窗口宽度）──
                win.window().set_size(slint::LogicalSize::new(880.0, 760.0));
                win.set_active_section(section::QUICK_PASTE);
                win.set_scroll_y(0.0);
                for (state, index, key) in
                    [("default", 1, "Shift+Enter"), ("files", 2, "Alt+Enter")]
                {
                    slint::platform::update_timers_and_animations();
                    win.set_secondary_plain(if state == "files" { 1 } else { 0 });
                    win.set_secondary_rich(if state == "files" { 2 } else { 1 });
                    win.set_secondary_link(if state == "files" { 1 } else { 0 });
                    win.set_secondary_path(if state == "files" { 1 } else { 0 });
                    win.set_secondary_image(index);
                    win.set_secondary_file(index);
                    update_session_row(&win, 1, Some(key), None);
                    // 让「默认次级动作」卡顶贴视口顶（页不足长时触底）
                    win.set_scroll_y(scroll_bottom().max(-650.0));
                    let _ = win.window().take_snapshot().unwrap();
                    save_snap(format!("paste-settings-{state}-{name}-{scale}.png"));
                    if state == "files" {
                        // 图片行（滚到页底后位于视口内）的菜单可整块落在窗内，
                        // 供快照核对靠近底部的弹层不被视口裁切
                        click(730.0, 604.0);
                        save_snap(format!("paste-settings-menu-{name}-{scale}.png"));
                        send_key(slint::platform::Key::Escape.into());
                    }
                }
                // ── 隐私与数据页与清除确认框 ──
                win.set_active_section(section::PRIVACY);
                win.set_scroll_y(0.0);
                for dialog in [false, true] {
                    win.set_clear_history_dialog_open(dialog);
                    let _ = win.window().take_snapshot().unwrap();
                    save_snap(format!("privacy-data-{name}-{dialog}-{scale}.png"));
                }
                win.set_clear_history_dialog_open(false);
                // ── 标签页与关于页 ──
                win.set_active_section(section::TAGS);
                let _ = win.window().take_snapshot().unwrap();
                save_snap(format!("settings-page-tags-{name}-{scale}.png"));
                win.set_active_section(section::ABOUT);
                let _ = win.window().take_snapshot().unwrap();
                save_snap(format!("settings-page-about-{name}-{scale}.png"));
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod privacy_contract_tests {
    use super::*;
    pub(crate) fn run() {
        let dir = std::env::temp_dir().join(format!(
            "floatpaste-privacy-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let core = floatpaste_core::state::CoreState::new(
            floatpaste_core::repository::sqlite_repository::SqliteRepository::new(
                &dir.join("history.db"),
            )
            .unwrap(),
            floatpaste_core::services::image_storage::ImageStorage::new(dir.clone()).unwrap(),
            UserSetting::default(),
        );
        let win = SettingsWindow::new().unwrap();
        let editor_win = crate::EditorWindow::new().unwrap();
        let app = App {
            state: std::sync::Arc::new(crate::app_state::SharedState::new(core)),
            picker: Default::default(),
            tooltip: Default::default(),
            tray_menu: Default::default(),
            search: Default::default(),
            editor: editor_win.as_weak(),
            settings: win.as_weak(),
        };
        wire(&app);
        hydrate(&app, &win);
        assert_eq!(current_draft(&win).log_level, LogLevel::Debug);
        win.invoke_log_level_selected(1);
        win.invoke_secondary_plain_selected(1);
        win.invoke_secondary_rich_selected(2);
        win.invoke_secondary_link_selected(1);
        win.invoke_secondary_path_selected(1);
        win.invoke_secondary_image_selected(2);
        win.invoke_secondary_file_selected(3);
        let expected = SecondaryPasteDefaults {
            plain_text: PasteMode::TextFile,
            rich_text: PasteMode::TextFile,
            link: Some(PasteMode::OpenInBrowser),
            path: Some(PasteMode::RevealInFolder),
            image: PasteMode::ImageFile,
            file: PasteMode::RevealInFolder,
        };
        assert_eq!(current_draft(&win).secondary_paste, expected);
        stop_save_timer();
        app.core().update_settings(current_draft(&win)).unwrap();
        assert_eq!(
            app.core().repository.load_settings().unwrap().log_level,
            LogLevel::Warn
        );
        assert_eq!(
            app.core()
                .repository
                .load_settings()
                .unwrap()
                .secondary_paste,
            expected
        );
        win.set_secondary_plain(0);
        win.set_secondary_rich(0);
        win.set_secondary_link(0);
        win.set_secondary_path(0);
        win.set_log_level(3);
        hydrate(&app, &win);
        assert_eq!(current_draft(&win).log_level, LogLevel::Warn);
        assert_eq!(current_draft(&win).secondary_paste, expected);
        let item = floatpaste_core::services::history_service::HistoryService::ingest_text(
            app.core(),
            "隐私清除测试",
            None,
        )
        .unwrap()
        .unwrap();
        // 暂停单独持久化，不能被其他设置的冲突阻塞，也不吞掉草稿。
        win.set_search_shortcut(win.get_shortcut());
        assert!(shortcut_conflict(&win));
        win.invoke_pause_monitoring_toggled(true);
        assert!(
            app.core()
                .repository
                .load_settings()
                .unwrap()
                .pause_monitoring
        );
        assert!(win.get_pause_monitoring());
        win.invoke_pause_for_minutes(5);
        let timed = app.core().repository.load_settings().unwrap();
        assert!(timed.pause_monitoring);
        assert!(timed.pause_until_unix.unwrap() > now_seconds());
        assert_eq!(current_draft(&win).pause_until_unix, timed.pause_until_unix);
        assert!(shortcut_conflict(&win), "定时暂停不能覆盖未保存的草稿");
        win.invoke_pause_for_minutes(30);
        assert!(app.state.current_settings().pause_until_unix > timed.pause_until_unix);
        win.invoke_pause_monitoring_toggled(false);
        assert_eq!(app.state.current_settings().pause_until_unix, None);
        assert!(PAUSE_TIMER.with(|slot| slot.borrow().is_none()));
        resume_pause_timer(&app);
        assert!(!win.get_pause_monitoring());
        // 从已过期的落盘设置启动，立即恢复并清除截止时间。
        let mut expired = timed;
        expired.pause_until_unix = Some(now_seconds().saturating_sub(1));
        app.core().update_settings(expired).unwrap();
        resume_pause_timer(&app);
        assert!(!app.state.current_settings().pause_monitoring);
        assert_eq!(
            app.core()
                .repository
                .load_settings()
                .unwrap()
                .pause_until_unix,
            None
        );
        // 用短截止时间走生产计时器，验证真实回调及隐私代际切换。
        save_monitoring_pause(&app, true, Some(now_seconds() + 1));
        let generation = app.core().privacy_generation();
        slint::Timer::single_shot(Duration::from_millis(1400), || {
            slint::quit_event_loop().unwrap()
        });
        slint::run_event_loop_until_quit().unwrap();
        assert!(!win.get_pause_monitoring());
        assert!(app.core().privacy_generation() > generation);
        assert!(PAUSE_TIMER.with(|slot| slot.borrow().is_none()));
        assert!(
            !app.core()
                .repository
                .load_settings()
                .unwrap()
                .pause_monitoring
        );
        hydrate(&app, &win);
        win.invoke_clear_history_requested();
        assert!(win.get_clear_history_dialog_open());
        assert_eq!(
            app.core().repository.list_recent(10).unwrap().len(),
            1,
            "只打开确认框不得清除数据"
        );
        win.set_clear_history_dialog_open(false);
        win.invoke_clear_history_confirmed();
        assert_eq!(
            app.core().repository.list_recent(10).unwrap().len(),
            1,
            "确认框关闭时回调不得清除数据"
        );
        app.state
            .set_editor_session(Some(crate::app_state::EditorSession {
                item_id: item.id,
                ..Default::default()
            }));
        editor_win.set_saved_text("原文".into());
        editor_win.set_draft_text("未保存草稿".into());
        win.invoke_clear_history_requested();
        assert!(!win.get_clear_history_dialog_open());
        assert_eq!(editor_win.get_draft_text(), "未保存草稿");
        app.state.set_editor_session(None);
        win.invoke_clear_history_requested();
        win.invoke_clear_history_confirmed();
        assert!(win.get_clear_history_busy());
        crate::editor::open_from_picker(&app, "清除期间不得开启编辑".into());
        assert!(
            app.state.editor_session().is_none(),
            "清除期间的新编辑请求必须取消"
        );
        let weak = win.as_weak();
        let timer = slint::Timer::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(20),
            move || {
                if std::time::Instant::now() >= deadline
                    || weak
                        .upgrade()
                        .is_none_or(|win| !win.get_clear_history_busy())
                {
                    let _ = slint::quit_event_loop();
                }
            },
        );
        let _ = slint::run_event_loop_until_quit();
        timer.stop();
        assert!(!win.get_clear_history_busy(), "清除结果应回到事件循环");
        assert!(app.core().repository.list_recent(10).unwrap().is_empty());
        assert!(win.get_privacy_notice().contains("历史已清除"));
        assert_eq!(editor_win.get_draft_text(), "");
        drop(app);
        drop(win);
        drop(editor_win);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
