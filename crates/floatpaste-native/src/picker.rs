//! 速贴面板会话逻辑：显示/隐藏/切换、列表刷新、确认上屏、收藏、删除、导航。
//!
//! 行为逐项对齐原版 WindowCoordinator / ShortcutManager / PickerShell：
//! - 显隐不抢焦点（WS_EX_NOACTIVATE，hide/show 一律以屏幕外停屏复现），
//!   并把前台还给目标窗口；
//! - 会话期键盘由 core::session_keyboard 经 RegisterHotKey 专用线程接管
//!   （LL 钩子方案已被静默摘钩问题淘汰，勿回退）；
//! - 外击关闭经 WH_MOUSE_LL 钩子；
//! - 尺寸/位置持久化与三种定位模式在 core::PickerPositionService。

use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
#[cfg(test)]
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tracing::{info, warn};

use floatpaste_core::backdrop;
use floatpaste_core::domain::clip_item::{
    available_paste_modes, resolve_secondary_mode, ClipItemSummary, PasteMode, PasteOption,
    TextKind,
};
use floatpaste_core::domain::error::AppError;
use floatpaste_core::domain::settings::{
    PasteTrigger, PickerPositionMode, UserSetting, WindowMaterial,
};
use floatpaste_core::platform::windows::active_app::{ActiveAppResolver, WindowFocusTarget};
use floatpaste_core::platform::windows::picker_position::ScreenPoint;
use floatpaste_core::platform::windows::screen_capture;
use floatpaste_core::platform::windows::start_menu;
use floatpaste_core::platform::windows::window_control::{self, GestureMode, ResizeDirection};
use floatpaste_core::platform::windows::{mouse_monitor, picker_dismiss, session_keyboard};
use floatpaste_core::services::clip_display::{
    clip_type_label, file_count_label, paste_action_summaries, PasteActionSummary,
};
use floatpaste_core::services::clip_service::ClipService;
use floatpaste_core::services::list_navigation::next_navigation_index;
use floatpaste_core::services::picker_position_service::{
    default_window_size, resolve_near_cursor, PickerPositionService, WindowGeometry,
    PICKER_MIN_HEIGHT, PICKER_MIN_WIDTH,
};
use floatpaste_core::services::time_format::format_relative_time_or_unused;
#[cfg(test)]
use floatpaste_core::state::CoreState;
use floatpaste_core::theme;

use crate::app::App;
#[cfg(test)]
use crate::app_state::SharedState;
use crate::app_state::TargetSession;
use crate::overlay::{self, ForegroundPolicy};
use crate::paste_actions::action_items;
use crate::paste_flow;
use crate::search;
use crate::theme_bridge;
use crate::thumbnails;
use crate::tooltip;
use crate::win32_ext;
#[cfg(test)]
use crate::SearchWindow;
use crate::{ClipRow, PanelGeometry, QuickPasteWindow};

// debug 软件渲染冷帧较慢；发布构建保留短暂的屏外布局与呈现准备期。
const REVEAL_DELAY_MS: u64 = if cfg!(debug_assertions) { 200 } else { 16 };
// 定位和抓屏共用预算；冷 provider / GDI 不能把第一次呼出拖到秒级。
const PREPARATION_BUDGET: Duration = Duration::from_millis(150);

/// 入库预览的字符截断上限（normalize_service 同值）：达到即认为原文更长
const PREVIEW_SOURCE_LIMIT: usize = 120;

/* ───────────────── 显示 / 隐藏 / 切换 ───────────────── */

// 会话期置顶位守护：速贴靠 WS_EX_TOPMOST 压住普通窗口。两种失效都要
// 兜住——① winit 异步样式重排/系统操作把置顶位剥掉；② 另一个置顶
// 窗口在速贴之后抬升（topmost 带内后来者在上有权盖住速贴）。会话期间
// 每 500ms 检查一次，失效即重抬；会话结束停表。仅在事件循环线程触达。
struct PendingReveal {
    epoch: u64,
    size: slint::PhysicalSize,
    fallback: Option<ScreenPoint>,
    started: Instant,
    rx: Option<mpsc::Receiver<PreparedReveal>>,
    prepared: Option<PreparedReveal>,
    list_ready: bool,
}

thread_local! {
    static TOPMOST_GUARD: std::cell::RefCell<Option<slint::Timer>> =
        const { std::cell::RefCell::new(None) };
    static REVEAL_TIMER: std::cell::RefCell<slint::Timer> = slint::Timer::default().into();
    static PENDING_REVEAL: std::cell::RefCell<Option<PendingReveal>> =
        const { std::cell::RefCell::new(None) };
    static LAST_HIDDEN_AT: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    #[cfg(test)]
    static TEST_REVEAL_DELAY_MS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn reveal_delay() -> Duration {
    #[cfg(test)]
    if let Some(ms) = TEST_REVEAL_DELAY_MS.with(std::cell::Cell::get) {
        return Duration::from_millis(ms);
    }
    Duration::from_millis(REVEAL_DELAY_MS)
}

fn is_reveal_pending() -> bool {
    REVEAL_TIMER.with(|timer| timer.borrow().running())
        || PENDING_REVEAL.with(|slot| slot.borrow().is_some())
}

fn cancel_reveal() {
    // 丢弃等待状态以立即释放准备结果接收端，避免迟到结果继续驻留。
    PENDING_REVEAL.with(|slot| *slot.borrow_mut() = None);
    // stop() 保留回调及其中的接收端；丢弃定时器才能立即释放迟到结果。
    REVEAL_TIMER.with(|timer| {
        timer.replace(slint::Timer::default());
    });
}

fn start_topmost_guard(app: &App) {
    stop_topmost_guard();
    let app_cb = app.clone();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(500),
        move || {
            let app = app_cb.clone();
            if !app.state.is_picker_active() {
                stop_topmost_guard();
                return;
            }
            let hwnd = app.state.picker_hwnd.load(Ordering::SeqCst);
            if hwnd == 0 {
                return;
            }
            // 自家 tooltip 悬浮在速贴之上属正常预览，不算被覆盖
            let tooltip_hwnd = app.state.tooltip_hwnd.load(Ordering::SeqCst);
            let covered = crate::dock::interactive()
                && window_control::is_covered_by_visible_window(hwnd, &[tooltip_hwnd]);
            if !window_control::is_topmost(hwnd) || covered {
                warn!("速贴置顶失效（位丢失或被覆盖），重抬 TOPMOST");
                window_control::set_window_topmost_no_activate(hwnd);
            }
        },
    );
    TOPMOST_GUARD.with(|slot| *slot.borrow_mut() = Some(timer));
}

fn stop_topmost_guard() {
    TOPMOST_GUARD.with(|slot| {
        if let Some(timer) = slot.borrow_mut().as_ref() {
            timer.stop();
        }
        *slot.borrow_mut() = None;
    });
}

/// 打开速贴面板（对齐 WindowCoordinator::activate_picker）
pub fn activate(app: &App) {
    crate::text_file::close(false);
    if app.core().session_locked() {
        return;
    }
    let started = Instant::now();
    let Some(win) = app.picker.upgrade() else {
        return;
    };

    let settings = app.state.current_settings();
    let hwnd = app
        .state
        .picker_hwnd
        .load(std::sync::atomic::Ordering::SeqCst);
    if hwnd == 0 {
        warn!("速贴窗口 HWND 尚未就绪，无法显示");
        return;
    }

    if app.state.is_picker_active() {
        // 停屏窗口的 IsWindowVisible 仍为真；准备期重复打开不能提前落位。
        if is_reveal_pending() {
            return;
        }
        // 兜底：标志位与真实可见性脱节时（Win+D/多屏切换/被全屏应用抢占）
        // 重置状态后走完整显示流程，避免后续打开沦为空操作
        if window_control::is_window_visible(hwnd) {
            // 尺寸不动：用窗口当前实测尺寸（Slint 的 size() 即物理像素，
            // 不要再乘缩放因子，乘了约束用的尺寸会虚大）
            let size = win.window().size();
            if let Some(point) = resolve_window_position(app, &settings, size, None) {
                window_control::set_window_bounds(
                    hwnd,
                    point.x,
                    point.y,
                    size.width as i32,
                    size.height as i32,
                );
            }
            // 该路径绕过 after_show：置顶与守护需自行保证
            window_control::set_window_topmost_no_activate(hwnd);
            start_topmost_guard(app);
            // close 会结束全局键鼠会话；重新装配以覆盖托盘菜单让位路径。
            crate::tray_menu::close(app);
            begin_input_session(app, hwnd, &settings);
            return;
        }
        warn!("Picker 标志位为激活但窗口实际不可见，重置状态后重新显示");
        app.state.end_picker_activation();
        session_keyboard::end_session();
        mouse_monitor::end_session();
        picker_dismiss::end_session();
    }
    // 让位给编辑器时面板留屏，停屏前又被呼出：先回到停屏位再走完整显示
    // 流程，底图烘焙才抓不到自己
    park_yielded(app, hwnd);

    // 托盘菜单与速贴共用键鼠会话；完整打开前先让位。
    crate::tray_menu::close(app);

    // 恢复记忆尺寸（无记忆则按设计尺寸与当前缩放折算为物理像素）。
    // 这一组尺寸必须原样带到定位环节——首开时窗口刚请求过 resize，
    // 此时回读窗口尺寸拿到的是装配期旧值，用它算约束必然错位
    let size = resolve_physical_size(app, win.window().scale_factor());
    // 停屏态定尺寸走裸 SetWindowPos（单一确定的「只动几何、绝不激活」，
    // 不经 Slint/winit 的窗口 API 附带语义），见 window_control 注释
    window_control::set_window_size_no_activate(hwnd, size.width as i32, size.height as i32);
    window_control::set_window_min_size(
        hwnd,
        (PICKER_MIN_WIDTH as f32 * win.window().scale_factor()) as i32,
        (PICKER_MIN_HEIGHT as f32 * win.window().scale_factor()) as i32,
    );

    // 开始菜单开着时速贴压不过它（shell 表面在更高 z-order 带内），定位
    // 服务会把落位改到开始菜单旁边（开始菜单保持打开）；这里跳过把
    // shell 窗口记为回贴目标——插入符定位会锚到 shell 自己的焦点元素，
    // 还原/回贴动作对 shell 窗口全部无效
    let focus_target = if start_menu::foreground_is_start_menu() {
        WindowFocusTarget::default()
    } else {
        ActiveAppResolver::current_foreground_focus_target()
    };
    let session = TargetSession {
        session_id: crate::app_state::next_session_id(),
        target_window_hwnd: focus_target.window_hwnd,
        target_focus_hwnd: focus_target.focus_hwnd,
    };
    app.state.set_picker_session(session);
    info!(
        session_id = session.session_id,
        hwnd,
        idle_ms = ?LAST_HIDDEN_AT.with(|at| at.get().map(|at| at.elapsed().as_millis())),
        target_window = ?session.target_window_hwnd,
        target_focus = ?session.target_focus_hwnd,
        "显示 Picker"
    );

    // 空态快捷键提示跟随当前设置（用户改过热键后提示不失效）
    win.set_monitoring_paused(settings.pause_monitoring);

    // 主题随设置刷新（设置可能在后台被改变）；未变化时跳过 6 窗口冗余写入
    let theme_started = Instant::now();
    let resolved = theme::resolve_theme(settings.theme_mode.clone(), theme::system_prefers_dark());
    let tokens = theme::derive_tokens(&settings.theme_preset, &settings.theme_accent, resolved);
    let theme_resolve_ms = theme_started.elapsed().as_millis();
    let theme_apply_started = Instant::now();
    let theme_changed = theme_bridge::apply_theme_if_changed(app, &tokens);
    tracing::debug!(
        session_id = session.session_id,
        resolve_ms = theme_resolve_ms,
        apply_ms = theme_apply_started.elapsed().as_millis(),
        changed = theme_changed,
        "速贴主题准备完成"
    );

    // 材质底：唤起时按设置「背景材质」现读分派（Mica/Acrylic 均自绘
    // 烘焙、tint 分档 / 无实底，见 prepare_picker_backdrop）

    let epoch = app.state.begin_picker_activation();

    // 重现（无激活 + 置顶，对齐原版 always_on_top）。窗口自启动起保持
    // Slint 可见（停屏态），这里只做最小化兜位恢复，不走 Slint show：
    // hide→show 周期中 winit 清空表面且脏区跟踪失效，是开窗透明闪烁的
    // 根源。样式重挂与前台策略仍交 overlay 公共层处理
    let show_started = Instant::now();
    let _ = window_control::show_window_no_activate(hwnd);
    tracing::debug!(
        session_id = session.session_id,
        show_ms = show_started.elapsed().as_millis(),
        "速贴屏外窗口恢复完成"
    );

    // 会话开始：先做轻量状态重置，再把列表查询与定位/底图准备并行派发到后台。
    // 正常情况下列表先于底图完成，屏外一次成型再落位，无加载态闪烁。
    reset_activate_state(app, &win, &settings);
    tracing::debug!(
        session_id = session.session_id,
        elapsed_ms = started.elapsed().as_millis(),
        "速贴会话状态与主题准备完成"
    );

    prepare_reveal(
        app,
        &win,
        size,
        epoch,
        &settings.picker_position_mode,
        tokens,
        started,
        true,
    );
    spawn_activate_list(app, epoch, settings.picker_record_limit.clamp(9, 1000));
}

/// 两条显示路径共用准备期与收尾；等待时间只给事件循环渲染机会，不保证帧已完成。
fn schedule_reveal(
    app: &App,
    win: &QuickPasteWindow,
    hwnd: isize,
    point: ScreenPoint,
    size: slint::PhysicalSize,
    epoch: u64,
    started: Instant,
) {
    win32_ext::force_full_repaint(win);
    let app = app.clone();
    let scheduled = Instant::now();
    REVEAL_TIMER.with(|timer| {
        timer
            .borrow()
            .start(slint::TimerMode::SingleShot, reveal_delay(), move || {
                if !app.state.is_current_picker_activation(epoch) {
                    return;
                }
                let Some(win) = app.picker.upgrade() else {
                    return;
                };
                let timer_wait_ms = scheduled.elapsed().as_millis();
                let warm_started = Instant::now();
                win32_ext::warm_surface(hwnd);
                let warm_ms = warm_started.elapsed().as_millis();
                let place_started = Instant::now();
                window_control::set_window_bounds(
                    hwnd,
                    point.x,
                    point.y,
                    size.width as i32,
                    size.height as i32,
                );
                win32_ext::force_full_repaint(&win);
                let place_ms = place_started.elapsed().as_millis();
                let overlay_started = Instant::now();
                let target = app.state.picker_session().target_window_hwnd;
                // 用户可在准备期切换前台；只纠正速贴自己偷走的焦点。
                let restore =
                    target.map_or(ForegroundPolicy::Keep, ForegroundPolicy::RestoreIfStolen);
                let state = app.state.clone();
                overlay::after_show(hwnd, false, restore, restore, move || {
                    state.is_current_picker_activation(epoch)
                });
                let overlay_ms = overlay_started.elapsed().as_millis();
                let input_started = Instant::now();
                start_topmost_guard(&app);
                if target == Some(app.state.search_hwnd.load(Ordering::SeqCst)) {
                    search::suspend_input(&app);
                }
                // LL 鼠标钩子由事件循环线程泵出，必须在重活完成且真实显示后安装。
                crate::dock::watch(&app);
                if crate::dock::interactive() {
                    begin_input_session(&app, hwnd, &app.state.current_settings());
                }
                tracing::debug!(
                    session_id = app.state.picker_session().session_id,
                    configured_delay_ms = REVEAL_DELAY_MS,
                    timer_wait_ms,
                    warm_ms,
                    place_ms,
                    overlay_ms,
                    input_setup_ms = input_started.elapsed().as_millis(),
                    "速贴显屏阶段完成"
                );
                // 到此仅表示已移入屏内并完成输入装配，不保证 DWM 已合成首帧
                info!(
                    session_id = app.state.picker_session().session_id,
                    elapsed_ms = started.elapsed().as_millis(),
                    "速贴实际显示并接管输入"
                );
            });
    });
}

fn save_window_geometry(app: &App, hwnd: isize) {
    // 准备期尚未落位，不能用 -32000 停屏坐标覆盖用户的几何记忆。
    if !app.state.is_picker_active() || is_reveal_pending() {
        return;
    }
    if let Some(rect) = (hwnd != 0)
        .then(|| win32_ext::physical_rect(hwnd))
        .flatten()
        .filter(|rect| (rect.left, rect.top) != (-32000, -32000))
    {
        let geometry = WindowGeometry {
            x: rect.left,
            y: rect.top,
            width: (rect.right - rect.left).max(0) as u32,
            height: (rect.bottom - rect.top).max(0) as u32,
        };
        if let Some(stored) = PickerPositionService::capture_window_position(geometry) {
            let _ = app.core().repository.save_picker_window_state(&stored);
        }
    }
}

/// 隐藏（对齐 WindowCoordinator::hide_picker + hide_picker_and_restore_target）
pub fn hide(app: &App, restore_target: bool) {
    hide_inner(app, restore_target, true);
}

/// `park=false` 只收口会话、面板留屏：编辑窗接管前的让位，停屏由
/// [`park_for_editor`] 延后到编辑窗上屏之后
fn hide_inner(app: &App, restore_target: bool, park: bool) {
    crate::dock::stop(app);
    thumbnails::cancel_picker();
    reset_delete_arm(app);
    stop_topmost_guard();
    let Some(win) = app.picker.upgrade() else {
        return;
    };
    let was_active = app.state.is_picker_active();
    let hwnd = app
        .state
        .picker_hwnd
        .load(std::sync::atomic::Ordering::SeqCst);

    session_keyboard::end_session();
    mouse_monitor::end_session();
    picker_dismiss::end_session();

    save_window_geometry(app, hwnd);
    cancel_reveal();
    paste_flow::cancel_pending(paste_flow::PasteSource::Picker);
    win.set_actions_row(-1);

    // 停屏到屏幕外而非 Slint hide（同 hide_for_editor）：hide→show 周期中
    // winit 清空窗口表面且 Slint 脏区跟踪失效，下次显示会出现透明空壳；
    // 停屏保持表面内容有效，重现即原样恢复
    if park {
        win.window()
            .set_position(slint::PhysicalPosition::new(-32000, -32000));
    }

    app.state.end_picker_activation();
    if was_active {
        LAST_HIDDEN_AT.with(|at| at.set(Some(Instant::now())));
    }
    tooltip::cancel(app);
    info!(
        session_id = app.state.picker_session().session_id,
        "隐藏 Picker"
    );

    if restore_target {
        let session = app.state.picker_session();
        let epoch = app.state.picker_session_epoch();
        let app_for_resume = app.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
            if app_for_resume.core().is_quitting()
                || app_for_resume.state.is_picker_active()
                || app_for_resume.state.picker_session_epoch() != epoch
            {
                return;
            }
            if let Some(target_hwnd) = session.target_window_hwnd {
                let current = ActiveAppResolver::current_foreground_hwnd();
                // 新窗口已取得前台时，不让关闭前的延迟恢复覆盖它。
                if current.is_none() || current == Some(hwnd) || current == Some(target_hwnd) {
                    let _ = ActiveAppResolver::restore_foreground_window(target_hwnd);
                    if target_hwnd == app_for_resume.state.search_hwnd.load(Ordering::SeqCst) {
                        search::resume_input(&app_for_resume);
                    }
                }
            }
        });
    }
}

/// 进入编辑器前复用收起流程，保留目标会话并让编辑器接管前台。
pub fn hide_for_editor(app: &App) {
    hide(app, false);
}

/// 同 hide_for_editor，但面板留屏到编辑窗上屏之后再由
/// [`park_for_editor`] 停屏：编辑窗在遮罩下备好首帧需要一轮事件循环，
/// 此刻停屏，到编辑窗上屏之间会露出桌面。
pub fn defer_for_editor(app: &App) {
    hide_inner(app, false, false);
}

/// 把留屏的速贴面板停屏到屏幕外（停屏语义同 [`hide_for_editor`]）
pub fn park_for_editor(app: &App) {
    if let Some(win) = app.picker.upgrade() {
        win.window()
            .set_position(slint::PhysicalPosition::new(-32000, -32000));
    }
}

/// 面板让位给编辑器后仍留屏时先停屏：重现流程在移回屏内前抓屏烘焙底图，
/// 面板还停在屏上会被抓进自己的底图。已停屏则不动
fn park_yielded(app: &App, hwnd: isize) {
    let onscreen = win32_ext::physical_rect(hwnd)
        .is_some_and(|rect| (rect.left, rect.top) != (-32000, -32000));
    if onscreen {
        park_for_editor(app);
    }
}

pub(crate) fn discard_history_view(app: &App) {
    hide(app, false);
    app.state.set_picker_session(Default::default());
    app.state.set_items(Vec::new());
    app.state.set_selected_id(None);
    app.with_picker(|win| win.set_rows(slint::ModelRc::default()));
}

/// 主快捷键命中：活跃则关闭并恢复目标，否则打开。
/// 搜索窗口活跃时先无还原收起（对齐旧版 toggle_picker_from_shortcut，
/// 避免两窗口争抢焦点导致闪烁）。每击必响应，不做防抖（系统重复由
/// 注册层 MOD_NOREPEAT 过滤）
pub fn release_fixed_input(app: &App) {
    if !crate::dock::enabled() || !app.state.is_picker_active() {
        return;
    }
    if crate::dock::interactive() {
        session_keyboard::end_session();
        mouse_monitor::end_session();
        picker_dismiss::end_session();
        crate::dock::set_keys(false);
        // 已排队的捕获回调不能再关闭后续键盘会话。
        if !REVEAL_TIMER.with(|t| t.borrow().running()) {
            app.state.begin_picker_activation();
        }
    }
    reset_delete_arm(app);
    close_actions(app);
    tooltip::cancel(app);
}

pub fn dismiss(app: &App, restore: bool) {
    if crate::dock::enabled() {
        release_fixed_input(app);
    } else {
        hide(app, restore);
    }
}

fn refresh_fixed_target(app: &App) {
    let focus = ActiveAppResolver::current_foreground_focus_target();
    app.state.set_picker_session(TargetSession {
        session_id: crate::app_state::next_session_id(),
        target_window_hwnd: focus.window_hwnd,
        target_focus_hwnd: focus.focus_hwnd,
    });
}

pub fn open_keyboard(app: &App) {
    if app.core().session_locked() {
        return;
    }
    if crate::dock::enabled() {
        crate::dock::set_keys(true);
        if app.state.is_picker_active() {
            crate::dock::expand(app);
            refresh_fixed_target(app);
            if !REVEAL_TIMER.with(|t| t.borrow().running()) {
                let hwnd = app.state.picker_hwnd.load(Ordering::SeqCst);
                window_control::set_window_topmost_no_activate(hwnd);
                app.state.begin_picker_activation();
                begin_input_session(app, hwnd, &app.state.current_settings());
            }
            return;
        }
    }
    activate(app);
}

pub fn toggle(app: &App) {
    if app.state.is_picker_active() {
        if crate::dock::interactive() {
            dismiss(app, true);
        } else {
            open_keyboard(app);
        }
        return;
    }
    if app.state.is_search_active() {
        search::hide(app, false);
    }
    open_keyboard(app);
}

/// 从编辑器返回速贴：恢复会话快捷键与外击关闭，窗口以无激活方式在
/// 停屏前的原位重现，**故意不重置列表与选中**（对齐旧版
/// restore_picker_after_editor 不发 SESSION_START，保留进入编辑器时的
/// 上下文与滚动位置）。先归还目标前台，再延迟显示；会话键经
/// RegisterHotKey 接回，无需窗口持有焦点
pub fn restore_after_editor(app: &App, target: TargetSession) {
    let started = Instant::now();
    let Some(win) = app.picker.upgrade() else {
        return;
    };
    let hwnd = app
        .state
        .picker_hwnd
        .load(std::sync::atomic::Ordering::SeqCst);
    if hwnd == 0 {
        warn!("速贴窗口 HWND 尚未就绪，无法从编辑器返回");
        return;
    }
    // 编辑期间也可能被主快捷键再次唤起，进入编辑器时面板则留屏到编辑窗
    // 上屏之后：两种情况面板都还在屏上，先停屏，避免抓到面板自己。
    if app.state.is_picker_active() {
        hide(app, false);
    } else {
        park_yielded(app, hwnd);
    }
    let settings = app.state.current_settings();
    crate::tray_menu::close(app);

    // 恢复记忆尺寸（无记忆则按设计尺寸与当前缩放折算），同 activate：
    // 尺寸与定位取自同一组数，不回读窗口
    let size = resolve_physical_size(app, win.window().scale_factor());
    window_control::set_window_size_no_activate(hwnd, size.width as i32, size.height as i32);
    window_control::set_window_min_size(
        hwnd,
        (PICKER_MIN_WIDTH as f32 * win.window().scale_factor()) as i32,
        (PICKER_MIN_HEIGHT as f32 * win.window().scale_factor()) as i32,
    );

    app.state.set_picker_session(target);
    let epoch = app.state.begin_picker_activation();
    info!(session_id = target.session_id, "从编辑器恢复 Picker");

    // 编辑窗口刚关闭，先归还来源目标；等待期内的用户切换由显示收尾保留。
    if let Some(hwnd) = target.target_window_hwnd {
        if !ActiveAppResolver::restore_foreground_window_with_focus(hwnd, target.target_focus_hwnd)
            && ActiveAppResolver::force_foreground_window(hwnd)
        {
            let _ = ActiveAppResolver::restore_foreground_window_with_focus(
                hwnd,
                target.target_focus_hwnd,
            );
        }
    }
    let _ = window_control::show_window_no_activate(hwnd);

    // 主题与底图必须在准备首帧之前更新；主题未变化时跳过冗余重写。
    let resolved = theme::resolve_theme(settings.theme_mode.clone(), theme::system_prefers_dark());
    let tokens = theme::derive_tokens(&settings.theme_preset, &settings.theme_accent, resolved);
    let _theme_changed = theme_bridge::apply_theme_if_changed(app, &tokens);

    prepare_reveal(
        app,
        &win,
        size,
        epoch,
        &PickerPositionMode::LastPosition,
        tokens,
        started,
        false,
    );
}

fn begin_input_session(app: &App, hwnd: isize, settings: &UserSetting) {
    let epoch = app.state.picker_session_epoch();
    let app_for_mouse = app.clone();
    // 外击关闭不还原前台：用户点击的位置已取得焦点，此时再把原目标
    // 拉回前台会被前台所有权检查拒绝，Windows 拒绝时闪烁目标窗口的
    // 任务栏按钮（Esc/主快捷键关闭仍走还原，见 hide）。命中矩形按短影
    // 留边内缩，只把可见卡片视为窗口内
    let inset = app.picker.upgrade().map_or(0, |win| shadow_margin_px(&win));
    mouse_monitor::begin_session(
        hwnd,
        inset,
        true,
        Box::new(move || {
            let app = app_for_mouse.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if app.state.is_current_picker_activation(epoch) {
                    dismiss(&app, false);
                }
            });
        }),
    );

    let app_for_keys = app.clone();
    session_keyboard::begin_session(
        session_keyboard::SessionKeyConfig::from_settings(settings),
        Box::new(move |action| {
            let app = app_for_keys.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if app.state.is_current_picker_activation(epoch) {
                    handle_session_action(&app, action);
                }
            });
        }),
    );

    let app_for_dismiss = app.clone();
    if let Err(error) = picker_dismiss::begin_session(
        hwnd,
        settings,
        Box::new(move || {
            // 立即释放会话键，后续输入不再被速贴接管；隐藏仍交回事件循环并校验代际。
            session_keyboard::end_session();
            let app = app_for_dismiss.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if app.state.is_current_picker_activation(epoch) {
                    dismiss(&app, false);
                }
            });
        }),
    ) {
        warn!(%error, "速贴外部键盘与任务切换退出监控装配失败");
    }
}

pub(crate) fn handle_session_action(app: &App, action: session_keyboard::SessionAction) {
    use session_keyboard::SessionAction;
    if !app.state.is_picker_active() {
        // 会话残留动作（如窗口消失瞬间的按键）在此过滤；
        // 留痕用于诊断「面板已显但按键无响应」类问题
        info!("会话动作忽略（面板非活跃）: {action:?}");
        return;
    }
    if action == SessionAction::Dismiss
        && app
            .with_picker(|win| win.get_delete_armed_row() >= 0)
            .unwrap_or(false)
    {
        reset_delete_arm(app);
        return;
    }
    if !matches!(action, SessionAction::DeleteEntry | SessionAction::Confirm) {
        reset_delete_arm(app);
    }
    // 菜单展开：会话键先服务菜单（↑↓/Enter/Esc），见专属处理
    let actions_row = app.with_picker(|win| win.get_actions_row()).unwrap_or(-1);
    if actions_row >= 0 {
        handle_session_action_with_actions(app, actions_row, action);
        return;
    }
    match action {
        SessionAction::NavigateUp => navigate(app, true),
        SessionAction::NavigateDown => navigate(app, false),
        SessionAction::Confirm => confirm(app, current_index(app), false),
        SessionAction::ConfirmAsPath => confirm(app, current_index(app), true),
        SessionAction::Dismiss => dismiss(app, true),
        SessionAction::ToggleFavorite => toggle_favorite(app),
        SessionAction::DeleteEntry => request_delete(app, current_index(app)),
        SessionAction::OpenActions => open_actions(app, current_index(app)),
        SessionAction::OpenEditor => {
            // 打开编辑器（面板隐藏、会话让位，关闭后回到本面板；
            // 对齐旧版 PICKER_OPEN_EDITOR_EVENT）
            let index = current_index(app);
            let Some(item) = app.state.item_at(index) else {
                warn!("打开编辑器失败: 选中索引 {index} 无对应条目（列表缓存与选中态脱节）");
                return;
            };
            crate::editor::open_from_picker(app, item.id);
        }
        SessionAction::SelectIndex(digit) => {
            let count = app.state.items().len();
            if count == 0 {
                return;
            }
            let index = (digit as usize - 1).min(count - 1);
            set_selected(app, index);
            confirm(app, index, false);
        }
    }
}

fn current_index(app: &App) -> usize {
    app.with_picker(|win| win.get_selected().max(0) as usize)
        .unwrap_or(0)
}

pub fn set_selected(app: &App, index: usize) {
    let id = app.state.item_at(index).map(|item| item.id);
    if id != app.state.selected_id() {
        reset_delete_arm(app);
    }
    app.state.set_selected_id(id);
    // 只写选中索引：预览统一按重字重裁排（见 build_rows），不随选中变化，
    // 行模型无需重建（重建还会打断行内悬停态）
    app.with_picker(|win| win.set_selected(index as i32));
}

// 类型徽章文案（对齐旧版 getClipTypeLabel）见 core::clip_display::clip_type_label

/// 粘贴完成后由 paste_flow 调用：刷新列表顺序（mark_used 改变活动排序）
pub fn notify_pasted(app: &App) {
    refresh_list_changed(app);
}

/* ───────────────── 回调装配 ───────────────── */

/// 速贴窗口回调绑定（main 装配期调用一次）
pub fn wire(app: &App) {
    let Some(win) = app.picker.upgrade() else {
        return;
    };
    let dock_app = app.clone();
    win.on_expand_dock(move || crate::dock::expand(&dock_app));
    let undo_app = app.clone();
    win.on_undo_delete(move || crate::undo_delete::restore(&undo_app));

    // 让位给编辑器后到停屏之前的输入过滤
    crate::editor::guard_yielded_source(win.window(), app, 0);

    // 启动先按持久化设置定形几何；后续变更经 refresh_copy 重入
    let startup_settings = app.state.current_settings();
    win.global::<PanelGeometry>()
        .set_card_height(startup_settings.picker_card_height as f32);
    win.set_header_hint_visible(startup_settings.picker_header_hint_visible);
    win.set_monitoring_paused(startup_settings.pause_monitoring);
    win.set_open_actions_shortcut(startup_settings.session_keys.open_actions.clone().into());

    // 单击：单击触发模式下立即上屏，否则仅选中。菜单展开时先收
    // 浮层并吞掉本次点击——去点菜单外的第一击不应立即上屏
    {
        let app_cb = app.clone();
        win.on_row_clicked(move |index| {
            let index = index.max(0) as usize;
            set_selected(&app_cb, index);
            if app_cb
                .with_picker(|win| win.get_actions_row())
                .unwrap_or(-1)
                >= 0
            {
                close_actions(&app_cb);
                return;
            }
            if app_cb.state.current_settings().paste_trigger == PasteTrigger::Click {
                confirm(&app_cb, index, false);
            }
        });
    }

    // 双击上屏（浮层展开时同样只收浮层）
    {
        let app_cb = app.clone();
        win.on_row_double_clicked(move |index| {
            let index = index.max(0) as usize;
            set_selected(&app_cb, index);
            if app_cb
                .with_picker(|win| win.get_actions_row())
                .unwrap_or(-1)
                >= 0
            {
                close_actions(&app_cb);
                return;
            }
            confirm(&app_cb, index, false);
        });
    }

    // 悬停（移动即重置 400ms 计时）；浮层展开时不排悬浮气泡——
    // 气泡会盖住浮层选项
    {
        let app_cb = app.clone();
        win.on_row_hover(move |index, x, y| {
            if app_cb
                .with_picker(|win| win.get_actions_row())
                .unwrap_or(-1)
                >= 0
            {
                tooltip::cancel(&app_cb);
                return;
            }
            tooltip::schedule(&app_cb, index.max(0) as usize, x, y);
        });
    }
    {
        let app_cb = app.clone();
        win.on_row_hover_left(move || {
            tooltip::cancel(&app_cb);
        });
    }

    // 行内按钮共用悬浮气泡，进入按钮时展示动作提示而非条目预览。
    {
        let app_cb = app.clone();
        win.on_button_hint(move |text, x, y| {
            let hwnd = app_cb.state.picker_hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                tooltip::schedule_static(
                    &app_cb,
                    tooltip::HoverHost {
                        hwnd,
                        is_active: |app| app.state.is_picker_active(),
                    },
                    text.to_string(),
                    x,
                    y,
                );
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_button_hint_left(move || tooltip::cancel(&app_cb));
    }

    // 行内更多按钮 → 更多操作菜单
    {
        let app_cb = app.clone();
        win.on_row_actions_requested(move |index| {
            if app_cb.with_picker(|win| win.get_actions_row()) == Some(index) {
                close_actions(&app_cb);
            } else {
                open_actions(&app_cb, index.max(0) as usize);
            }
        });
    }

    // 菜单点击与键盘 Enter 共用路由：上屏方式或收藏、编辑、删除。
    {
        let app_cb = app.clone();
        win.on_action_item_clicked(move |action_index| {
            let row = app_cb
                .with_picker(|win| win.get_actions_row())
                .unwrap_or(-1);
            if row < 0 {
                return;
            }
            let index = row as usize;
            if let Ok(action_index) = usize::try_from(action_index) {
                activate_menu_item(&app_cb, index, action_index);
            }
        });
    }

    // 列表实测预览可用宽（含窗口缩放）→ 按新宽度重裁预览
    {
        let app = app.clone();
        win.on_visible_previews_changed(move || {
            app.with_picker(|win| {
                realize_visible_previews(win);
                if app.state.is_picker_active() {
                    thumbnails::ensure_picker(&app, visible_range(win));
                }
            });
        });
    }
    {
        let app_cb = app.clone();
        win.on_preview_widths_changed(move || {
            schedule_preview_reclamp(&app_cb);
        });
    }

    // 头部拖拽移动（非模态手势：down/moved/up 全程由 Slint 事件驱动；
    // 系统模态循环会吞掉指针抬起事件，面板此后收不到任何条目点击）
    {
        let state_cb = app.state.clone();
        win.on_header_drag_started(move || {
            crate::dock::dragging();
            let hwnd = state_cb.picker_hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                window_control::begin_window_gesture(hwnd, GestureMode::Move, 0, 0);
            }
        });
    }
    {
        let state_cb = app.state.clone();
        win.on_header_drag_moved(move || {
            let hwnd = state_cb.picker_hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                window_control::update_window_gesture(hwnd);
            }
        });
    }
    {
        let state_cb = app.state.clone();
        let dock_app = app.clone();
        win.on_header_drag_finished(move || {
            let hwnd = state_cb.picker_hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                window_control::end_window_gesture(hwnd);
                crate::dock::moved(&dock_app);
            }
        });
    }

    // 顶栏关闭按钮：同 Esc 会话关闭路径（隐藏并归还目标焦点）
    {
        let app_cb = app.clone();
        win.on_close_clicked(move || {
            if crate::dock::enabled() {
                crate::dock::toggle(&app_cb);
            } else {
                hide(&app_cb, true);
            }
        });
    }

    // 八方向拉伸（同一非模态手势，带最小尺寸约束）
    {
        let app_cb = app.clone();
        win.on_resize_started(move |direction| {
            crate::dock::dragging();
            let hwnd = app_cb.state.picker_hwnd.load(Ordering::SeqCst);
            if hwnd == 0 {
                return;
            }
            let direction = match direction {
                0 => ResizeDirection::North,
                1 => ResizeDirection::South,
                2 => ResizeDirection::West,
                3 => ResizeDirection::East,
                4 => ResizeDirection::NorthWest,
                5 => ResizeDirection::NorthEast,
                6 => ResizeDirection::SouthWest,
                _ => ResizeDirection::SouthEast,
            };
            let scale = app_cb
                .picker
                .upgrade()
                .map(|win| win.window().scale_factor())
                .unwrap_or(1.0);
            window_control::begin_window_gesture(
                hwnd,
                GestureMode::Resize(direction),
                (PICKER_MIN_WIDTH as f32 * scale) as i32,
                (PICKER_MIN_HEIGHT as f32 * scale) as i32,
            );
        });
    }
    {
        let state_cb = app.state.clone();
        win.on_resize_moved(move || {
            let hwnd = state_cb.picker_hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                window_control::update_window_gesture(hwnd);
            }
        });
    }
    {
        let state_cb = app.state.clone();
        let dock_app = app.clone();
        win.on_resize_finished(move || {
            let hwnd = state_cb.picker_hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                window_control::end_window_gesture(hwnd);
                crate::dock::moved(&dock_app);
            }
        });
    }

    // 加载失败重试
    {
        let app_cb = app.clone();
        win.on_retry_clicked(move || {
            refresh_list_changed(&app_cb);
        });
    }
}

mod actions;
mod preparation;
mod rows;

use actions::*;
use preparation::*;
use rows::*;

pub use actions::{confirm, navigate, request_delete, toggle_favorite};
pub use rows::{refresh_after_editor, refresh_list_changed, schedule_preview_reclamp};
pub(crate) use rows::{refresh_copy, refresh_thumbnails};

#[cfg(test)]
pub(crate) mod action_sheet_tests;
#[cfg(test)]
pub(crate) mod reveal_contract_tests;
#[cfg(test)]
mod tests;
