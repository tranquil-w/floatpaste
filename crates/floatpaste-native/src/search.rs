//! 搜索窗口会话逻辑：对齐原版 SearchShell / useSearchSession / 搜索相关
//! WindowCoordinator 分支的完整行为。
//!
//! - 会话：打开时捕获回贴目标并定位到光标所在显示器工作区中央，真实获得
//!   键盘焦点（无全局钩子）；失焦且光标在窗外 → 边沿触发自动关闭（不还原
//!   目标，用户点击的位置已持有前台）。
//! - 查询：200ms 关键词防抖 + 类型/标签筛选 + 50 条分页 + 触底预载
//!   （240px），keyword 非空按相关度排序，否则按最近使用。
//! - 高度：target = min(620, 5 + chrome + 列表内容)。换词或切筛选时，
//!   加载态保持高度，首页落地（含读取失败）先物化布局再同步读数。其他
//!   列表变化由 heights-changed 驱动读数。每次读数消费当次收缩许可。
//! - 挂起态（速贴会话把回贴目标定为搜索窗口）：输入框失焦、底栏切换为速
//!   贴键位；恢复路径覆盖速贴隐藏还原与粘贴还原两条链路。

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use slint::{ComponentHandle, Model, ModelRc, PhysicalPosition, PhysicalSize, VecModel};
use tracing::{info, warn};

use floatpaste_core::domain::clip_item::{
    available_paste_modes, resolve_secondary_mode, ClipItemSummary, ClipType, PasteMode,
    PasteOption, SearchFilters, SearchQuery, SearchResult, SearchSort, TagInfo, TextKind,
};
use floatpaste_core::domain::settings::{PasteTrigger, SecondaryPasteDefaults, UserSetting};
use floatpaste_core::platform::windows::active_app::ActiveAppResolver;
use floatpaste_core::platform::windows::picker_position::{
    current_cursor_point, primary_monitor_work_area, work_area_from_point, ScreenRect,
};
use floatpaste_core::platform::windows::session_keyboard::parse_session_combo;
use floatpaste_core::platform::windows::window_control;
use floatpaste_core::services::clip_display::{
    build_meta, paste_action_summaries, secondary_action_label,
};
use floatpaste_core::services::clip_service::ClipService;
use floatpaste_core::services::list_navigation::next_navigation_index;
use floatpaste_core::services::picker_position_service::center_in_work_area;
use floatpaste_core::services::time_format::format_relative_time_or_unused;

use crate::app::App;
use crate::app_state::SearchSession;
use crate::overlay;
use crate::paste_actions::action_items;
use crate::paste_flow;
use crate::picker;
use crate::thumbnails;
use crate::tooltip::{self, HoverHost};
use crate::win32_ext;
use crate::{
    PasteMenuGeometry, SearchActionKeys, SearchGeometry, SearchRow, SearchTagChip, SearchWindow,
};

/// 单页条数（对齐旧版 SEARCH_PAGE_SIZE）
const PAGE_SIZE: u32 = 50;
/// 关键词防抖（对齐 SEARCH_INPUT_DEBOUNCE_MS）
const INPUT_DEBOUNCE_MS: u64 = 200;
/// 二次确认删除的保持时长（对齐 ARMED_DELETE_RESET_DELAY_MS）
const DELETE_ARM_TIMEOUT_MS: u64 = 3000;
/// 焦点监视轮询间隔（对齐 SEARCH_FOCUS_WATCH_INTERVAL_MS）
const FOCUS_WATCH_INTERVAL_MS: u64 = 120;

/* ───────────────── 会话生命周期 ───────────────── */

/// 全局搜索快捷键命中：活跃则关闭并还原目标；速贴活跃则先收起速贴（不还
/// 原目标，焦点交给搜索窗口），再打开搜索（对齐 open_search_global）。
/// 每击必响应，不做防抖（系统重复由注册层 MOD_NOREPEAT 过滤）
pub fn toggle_from_shortcut(app: &App) {
    if app.state.is_search_active() {
        hide(app, true);
        return;
    }
    if app.state.is_picker_active() {
        picker::hide(app, false);
    }
    open(app);
}

/// 全局「打开搜索」语义（托盘菜单，对齐旧壳 open_search_global）：
/// 已活跃且在前台时仅聚回焦点（保留关键词与列表状态，对齐 is_search_active
/// 分支）；否则速贴活跃先收起（不还原目标，焦点交给搜索窗口）再走完整
/// 打开流程
pub fn open_global(app: &App) {
    // 互斥收口：托盘菜单开着时其键鼠会话（单例）保留无碍，但浮层不该与
    // 搜索窗同屏滞留
    crate::tray_menu::close(app);
    if app.state.is_search_active() {
        let hwnd = app.state.search_hwnd.load(Ordering::SeqCst);
        // 已不在前台 = 失焦自动关闭正待焦点看门狗执行（120ms 轮询间隔），
        // 中间态里打开语义应是新会话，落完整打开流程；否则旧会话（筛选
        // 空态的收缩尺寸与激活筛选）会原样回来
        if hwnd != 0 && ActiveAppResolver::current_foreground_hwnd() == Some(hwnd) {
            if let Err(error) = window_control::restore_window_and_focus(hwnd) {
                warn!("搜索窗口获取焦点失败: {error}");
            }
            return;
        }
    }
    if app.state.is_picker_active() {
        picker::hide(app, false);
    }
    open(app);
}

/// 打开搜索会话（对齐 open_search_global）
pub fn open(app: &App) {
    open_inner(app, Vec::new());
}

/// 从设置窗标签区打开并预置标签筛选。首开沿用快捷键打开的上屏流程，
/// 会话已激活时直接切筛选。预置筛选与其他查询共用落地读数，落地后
/// 按内容高度伸缩。
pub fn open_with_tags(app: &App, preset_tags: Vec<String>) {
    if app.state.is_search_active() {
        apply_preset_filter(app, preset_tags);
        return;
    }
    open_inner(app, preset_tags);
}

/// 设置窗跳转时保留原始目标，词汇读取成功后才能判断标签是否已删除。
fn apply_preset_filter(app: &App, tags: Vec<String>) {
    let Some(win) = app.search.upgrade() else {
        return;
    };
    QUERY.with(|state| {
        let mut state = state.borrow_mut();
        state.tags = tags;
        state.source_app = None;
        state.reload_filters = true;
        state.filter = 0;
        state.favorited_only = false;
        state.text_kind = 0;
    });
    // 「看这个标签下的条目」从全新筛选开始
    win.set_keyword("".into());
    win.set_active_source("".into());
    win.set_active_filter(0);
    win.set_favorited_only(false);
    win.set_active_text_kind(0);
    run_changed_query(app);
}

fn open_inner(app: &App, preset_tags: Vec<String>) {
    crate::text_file::close(false);
    if app.core().session_locked() {
        return;
    }
    let hwnd = app.state.search_hwnd.load(Ordering::SeqCst);
    if hwnd == 0 {
        warn!("搜索窗口 HWND 尚未就绪，无法显示");
        return;
    }

    // 先捕获回贴目标再显示（此刻前台还是用户正在用的窗口）
    let target = ActiveAppResolver::current_foreground_window_handle();
    let session = SearchSession {
        session_id: crate::app_state::next_session_id(),
        target_window_hwnd: target,
    };
    app.state.set_search_session(session);
    let epoch = app.state.begin_search_activation();
    info!(
        session_id = session.session_id,
        target_window = ?target,
        "打开 Search"
    );

    let Some(win) = app.search.upgrade() else {
        app.state.end_search_activation();
        return;
    };

    // 窗口自启动起保持 Slint 可见（停屏态），重现 = 移回屏上，不走
    // Slint show：hide→show 周期中 winit 清空表面且脏区跟踪失效，是
    // 开窗透明闪烁的根源。若有未消费的编辑期停屏记录，在此作废
    if let Ok(mut slot) = PARKED_POSITION.lock() {
        *slot = None;
    }
    // 会话状态先重置（仍停屏），再改尺寸并同步泵帧：尺寸变更与泵帧同处
    // 一个消息回合，泵出的已是新尺寸的加载态表面，移回屏上首帧即完整
    // 内容。若泵帧先于尺寸变更，落盘/上屏的还是旧尺寸表面，与窗口不
    // 匹配即闪一下（对齐 picker::activate 的「尺寸/数据就绪 → 暖表面 →
    // 上屏」顺序）
    reset_session_state(app);
    QUERY.with(|state| {
        let mut state = state.borrow_mut();
        state.tags = preset_tags;
        state.reload_filters = true;
    });
    // 出现滑入准备：停屏期关动画重置内容偏移，暖首帧落盘的即 4px 起步态
    // （见 search.slint enter-offset 注释）
    win.set_enter_animated(false);
    win.set_enter_offset(4.0);
    // 尺寸先于定位：首开会话时窗口还是装配期自然尺寸（根布局钳制，不是
    // 设计尺寸），直接拿 window().size() 居中必偏（winit set_size 亦非
    // 同步可读回）。定位用同一组计算值，不经窗口回读
    let scale = win.window().scale_factor();
    let geo = win.global::<SearchGeometry>();
    let width_px = (geo.get_window_width() * scale).round() as i32;
    let base = OPEN_BASE_HEIGHT.with(|value| value.get()) as i32;
    // 首开（无历史高度）直接用最大高度：内容加载后棘轮目标通常也是
    // max，避免开窗后再 resize 造成跳动/闪烁
    let height_px = if base > 0 {
        base
    } else {
        (geo.get_window_max_height() * scale).round() as i32
    };
    // 高度基线对齐到本次实际应用值：加载态的中间高度（低于基线）在无
    // 收缩许可时被跳过，内容落定只发生一次尺寸变化。预置筛选首开同
    // 按默认视图高度起步（对齐快捷键打开表现），落地后收缩到结果高度
    LAST_HEIGHT.with(|value| value.set(height_px as f32));
    tracing::debug!("开窗起步高度: {height_px} (基线 {base})");

    finish_show(app, &win, hwnd, width_px, height_px, epoch);
    // 行模型已清空：首帧显示加载态（对齐旧版 keyword 重置后 isLoading）
    run_query(app);
}

/// 上屏尾段：光标所在工作区居中落位（失败退回仅定尺寸+上次原位兜底）
/// → 暖帧全量重绘 → 抢前台 → 解锁滑入 → 重挂浮层样式与材质 → 启动
/// 焦点监视
fn finish_show(
    app: &App,
    win: &SearchWindow,
    hwnd: isize,
    width_px: i32,
    height_px: i32,
    epoch: u64,
) {
    // 停屏窗口在屏外，几何变化在移回屏上前完成，无可见中间帧；一次
    // SetWindowPos 同步定尺寸与位置（窗口仍在屏外，不受「先长高后移位」
    // 影响）。定位失败（光标/工作区不可得）才需要单独定尺寸，再退回
    // 上次隐藏前的原位（等价旧行为的「原位显示」）
    if !position_centered_on_cursor(hwnd, width_px, height_px) {
        win.window().set_size(PhysicalSize::new(
            width_px.max(1) as u32,
            height_px.max(1) as u32,
        ));
        let fallback = LAST_HIDDEN_POSITION.lock().ok().and_then(|slot| *slot);
        if let Some((x, y)) = fallback {
            win.window().set_position(PhysicalPosition::new(x, y));
        } else {
            warn!("搜索窗口定位失败且无历史位置，保持停屏");
            return;
        }
    }
    win32_ext::warm_surface(hwnd);
    win32_ext::force_full_repaint(win);

    if let Err(error) = window_control::restore_window_and_focus(hwnd) {
        warn!("搜索窗口获取焦点失败: {error}");
    }
    // 上屏即滑入：解锁动画归零，内容从 4px 滑到位（窗底不动，不露窗外）
    win.set_enter_animated(true);
    win.set_enter_offset(0.0);
    // 兜底重挂浮层样式（可聚焦变体，不带 WS_EX_NOACTIVATE）并复查置顶
    overlay::after_show_focusable(hwnd);
    apply_material(app, win, hwnd);

    begin_focus_watcher(app, epoch);
}

/// 隐藏（对齐 hide_search_window / hide_search_and_restore_target）。
/// restore_target=true 立即把前台还给会话目标（Esc/快捷键关闭/上屏路径，
/// 关闭时前台在搜索窗自己手上）；false 时不动前台（失焦自动关闭——
/// 用户点击处已持有前台）
pub fn hide(app: &App, restore_target: bool) {
    thumbnails::cancel_search();
    tooltip::cancel(app);
    paste_flow::cancel_pending(paste_flow::PasteSource::Search);
    app.core().repository.interrupt_search();
    app.core().repository.clear_search_cache();
    CANCEL_DEBOUNCE.with(|slot| *slot.borrow_mut() = None);
    QUERY.with(|state| state.borrow_mut().discard_pages());
    app.state.end_search_activation();
    let session = app.state.search_session();
    // 先还原前台再停屏：此刻搜索窗还是前台进程，SetForegroundWindow 放行
    // 有保证；若先停屏（窗口移出屏幕），系统会立即把前台转让给下一 z 序
    // 窗口，被测实例随之失去前台进程身份，随后的还原被前台锁拒绝——
    // 还原退化为与系统转让赛跑（e2e 场景 8 间歇失败的实证根因）
    if restore_target {
        if let Some(target_hwnd) = session.target_window_hwnd {
            // 趁搜索窗还是前台进程归还并等激活落地；先停屏（窗口移出
            // 屏幕）系统会立即把前台转让给下一 z 序窗口，随后的还原被
            // 前台锁拒绝——还原退化为与系统转让赛跑（e2e 场景 8 间歇
            // 失败的实证根因）。落地规则见 ActiveAppResolver
            ActiveAppResolver::restore_foreground_settled(target_hwnd);
        }
    }
    if let Some(win) = app.search.upgrade() {
        // 会话收尾复位动作菜单（悬空行号不带入下次打开）
        win.set_actions_menu_row(-1);
        // 记录原位后停屏到屏幕外而非 Slint hide（同 hide_for_editor）：
        // hide→show 周期会清空窗口表面，下次显示出现透明空壳
        let hwnd = app.state.search_hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            if let Some(rect) = win32_ext::physical_rect(hwnd) {
                if let Ok(mut slot) = LAST_HIDDEN_POSITION.lock() {
                    *slot = Some((rect.left, rect.top));
                }
            }
        }
        win.window()
            .set_position(slint::PhysicalPosition::new(-32000, -32000));
    }
    app.state.set_search_session(Default::default());
    if session.session_id != 0 {
        crate::dock::resume(app);
    }
    info!(session_id = session.session_id, "隐藏 Search，会话已清理");
}

/// 键盘交给速贴面板（对齐 SEARCH_INPUT_SUSPEND_EVENT）
pub fn suspend_input(app: &App) {
    app.with_search(|win| {
        win.set_input_suspended(true);
        win.invoke_blur_input();
    });
}

/// 进编辑器期间停屏的原位（物理坐标）：恢复时移回
static PARKED_POSITION: std::sync::Mutex<Option<(i32, i32)>> = std::sync::Mutex::new(None);

/// 常规隐藏（快捷键/Esc/失焦）停屏前的原位（物理坐标）：重新打开时
/// 光标定位失败则退回这里，等价旧行为的「原位显示」
static LAST_HIDDEN_POSITION: std::sync::Mutex<Option<(i32, i32)>> = std::sync::Mutex::new(None);

/// 进入编辑器前的让位：结束激活、收 tooltip 并记下原位，但窗口留屏——
/// 编辑窗要在遮罩下先备好首帧，此刻停屏，到编辑窗上屏之间会露出桌面。
/// 停屏延到编辑窗上屏之后，由 [`park_for_editor`] 执行。
/// **不清理会话与列表状态**（对齐 hide_search_for_editor_transition）——
/// 编辑器关闭后原样恢复选中、关键词与滚动位置
pub fn defer_for_editor(app: &App) {
    tooltip::cancel(app);
    app.state.end_search_activation();
    let hwnd = app.state.search_hwnd.load(Ordering::SeqCst);
    // 记下原位：编辑器关闭后移回（停屏后 rect 只剩屏外坐标）
    if hwnd != 0 {
        if let Some(rect) = win32_ext::physical_rect(hwnd) {
            if let Ok(mut slot) = PARKED_POSITION.lock() {
                *slot = Some((rect.left, rect.top));
            }
        }
    }
    info!(
        session_id = app.state.search_session().session_id,
        "Search 让位给编辑器（窗口留屏）"
    );
}

/// 把留屏的搜索窗口停屏到屏幕外（对齐 picker::park_for_editor）：
/// Slint hide→show 周期会让 winit 抑制渲染，恢复出的窗口全透明；停屏
/// 保持 Slint "已显示"状态持续渲染，移回即原样恢复
pub fn park_for_editor(app: &App) {
    if let Some(win) = app.search.upgrade() {
        win.window()
            .set_position(slint::PhysicalPosition::new(-32000, -32000));
    }
}

/// 进入编辑器前立即让位并停屏。编辑窗口改走 [`defer_for_editor`] +
/// [`park_for_editor`] 的延后停屏；其余调用方沿用立即停屏
pub fn hide_for_editor(app: &App) {
    defer_for_editor(app);
    park_for_editor(app);
}

pub(crate) fn discard_history_view(app: &App) {
    crate::batch::clear(app);
    hide(app, false);
    reset_session_state(app);
    app.with_search(|win| {
        win.set_loading(false);
        win.invoke_blur_input();
    });
}

/// 从编辑器返回搜索：仅恢复窗口可见性与焦点，**不发会话开始**
/// （对齐 restore_search_after_editor）——保留进入编辑器时的选中、
/// 关键词与滚动位置，自然衔接原上下文
pub fn restore_after_editor(app: &App) {
    let session = app.state.search_session();
    let hwnd = app.state.search_hwnd.load(Ordering::SeqCst);
    if hwnd == 0 {
        return;
    }
    let Some(win) = app.search.upgrade() else {
        return;
    };
    // 出现滑入准备：同 open，停屏期无动画重置内容偏移，暖首帧即起步态
    win.set_enter_animated(false);
    win.set_enter_offset(4.0);
    // 上屏前先暖表面（同步泵一次 WM_PAINT 呈现），移回原位即有内容
    win32_ext::warm_surface(hwnd);
    win32_ext::force_full_repaint(&win);
    if let Ok(mut slot) = PARKED_POSITION.lock() {
        if let Some((x, y)) = slot.take() {
            win.window()
                .set_position(slint::PhysicalPosition::new(x, y));
        }
    }
    // 窗口全程保持 Slint 可见（停屏态），移回原位即原样恢复，无需
    // Slint show；restore_window_and_focus 负责显化、置顶与聚焦
    if let Err(error) = window_control::restore_window_and_focus(hwnd) {
        warn!("搜索窗口恢复焦点失败: {error}");
    }
    info!(session_id = session.session_id, "从编辑器恢复 Search");
    // 上屏即滑入（同 open）
    win.set_enter_animated(true);
    win.set_enter_offset(0.0);
    overlay::after_show_focusable(hwnd);
    apply_material(app, &win, hwnd);
    let epoch = app.state.begin_search_activation();
    // 失焦自动关闭的监视随激活重启：旧壳是常驻 Focused(false) 监听按
    // is_search_active 门控，编辑器返回后依然生效；本实现的轮询线程
    // 生命周期与会话绑定，必须在此重新拉起（边沿触发不会误判首拍失焦）
    begin_focus_watcher(app, epoch);
    info!("从 Editor 返回 Search");
}

/// 键盘交还搜索窗口（对齐 SEARCH_INPUT_RESUME_EVENT）
pub fn resume_input(app: &App) {
    app.with_search(|win| {
        win.set_input_suspended(false);
        win.invoke_focus_input();
    });
}

/// 光标所在显示器工作区（物理坐标）。GetCursorPos 在输入桌面短暂不可达时
/// 返回拒绝访问（会话切换/显示器栈重初始化、断连 RDP 会话）：先短重试
/// 消化瞬态，持续失败退回主屏工作区——落位宁可贵为主屏居中，不可让开窗
/// 停在停屏位成为不可见窗口
fn cursor_monitor_work_area() -> Option<ScreenRect> {
    let mut last_error = None;
    for _ in 0..5 {
        match current_cursor_point() {
            Ok(cursor) => {
                return match work_area_from_point(cursor) {
                    Ok(work) => Some(work),
                    Err(error) => {
                        tracing::warn!("搜索落位: cursor={cursor:?} 工作区读取失败: {error}");
                        None
                    }
                };
            }
            Err(error) => {
                last_error = Some(error);
                thread::sleep(Duration::from_millis(30));
            }
        }
    }
    match primary_monitor_work_area() {
        Ok(work) => {
            tracing::warn!(
                "搜索落位: 光标读取持续失败（{last_error:?}），退回主屏工作区 work={work:?}"
            );
            Some(work)
        }
        Err(error) => {
            tracing::warn!("搜索落位: 光标读取失败（{last_error:?}）且主屏工作区不可得: {error}");
            None
        }
    }
}

/// 以新尺寸一次 SetWindowPos 完成缩放+移动并按光标所在工作区居中；
/// 工作区不可得返回 false，调用方退回自身兜底路径
fn position_centered_on_cursor(hwnd: isize, width_px: i32, height_px: i32) -> bool {
    let Some(work) = cursor_monitor_work_area() else {
        return false;
    };
    let (width, height) = (width_px.max(1), height_px.max(1));
    let point = center_in_work_area(work, width, height);
    window_control::set_window_bounds(hwnd, point.x, point.y, width, height);
    true
}

/// 会话开始重置（对齐 SEARCH_SESSION_START）：关键词/筛选/选中/错误
/// 全部归零，行模型清空进入加载态；滚动回顶由紧随的 run_query 统一负责
fn reset_session_state(app: &App) {
    thumbnails::cancel_search();
    refresh_copy(app);
    let Some(win) = app.search.upgrade() else {
        return;
    };
    QUERY.with(|state| state.borrow_mut().reset_session());
    app.state.set_search_items(Vec::new());
    CANCEL_DEBOUNCE.with(|slot| *slot.borrow_mut() = None);
    SELECTED_ID.with(|slot| *slot.borrow_mut() = None);
    ARMED_DELETE.with(|slot| *slot.borrow_mut() = None);
    DELETE_TOKEN.with(|token| token.set(token.get() + 1));
    // 高度基线（LAST_HEIGHT/OPEN_BASE_HEIGHT）跨会话保留不清零：open
    // 直接用「默认视图」高度起步并把 LAST_HEIGHT 对齐到实际应用值。
    // 清零会让加载态的中间高度被视为「增长」而应用，窗口先缩后长、
    // 两次跳动（闪烁 + 最终偏下）
    ALLOW_SHRINK.with(|flag| flag.set(false));

    win.set_keyword("".into());
    win.set_advanced_filters_open(false);
    win.set_active_tag_count(0);
    win.set_active_source("".into());
    win.set_source_apps(ModelRc::default());
    win.set_input_suspended(false);
    win.set_selected(0);
    win.set_delete_armed_row(-1);
    win.set_active_filter(0);
    win.set_favorited_only(false);
    win.set_active_text_kind(0);
    win.set_load_failed(false);
    win.set_page_failed(false);
    win.set_fetching_next(false);
    win.set_has_next_page(false);
    win.set_show_result_count(false);
    win.set_result_count(0);
    win.set_result_total(0);
    win.set_rows(ModelRc::new(Rc::new(VecModel::from(
        Vec::<SearchRow>::new(),
    ))));
    win.set_loading(true);
    win.set_tag_chips(ModelRc::new(Rc::new(VecModel::from(
        Vec::<SearchTagChip>::new(),
    ))));
    win.invoke_focus_input();
}

/// 焦点监视（对齐旧版 searchFocusWatcher）：上一拍还在前台、这一拍丢失
/// 且光标不在窗口内 → 关闭且不还原目标。边沿触发：焦点从未拿到时不误关。
/// `epoch` 是本次会话的代际：watcher 的退出检查（is_search_active）落在
/// sleep 醒后，若新会话已重新激活，旧 watcher 会误接管新会话——代际
/// 不匹配即退出，只监控自己启动的那一代
fn begin_focus_watcher(app: &App, epoch: u64) {
    let app_for_watch = app.clone();
    thread::spawn(move || {
        let mut was_foreground = false;
        loop {
            thread::sleep(Duration::from_millis(FOCUS_WATCH_INTERVAL_MS));
            if app_for_watch.core().is_quitting()
                || !app_for_watch.state.is_search_active()
                || app_for_watch.state.search_session_epoch() != epoch
            {
                return;
            }
            let hwnd = app_for_watch.state.search_hwnd.load(Ordering::SeqCst);
            if hwnd == 0 {
                return;
            }
            let foreground = ActiveAppResolver::current_foreground_hwnd();
            let is_foreground = foreground == Some(hwnd);
            if was_foreground && !is_foreground {
                // 前台转移到设置窗：设置窗标签区「条目数点击」的浏览流
                // 要求搜索窗保持显示、由 open_with_tags 切筛选而非关闭
                // 重开（关闭重开=可见的隐藏-再显示循环）。点桌面或其他
                // 应用仍照常自关
                let settings = app_for_watch.state.settings_hwnd.load(Ordering::SeqCst);
                let to_settings = settings != 0 && foreground == Some(settings);
                let cursor_outside = window_control::is_cursor_inside_window(hwnd)
                    .map(|inside| !inside)
                    .unwrap_or(false);
                if cursor_outside && !to_settings {
                    let app = app_for_watch.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        hide(&app, false);
                    });
                    return;
                }
                // 豁免时不得更新 was_foreground：边沿信号必须保持——
                // 否则本拍消费掉「失焦中」状态，前台再转移到别处（点
                // 桌面/其他应用）时不再触发边沿，窗口永不自关
                if to_settings {
                    continue;
                }
            }
            was_foreground = is_foreground;
        }
    });
}

// 会话与回调在此装配，查询状态只在事件循环访问。
mod actions;
mod filters;
mod geometry;
mod query;
mod rows;

use actions::*;
use filters::*;
use geometry::*;
use query::*;
use rows::*;

pub(crate) use actions::{paste_index, request_delete};
pub(crate) use query::{notify_clips_changed, refresh_after_editor};
#[cfg(test)]
pub(crate) use rows::make_row;
pub(crate) use rows::{refresh_copy, refresh_thumbnails};

struct SearchRequest {
    app: App,
    query: SearchQuery,
    seq: u64,
    cancel_epoch: u64,
    append: bool,
    reload_filters: bool,
}

#[derive(Default)]
struct QueryState {
    /// 已生效（防抖后）进入查询的关键词
    keyword: String,
    /// 0=全部类型 2=文本 3=图片 4=文件；收藏为独立条件
    filter: u32,
    favorited_only: bool,
    /// 文本用途细分筛选（仅 filter==2 时参与查询）：
    /// 0=全部 1=普通 2=链接 3=代码 4=路径
    text_kind: u32,
    source_app: Option<String>,
    /// 标签筛选（原始大小写，AND 语义）
    tags: Vec<String>,
    /// 读取失败时保留筛选意图，下次首页查询先重读词汇。
    reload_filters: bool,
    /// 已加载条数（分页游标）
    offset: u32,
    total: u32,
    has_more: bool,
    fetching: bool,
    fetching_next: bool,
    /// 失效在途响应：会话重置/新查询使旧回调丢弃
    seq: u64,
    query_running: bool,
    queued_query: Option<SearchRequest>,
}

impl QueryState {
    fn reset_session(&mut self) {
        // 代际不能归零；旧会话的在途响应仍可能在新会话首个查询后返回。
        *self = Self {
            seq: self.seq + 1,
            query_running: self.query_running,
            ..Self::default()
        };
    }

    fn select_filter(&mut self, filter: u32) {
        if filter == 1 {
            self.favorited_only = !self.favorited_only;
        } else {
            self.filter = filter;
            if filter != 2 {
                self.text_kind = 0;
            }
        }
    }

    fn discard_pages(&mut self) {
        self.seq += 1;
        self.queued_query = None;
        self.offset = 0;
        self.total = 0;
        self.has_more = false;
        self.fetching = false;
        self.fetching_next = false;
    }

    fn enqueue(&mut self, request: SearchRequest) -> Option<SearchRequest> {
        if self.query_running {
            self.queued_query = Some(request);
            return None;
        }
        self.query_running = true;
        Some(request)
    }

    fn finish_query(&mut self) -> Option<SearchRequest> {
        let next = self.queued_query.take();
        self.query_running = next.is_some();
        next
    }
}

thread_local! {
    static QUERY: RefCell<QueryState> = RefCell::new(QueryState::default());
    /// 关键词防抖定时器（restartable：覆盖即停旧计时）
    static CANCEL_DEBOUNCE: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    static SELECTED_ID: RefCell<Option<String>> = const { RefCell::new(None) };
    static ARMED_DELETE: RefCell<Option<String>> = const { RefCell::new(None) };
    static DELETE_TOKEN: Cell<u64> = const { Cell::new(0) };
    static LAST_HEIGHT: Cell<f32> = const { Cell::new(0.0) };
    // 开窗起步基线：只记「默认视图」（无关键词/筛选/标签，会话重置后
    // 必然回到的形态）落地后的高度。任何会话内收缩态——筛选空态、
    // 少结果、关键词命中几条——都不代表下次开窗的终态，记入基线会让
    // 重开先见矮窗、依赖落地后再涨一次
    static OPEN_BASE_HEIGHT: Cell<f32> = const { Cell::new(0.0) };
    static ALLOW_SHRINK: Cell<bool> = const { Cell::new(false) };
}

/* ───────────────── 条目动作 ───────────────── */

/// 挂 Win11 材质并回写门控（策略在 overlay::apply_material 统一）
fn apply_material(app: &App, win: &SearchWindow, hwnd: isize) {
    win.set_material_active(overlay::apply_material(app, hwnd));
}

/* ───────────────── 悬停预览（全类型条目）───────────────── */

pub fn search_is_active(app: &App) -> bool {
    app.state.is_search_active()
}

pub fn row_hover(app: &App, index: usize, mouse_x: f32, mouse_y: f32) {
    if !app.state.is_search_active() {
        return;
    }
    // 所有类型都出悬浮预览：文本/文件给全文，图片给大图（tooltip.rs 按类型分流）
    let Some(item) = app.state.search_item_at(index) else {
        return;
    };
    let hwnd = app.state.search_hwnd.load(Ordering::SeqCst);
    if hwnd == 0 {
        return;
    }
    let host = HoverHost {
        hwnd,
        is_active: search_is_active,
    };
    tooltip::schedule_with(app, host, item, mouse_x, mouse_y);
}

pub fn hover_left(app: &App) {
    tooltip::cancel(app);
}

/// 加载失败重试：按当前关键词/筛选重查
pub fn retry(app: &App) {
    if app
        .search
        .upgrade()
        .is_some_and(|win| win.get_page_failed())
    {
        fetch_next(app);
    } else if app
        .search
        .upgrade()
        .is_some_and(|win| win.get_load_failed())
    {
        run_query(app);
    }
}

/// Ctrl+E / 编辑按钮：打开编辑器（搜索窗停屏、会话让位，关闭后
/// 原样恢复选中与关键词；对齐旧版 SEARCH_EDIT_ITEM_EVENT）
pub fn edit_requested(app: &App, index: usize) {
    let Some(item) = app.state.search_item_at(index) else {
        return;
    };
    crate::editor::open_from_search(app, item.id.clone());
}

/* ───────────────── 回调装配 ───────────────── */

/// 搜索窗口回调绑定（main 装配期调用一次）
/// Slint 事件文本 → 规范键名（与设置页录制端同名）。特殊键取 Slint 的
/// 控制字符/私有区码位（i-slint-common key_codes 表）；非单字符文本
/// （IME 组合串等）不参与会话匹配
fn event_key_name(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some(match ch {
        '\u{0008}' => "Backspace".to_string(),
        '\u{0009}' => "Tab".to_string(),
        '\u{000a}' => "Enter".to_string(),
        '\u{001b}' => "Escape".to_string(),
        '\u{007f}' => "Delete".to_string(),
        '\u{0020}' => "Space".to_string(),
        '\u{F700}' => "Up".to_string(),
        '\u{F701}' => "Down".to_string(),
        '\u{F702}' => "Left".to_string(),
        '\u{F703}' => "Right".to_string(),
        '\u{F727}' => "Insert".to_string(),
        '\u{F729}' => "Home".to_string(),
        '\u{F72B}' => "End".to_string(),
        '\u{F72C}' => "PageUp".to_string(),
        '\u{F72D}' => "PageDown".to_string(),
        ',' => "Comma".to_string(),
        '.' => "Period".to_string(),
        '/' => "Slash".to_string(),
        '`' => "`".to_string(),
        c if c.is_ascii_alphanumeric() => c.to_ascii_uppercase().to_string(),
        _ => return None,
    })
}

/// 会话键解析（窗口 capture 阶段调用）：按当前设置的键位精确匹配
/// （键名忽略大小写、修饰键集合一致），返回动作码：
/// 0=无 1=向上 2=向下 3=上屏 4=默认次级动作 5=编辑 6=收藏 7=关闭 8=删除 9=更多动作
fn resolve_session_action(
    settings: &UserSetting,
    text: &str,
    ctrl: bool,
    alt: bool,
    shift: bool,
    win: bool,
) -> i32 {
    let Some(name) = event_key_name(text) else {
        return 0;
    };
    let keys = &settings.session_keys;
    let matches = |combo_text: &str| {
        parse_session_combo(combo_text).is_some_and(|combo| {
            combo.key.eq_ignore_ascii_case(&name)
                && combo.ctrl == ctrl
                && combo.alt == alt
                && combo.shift == shift
                && combo.win == win
        })
    };
    if matches(&keys.navigate_up) {
        1
    } else if matches(&keys.navigate_down) {
        2
    } else if matches(&keys.confirm) {
        3
    } else if matches(&keys.confirm_as_file) {
        4
    } else if matches(&keys.open_editor) {
        5
    } else if matches(&keys.toggle_favorite) {
        6
    } else if matches(&keys.dismiss) {
        7
    } else if matches(&keys.delete_entry) {
        8
    } else if matches(&keys.open_actions) {
        9
    } else {
        0
    }
}

pub fn wire(app: &App) {
    let Some(win) = app.search.upgrade() else {
        return;
    };
    crate::batch::wire(app, &win);
    let undo_app = app.clone();
    win.on_undo_delete(move || crate::undo_delete::restore(&undo_app));

    // 让位给编辑器后到停屏之前的输入过滤
    crate::editor::guard_yielded_source(win.window(), app, 1);

    // 搜索框
    {
        let app_cb = app.clone();
        win.on_keyword_edited(move |_text| {
            keyword_edited(&app_cb);
        });
    }
    {
        let app_cb = app.clone();
        win.on_clear_keyword(move || {
            clear_keyword(&app_cb);
        });
    }
    {
        let app_cb = app.clone();
        win.on_filter_selected(move |filter| {
            filter_selected(&app_cb, filter);
        });
    }
    {
        let app_cb = app.clone();
        win.on_text_kind_selected(move |kind| {
            text_kind_selected(&app_cb, kind);
        });
    }
    {
        let app_cb = app.clone();
        win.on_source_toggled(move |source| {
            let Some(win) = app_cb.search.upgrade() else {
                return;
            };
            let selected = (win.get_active_source() != source).then(|| source.to_string());
            win.set_active_source(selected.as_deref().unwrap_or_default().into());
            QUERY.with(|state| state.borrow_mut().source_app = selected);
            run_changed_query(&app_cb);
        });
    }
    {
        let app_cb = app.clone();
        win.on_tag_toggled(move |index| {
            tag_toggled(&app_cb, index.max(0) as usize);
        });
    }
    {
        let app_cb = app.clone();
        win.on_clear_filters(move || {
            clear_filters(&app_cb);
        });
    }
    {
        let app_cb = app.clone();
        win.on_retry_clicked(move || {
            retry(&app_cb);
        });
    }
    {
        let app_cb = app.clone();
        win.on_resume_monitoring_clicked(move || {
            crate::settings::set_monitoring_paused(&app_cb, false);
        });
    }

    // 行交互
    {
        let app_cb = app.clone();
        win.on_row_clicked(move |index| {
            let index = index.max(0) as usize;
            set_selected(&app_cb, index);
            if crate::batch::select(&app_cb, index) {
                return;
            }
            // 单击触发模式：点击即上屏（双击模式的两次 click 也会到达，
            // 但首次 click 已结束会话，不会双重上屏）。挂起态（键盘已交给
            // 速贴面板）跳过，避免破坏进行中的速贴会话
            let suspended = app_cb
                .with_search(|win| win.get_input_suspended())
                .unwrap_or(false);
            if !suspended && app_cb.state.current_settings().paste_trigger == PasteTrigger::Click {
                paste_index(&app_cb, index, false);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_row_double_clicked(move |index| {
            if crate::batch::active() {
                return;
            }
            paste_index(&app_cb, index.max(0) as usize, false);
        });
    }
    {
        let app_cb = app.clone();
        win.on_row_hover(move |index, x, y| {
            row_hover(&app_cb, index.max(0) as usize, x, y);
        });
    }
    {
        let app_cb = app.clone();
        win.on_row_hover_left(move || {
            hover_left(&app_cb);
        });
    }
    // 图标按钮静态提示（悬浮气泡 simple 模式，锚点=按钮下方）
    {
        let app_cb = app.clone();
        win.on_button_hint(move |text, x, y| {
            let hwnd = app_cb.state.search_hwnd.load(Ordering::SeqCst);
            if hwnd == 0 {
                return;
            }
            let host = HoverHost {
                hwnd,
                is_active: search_is_active,
            };
            tooltip::schedule_static(&app_cb, host, text.to_string(), x, y);
        });
    }
    {
        let app_cb = app.clone();
        win.on_button_hint_left(move || {
            hover_left(&app_cb);
        });
    }
    // 行级按钮动作：一律按发起行号作用（悬停行与选中行同款按钮）
    {
        let app_cb = app.clone();
        win.on_action_paste(move |index| {
            paste_index(&app_cb, index.max(0) as usize, false);
        });
    }
    // ── 「更多动作」菜单 ──
    {
        let app_cb = app.clone();
        win.on_action_menu_requested(move |row, x, y| {
            open_actions_menu(&app_cb, row.max(0) as usize, x, y);
        });
    }
    {
        let app_cb = app.clone();
        win.on_action_menu_move(move |delta| {
            move_actions_menu(&app_cb, delta);
        });
    }
    {
        let app_cb = app.clone();
        win.on_action_menu_confirm(move || {
            confirm_actions_menu(&app_cb);
        });
    }
    {
        let app_cb = app.clone();
        win.on_action_menu_dismiss(move || {
            close_actions_menu(&app_cb);
        });
    }
    {
        let app_cb = app.clone();
        win.on_action_menu_paste(move |action_index| {
            let row = app_cb
                .with_search(|win| win.get_actions_menu_row())
                .unwrap_or(-1);
            if row < 0 {
                return;
            }
            close_actions_menu(&app_cb);
            paste_menu_action(&app_cb, row as usize, action_index.max(0) as usize);
        });
    }
    {
        let app_cb = app.clone();
        win.on_action_edit(move |index| {
            edit_requested(&app_cb, index.max(0) as usize);
        });
    }
    {
        let app_cb = app.clone();
        win.on_action_toggle_favorite(move |index| {
            toggle_favorite(&app_cb, index.max(0) as usize);
        });
    }
    {
        let app_cb = app.clone();
        win.on_action_delete(move |index| {
            request_delete(&app_cb, index.max(0) as usize);
        });
    }

    // 键盘会话（capture 阶段拦截）：键位判定统一在 Rust 侧按当前设置
    // 解析（自定义会话键），窗口只按返回的动作码分发
    {
        let app_cb = app.clone();
        win.on_resolve_session_action(move |text, ctrl, alt, shift, meta| {
            let settings = app_cb.state.current_settings();
            resolve_session_action(&settings, &text, ctrl, alt, shift, meta)
        });
    }
    {
        let app_cb = app.clone();
        win.on_key_navigate_up(move || {
            navigate(&app_cb, true);
        });
    }
    {
        let app_cb = app.clone();
        win.on_key_navigate_down(move || {
            navigate(&app_cb, false);
        });
    }
    {
        let app_cb = app.clone();
        win.on_key_paste(move |secondary| {
            paste_selected(&app_cb, secondary);
        });
    }
    {
        let app_cb = app.clone();
        win.on_key_edit(move || {
            edit_requested(&app_cb, selected_index(&app_cb));
        });
    }
    {
        let app_cb = app.clone();
        win.on_key_toggle_favorite(move || {
            toggle_favorite(&app_cb, selected_index(&app_cb));
        });
    }
    {
        let app_cb = app.clone();
        win.on_key_delete(move || {
            request_delete(&app_cb, selected_index(&app_cb));
        });
    }
    {
        let app_cb = app.clone();
        win.on_key_close(move || {
            // Esc 是键盘路径，关闭时前台在搜索窗自己手上，停屏后键盘焦点
            // 须显式还给会话目标（对齐旧壳 hideSearch 恒走 restore_target）；
            // 失焦自关不经此回调——用户点击处已持有前台，无需抢回
            hide(&app_cb, true);
        });
    }

    // 触底预载 / 高度棘轮 / 头部拖拽
    {
        let app_cb = app.clone();
        win.on_filter_panel_toggled(move || {
            sync_height();
            apply_height(&app_cb);
        });
    }
    {
        let app_cb = app.clone();
        win.on_thumbnail_needed(move |index| {
            if app_cb.state.is_search_active() {
                if let Some(item) = app_cb.state.search_item_at(index as usize) {
                    ensure_thumbnails(&app_cb, std::slice::from_ref(&item));
                }
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_near_bottom(move || {
            if app_cb
                .search
                .upgrade()
                .is_some_and(|win| !win.get_page_failed())
            {
                fetch_next(&app_cb);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_heights_changed(move || {
            heights_changed(&app_cb);
        });
    }
    {
        let app_cb = app.clone();
        win.on_drag_started(move || {
            drag_started(&app_cb);
        });
    }
    {
        let app_cb = app.clone();
        win.on_drag_moved(move || {
            drag_moved(&app_cb);
        });
    }
    {
        let app_cb = app.clone();
        win.on_drag_finished(move || {
            drag_finished(&app_cb);
        });
    }
}

/* ───────────────── 单元测试 ───────────────── */

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "search_benchmark.rs"]
mod benchmark;

/* ───────────────── L2 无头 UI 测试 ───────────────── */

/// 测试临时目录回收：Drop 时整体删除（覆盖 panic unwind 路径）
#[cfg(test)]
struct TempDirGuard(std::path::PathBuf);

#[cfg(test)]
impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        loop {
            let suffix = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("{prefix}-{}-{suffix}", std::process::id()));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("创建隔离目录失败：{}: {error}", dir.display()),
            }
        }
    }
}

#[cfg(test)]
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
pub(crate) mod scroll_reset_tests;

#[cfg(test)]
pub(crate) mod page_append_tests;

#[cfg(test)]
pub(crate) mod height_ratchet_tests;

#[cfg(test)]
pub(crate) mod refresh_after_editor_tests;

#[cfg(test)]
pub(crate) mod filter_scroll_tests;

#[cfg(test)]
pub(crate) mod action_menu_tests;
