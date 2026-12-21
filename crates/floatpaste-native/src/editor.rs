//! 编辑窗口：条目文本编辑、标签管理、删除与返回流程。
//!
//! 对齐旧版 EditorShell.tsx / tagEditor.tsx / keyboard.ts 与
//! WindowCoordinator 的 open_editor_from_* / hide_editor_and_restore_source：
//! - 速贴入口：收起面板（保留目标窗口会话），关闭后无激活恢复会话
//! - 搜索入口：隐藏窗口但不清理列表状态，关闭后原样恢复选中与滚动
//! - 文本保存走 ClipService::update_text（归一化 + 落库 + FTS 同步）
//! - 标签全量替换走 TagService::set_item_tags（NOCASE 去重与规范对齐）

mod draft_history;
mod text_cleanup;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::time::Duration;

use slint::winit_030::{winit::event::WindowEvent, EventResult, WinitWindowAccessor};
use slint::{ComponentHandle, Model, VecModel};
use tracing::{info, warn};

use floatpaste_core::domain::clip_item::{ClipItemDetail, TextKind};
use floatpaste_core::domain::error::AppError;
use floatpaste_core::platform::windows::active_app::ActiveAppResolver;
use floatpaste_core::platform::windows::picker_position::{
    work_area_from_point, ScreenPoint, ScreenRect,
};
use floatpaste_core::platform::windows::window_control;
use floatpaste_core::services::clip_display::format_file_size;
use floatpaste_core::services::clip_service::ClipService;
use floatpaste_core::services::picker_position_service::center_in_work_area;
use floatpaste_core::services::tag_service::{TagService, MAX_TAGS_PER_ITEM, MAX_TAG_NAME_LEN};
use floatpaste_core::services::time_format::format_relative_time_or_unused;

use crate::app::App;
use crate::app_state::{EditorSession, TargetSession};
use crate::overlay;
use crate::picker;
use crate::search;
use crate::thumbnails;
use crate::tooltip::HoverHost;
use crate::win32_ext;
use crate::{EditorCleanup, EditorTagSuggestion, EditorWindow};
use draft_history::{DraftHistory, Selection};

const NOTICE_TIMEOUT_MS: u64 = 3000;
const DELETE_ARM_TIMEOUT_MS: u64 = 3000;
const MAX_SUGGESTIONS: usize = 8;
const DEFAULT_EDITOR_SIZE: slint::LogicalSize = slint::LogicalSize::new(800.0, 600.0);
const REVEAL_TIMEOUT: Duration = Duration::from_secs(2);

pub fn assemble_window(win: &EditorWindow) -> Option<isize> {
    let hwnd = overlay::silent_assemble_content(win)?;
    win32_ext::install_resize_border(hwnd);
    win.window().on_winit_window_event(move |window, event| {
        if matches!(event, WindowEvent::RedrawRequested) {
            prepare_reveal_frame(window, hwnd);
        }
        EventResult::Propagate
    });
    Some(hwnd)
}

struct PendingReveal {
    app: App,
    hwnd: isize,
    timeout: slint::Timer,
    after_frame: slint::Timer,
}

thread_local! {
    static DRAFT_HISTORY: RefCell<DraftHistory> = RefCell::default();
    static NOTICE_TOKEN: Cell<u64> = const { Cell::new(0) };
    static DELETE_TOKEN: Cell<u64> = const { Cell::new(0) };
    static DELETE_ARMED: Cell<bool> = const { Cell::new(false) };
    /// 全部标签缓存（name, item_count）：建议浮层的数据源
    static ALL_TAGS: RefCell<Vec<(String, u32)>> = const { RefCell::new(Vec::new()) };
    static PENDING_REVEAL: RefCell<Option<PendingReveal>> = const { RefCell::new(None) };
    /// 编辑窗显露后延后执行的来源窗口停屏（见 schedule_source_park）
    static PENDING_PARK: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    /// 编辑窗口本会话位置记忆（物理像素），须在停屏前读取暂存。
    /// 仅在同屏唤起时生效——跨屏唤起跟宿主屏走，首开（None）落在宿主
    /// 所在屏工作区中央，见 resolve_target_position
    static LAST_POSITION: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
    static LAST_SIZE: Cell<slint::LogicalSize> = const { Cell::new(DEFAULT_EDITOR_SIZE) };
}

fn remember_window_size(hwnd: isize, scale: f32) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowPlacement, WINDOWPLACEMENT};

    // 普通尺寸由 Windows 保留，最大化或最小化关闭时也能读取。
    let mut placement = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    if let Err(error) = unsafe { GetWindowPlacement(HWND(hwnd as *mut _), &mut placement) } {
        warn!("读取编辑窗口普通尺寸失败: {error}");
        return;
    }
    let rect = placement.rcNormalPosition;
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    if width > 0 && height > 0 {
        LAST_SIZE.set(slint::LogicalSize::new(
            width as f32 / scale,
            height as f32 / scale,
        ));
    }
}

/// 宿主锚点：宿主窗口在停屏/隐藏**前**捕获的物理中心与 DPI。
/// 速贴的「隐藏」是平移到 (-32000,-32000) 停屏，隐藏后取 rect 只会得到
/// 屏外坐标——定位必须用停屏前的锚点。中心用于定位宿主所在显示器，
/// DPI 用于把编辑窗口的逻辑尺寸换算成该屏物理像素
struct HostAnchor {
    center: (i32, i32),
    dpi: f32,
}

fn host_anchor(hwnd: isize) -> Option<HostAnchor> {
    if hwnd <= 0 {
        return None;
    }
    let rect = win32_ext::physical_rect(hwnd)?;
    let dpi = win32_ext::window_dpi(hwnd).max(96) as f32 / 96.0;
    Some(HostAnchor {
        center: ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2),
        dpi,
    })
}

/// 编辑窗上屏位置决策：同屏记忆优先，否则宿主屏工作区居中。
/// `memory_area` 是记忆点所在工作区——屏外点按最近屏也能查到工作区，
/// 须再作区内判断才拦得下停屏坐标；`anchor` 为 (宿主屏工作区, 窗口
/// 物理宽, 高)。记忆与宿主不同屏时弃用（跟注意力所在屏走，不让另一块
/// 屏的历史位置绑架本次唤起）；宿主信息缺失时不做屏匹配，记忆保底；
/// 两者皆无 → None（保持停屏）
fn resolve_target_position(
    memory: Option<(i32, i32)>,
    memory_area: Option<ScreenRect>,
    anchor: Option<(ScreenRect, i32, i32)>,
) -> Option<(i32, i32)> {
    let memory = memory.filter(|&(x, y)| {
        let Some(area) = memory_area else {
            return false;
        };
        let in_area = x >= area.left && x < area.right && y >= area.top && y < area.bottom;
        in_area && anchor.map_or(true, |(a, _, _)| a == area)
    });
    memory.or_else(|| {
        anchor.map(|(area, width, height)| {
            let point = center_in_work_area(area, width, height);
            (point.x, point.y)
        })
    })
}

// ── 打开入口 ──────────────────────────────────────────────

/// 清除历史进行中或会话锁定时不开编辑器。须在来源窗口让位之前判定：
/// 否则面板/搜索窗收了会话却没有编辑窗接管
fn editor_blocked(app: &App) -> bool {
    app.settings
        .upgrade()
        .is_some_and(|win| win.get_clear_history_busy())
        || app.core().session_locked()
}

/// 速贴面板 Ctrl+E：面板收口会话但留屏到编辑窗上屏之后（不还原前台，
/// 编辑器接管），打开编辑器
pub fn open_from_picker(app: &App, item_id: String) {
    if editor_blocked(app) {
        return;
    }
    let target = app.state.picker_session();
    // 锚点须在停屏前捕获：面板停屏后取 rect 只剩屏外坐标
    let anchor = host_anchor(app.state.picker_hwnd.load(Ordering::SeqCst));
    picker::defer_for_editor(app);
    show_editor(
        app,
        EditorSession {
            item_id,
            session_id: target.session_id,
            return_to: 0,
            target_window_hwnd: target.target_window_hwnd,
            target_focus_hwnd: target.target_focus_hwnd,
        },
        anchor,
    );
}

/// 搜索窗口 Ctrl+E / 铅笔按钮：结束激活、窗口留屏（保留列表状态），打开编辑器
pub fn open_from_search(app: &App, item_id: String) {
    if editor_blocked(app) {
        return;
    }
    let target = app.state.search_session();
    let anchor = host_anchor(app.state.search_hwnd.load(Ordering::SeqCst));
    search::defer_for_editor(app);
    show_editor(
        app,
        EditorSession {
            item_id,
            session_id: target.session_id,
            return_to: 1,
            target_window_hwnd: target.target_window_hwnd,
            target_focus_hwnd: None,
        },
        anchor,
    );
}

/// 引导键帽按当前"编辑内容"会话键注入（无会话态的键位提示不可写死，
/// 会话键在设置中可自定义）
pub(crate) fn refresh_copy(app: &App) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let value = app.state.current_settings().session_keys.open_editor;
    let parts = crate::settings::parts_vec(&value);
    win.set_edit_key_parts(slint::ModelRc::new(slint::VecModel::from(parts)));
}

fn show_editor(app: &App, session: EditorSession, anchor: Option<HostAnchor>) {
    if editor_blocked(app) {
        return;
    }
    // 重开会换掉编辑会话。换了来源时没人再停上一个来源，而让位过滤随会话
    // 解除：趁会话还没换，把仍在让位的旧来源停掉，并丢弃它的延后停屏
    if app
        .state
        .editor_session()
        .is_some_and(|previous| previous.return_to != session.return_to)
    {
        PENDING_PARK.with_borrow_mut(|slot| *slot = None);
        park_source(app);
    }
    cancel_reveal();
    app.state.set_editor_session(Some(session.clone()));
    // 来源窗口已让位但留屏（见 open_from_*）：开不了编辑器时把它的会话接回来
    let Some(win) = app.editor.upgrade() else {
        warn!(
            session_id = session.session_id,
            "编辑窗口尚未就绪，无法打开编辑器"
        );
        hide_and_restore_source(app);
        return;
    };
    refresh_copy(app);
    let hwnd = app.state.editor_hwnd.load(Ordering::SeqCst);
    if hwnd == 0 {
        warn!(
            session_id = session.session_id,
            "编辑窗口 HWND 尚未就绪，无法打开编辑器"
        );
        hide_and_restore_source(app);
        return;
    }
    // 上次若在来源停屏前关闭，编辑窗带着置顶位停屏；置顶只为压住留屏的来源
    if window_control::is_topmost(hwnd) {
        window_control::set_window_not_topmost_no_activate(hwnd);
    }

    reset_delete_arm(&win);
    // 用停屏位置的缩放比例预设尺寸；移至异 DPI 显示器时由 winit 调整。
    // 定位则按目标屏的缩放比例折算，首帧在最终位置准备。
    let size = LAST_SIZE.get();
    let scale = win.window().scale_factor();
    let width_px = (size.width * scale).round() as i32;
    let height_px = (size.height * scale).round() as i32;
    window_control::set_window_size_no_activate(hwnd, width_px, height_px);
    // 位置先只计算：内容就绪并遮住窗口之后，才能移动到目标位置准备首帧。
    let memory = LAST_POSITION.get();
    let memory_area = memory.and_then(|(x, y)| work_area_from_point(ScreenPoint { x, y }).ok());
    let anchor = anchor.and_then(|anchor| {
        let area = work_area_from_point(ScreenPoint {
            x: anchor.center.0,
            y: anchor.center.1,
        })
        .ok()?;
        let width = (size.width * anchor.dpi).round() as i32;
        let height = (size.height * anchor.dpi).round() as i32;
        Some((area, width, height))
    });
    let target = resolve_target_position(memory, memory_area, anchor);
    // 无可用位置：编辑窗口保持停屏，来源窗口接回会话
    let Some((x, y)) = target else {
        warn!("编辑窗口无可用位置，返回来源窗口");
        hide_and_restore_source(app);
        return;
    };
    // 先加载数据，再在屏外恢复可见性，让事件循环布局与渲染新内容。
    load_session(app, &win, &session.item_id);
    info!(session_id = session.session_id, item_id = %session.item_id, "打开 Editor");

    // softbuffer 在屏外 BitBlt 不能保证完整客户区落到 DWM 表面。
    // 先 cloak 遮住窗口，在最终位置渲染，准备后再显露并抢前台。
    if let Err(error) = win32_ext::set_window_cloaked(hwnd, true) {
        warn!("编辑窗口首帧遮罩失败: {error}");
        hide_and_restore_source(app);
        return;
    }
    win32_ext::set_window_visible(hwnd, true);
    win.set_is_maximized(window_control::is_window_maximized(hwnd));
    win.set_material_active(overlay::apply_material(app, hwnd));
    win.window()
        .set_position(slint::PhysicalPosition::new(x, y));
    let pending = PendingReveal {
        app: app.clone(),
        hwnd,
        timeout: slint::Timer::default(),
        after_frame: slint::Timer::default(),
    };
    let app = app.clone();
    pending
        .timeout
        .start(slint::TimerMode::SingleShot, REVEAL_TIMEOUT, move || {
            if !app.core().is_quitting() && app.state.editor_session().is_some() {
                warn!("编辑窗口等待首帧重绘超时");
                close_editor(&app, "reveal_timeout");
            } else {
                cancel_reveal();
            }
        });
    PENDING_REVEAL.set(Some(pending));
    request_reveal_frame(win.window());
}

fn request_reveal_frame(window: &slint::Window) {
    // 窗口刚恢复可见时可能还留有停屏期的 Slint 重绘请求，直接唤起 winit。
    window.with_winit_window(|window| window.request_redraw());
}

fn prepare_reveal_frame(window: &slint::Window, hwnd: isize) {
    PENDING_REVEAL.with_borrow(|slot| {
        let Some(pending) = slot.as_ref().filter(|pending| pending.hwnd == hwnd) else {
            return;
        };
        let size = window.size();
        if win32_ext::client_size(hwnd) != Some(size) {
            request_reveal_frame(window);
            return;
        }
        let scale = window.scale_factor();
        win32_ext::mark_full_repaint(window, size);
        let app = pending.app.clone();
        // 过滤器返回后 Slint 在同一个 RedrawRequested 中同步绘制。
        // 下一轮事件循环再解除遮罩，让整帧在窗口仍遮住时提交。
        pending
            .after_frame
            .start(slint::TimerMode::SingleShot, Duration::ZERO, move || {
                let Some(win) = app.editor.upgrade() else {
                    cancel_reveal();
                    return;
                };
                if app.core().is_quitting() || app.state.editor_session().is_none() {
                    cancel_reveal();
                    return;
                }
                if win32_ext::client_size(hwnd) != Some(size)
                    || win.window().scale_factor() != scale
                {
                    request_reveal_frame(win.window());
                    return;
                }
                reveal_editor(&app, &win, hwnd);
            });
    });
}

fn reveal_editor(app: &App, win: &EditorWindow, hwnd: isize) {
    // softbuffer 在事件循环线程用 GDI 提交，解除遮罩前提交该线程的绘制批次。
    if !unsafe { windows::Win32::Graphics::Gdi::GdiFlush() }.as_bool() {
        warn!("编辑窗口首帧 GDI 提交失败");
        close_editor(app, "reveal_failed");
        return;
    }
    // 画面与遮罩变更经不同通道送达桌面合成器：紧挨着解除时偶发遮罩
    // 先生效、画面晚一帧才合成，露出整窗空壳。等一帧合成再显露。
    win32_ext::wait_for_composition();
    if let Err(error) = win32_ext::set_window_cloaked(hwnd, false) {
        warn!("编辑窗口首帧显露失败: {error}");
        close_editor(app, "reveal_failed");
        return;
    }
    cancel_reveal();
    // 编辑窗要到被提到顶部之后隔 1–3 帧才上屏。留屏的来源窗口是置顶
    // 窗口，普通带里压不到它上面：先临时进置顶带，上屏时才盖得住来源。
    // 须在取前台之前——前台切换会被目标应用的线程拖住，其间编辑窗就上屏了
    window_control::set_window_topmost_no_activate(hwnd);
    // 从速贴打开时前台仍在目标应用；沿用绕过前台锁的获取方式。
    if !ActiveAppResolver::force_foreground_window(hwnd) {
        warn!("编辑窗口获取前台失败");
    }
    // 取前台失败时的兜底会把窗口回落普通带，补回置顶带
    if !window_control::is_topmost(hwnd) && !window_control::set_window_topmost_no_activate(hwnd) {
        warn!("编辑窗口临时置顶失败，上屏时压不住留屏的来源窗口");
    }
    overlay::schedule_caption_strip(hwnd);
    win.invoke_focus_root_scope();
    schedule_source_park(app, hwnd);
}

/// 来源窗口停屏的延后时长：60Hz 下三个刷新周期，从取前台返回后起算。
/// 实机逐帧取证 32 次中，编辑窗在取前台返回后 1–2 帧、最晚约 37ms 上屏。
/// 停屏晚于编辑窗上屏只是来源多停留几帧，早了才露出桌面，所以宁可偏长；
/// 更高刷新率下来源多停留几帧，不影响正确性
const SOURCE_PARK_DELAY: Duration = Duration::from_millis(50);

/// 来源窗口（速贴面板/搜索窗）在编辑窗显露之后停屏，编辑窗同时退出置顶带。
/// 来源此前一直留屏遮住首帧准备期——先撤会露出桌面（见各自的
/// defer_for_editor）。
///
/// 窗口停屏在下一帧生效，编辑窗却是被提到顶部之后隔 1–3 帧才上屏：跟着
/// 解除遮罩停屏，来源先消失而编辑窗未现，露出桌面。不能用 `DwmFlush` 等
/// 编辑窗上屏——解除遮罩之后每调用一次，上屏就被再推迟一个合成帧（实机
/// 逐帧取证）。这里不阻塞，回到事件循环，按 SOURCE_PARK_DELAY 延后。
/// 编辑窗此前被临时提到置顶带（见 reveal_editor），上屏时盖在来源上方，
/// 画面一步换成编辑窗——来源比编辑窗多出的边缘留到停屏才消失
fn schedule_source_park(app: &App, hwnd: isize) {
    let app = app.clone();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::SingleShot, SOURCE_PARK_DELAY, move || {
        PENDING_PARK.with_borrow_mut(|slot| *slot = None);
        park_source(&app);
        // 与来源停屏同批提交、同一帧生效，中间不出现只剩置顶编辑窗的画面
        if !window_control::set_window_not_topmost_no_activate(hwnd) {
            warn!("编辑窗口退出置顶带失败，将持续压住其它窗口");
        }
    });
    PENDING_PARK.with_borrow_mut(|slot| *slot = Some(timer));
}

/// 停屏留屏的来源窗口。延时期间来源若已被重新呼出，保持它在屏
fn park_source(app: &App) {
    let Some(session) = app.state.editor_session() else {
        return;
    };
    if !source_yielded(app, session.return_to) {
        return;
    }
    match session.return_to {
        0 => picker::park_for_editor(app),
        _ => search::park_for_editor(app),
    }
}

/// 来源窗口让位给编辑器后是否仍在等停屏：编辑会话属于它，而它自己的
/// 会话已结束。`return_to`：0=速贴面板，其余=搜索窗口
pub(crate) fn source_yielded(app: &App, return_to: u8) -> bool {
    let Some(session) = app.state.editor_session() else {
        return false;
    };
    session.return_to == return_to
        && match return_to {
            0 => !app.state.is_picker_active(),
            _ => !app.state.is_search_active(),
        }
}

/// 让位期间来源窗口仍停在屏上、点得到，焦点也要等编辑窗显露才被接走，
/// 而速贴的上屏入口与搜索窗的行点击都不校验激活态：此刻的按下、滚动与
/// 输入法提交等同它已经停屏，不得生效。释放照常放行，免得 Slint 的输入
/// 状态停在按下
pub(crate) fn source_yielded_input(app: &App, return_to: u8, event: &WindowEvent) -> bool {
    use slint::winit_030::winit::event::{ElementState, Ime, TouchPhase};

    source_yielded(app, return_to)
        && match event {
            WindowEvent::KeyboardInput { event, .. } => event.state == ElementState::Pressed,
            WindowEvent::MouseInput { state, .. } => *state == ElementState::Pressed,
            WindowEvent::Touch(touch) => touch.phase == TouchPhase::Started,
            WindowEvent::MouseWheel { .. } | WindowEvent::Ime(Ime::Commit(_)) => true,
            _ => false,
        }
}

/// 给来源窗口装上让位期间的输入过滤（判定见 [`source_yielded_input`]）
pub(crate) fn guard_yielded_source(window: &slint::Window, app: &App, return_to: u8) {
    let app = app.clone();
    window.on_winit_window_event(move |_, event| {
        if source_yielded_input(&app, return_to, event) {
            EventResult::PreventDefault
        } else {
            EventResult::Propagate
        }
    });
}

fn cancel_reveal() {
    // 丢弃回调、超时与所持会话；stop() 本身不会释放回调。
    PENDING_REVEAL.set(None);
    // 延后停屏一并丢弃：关闭、重开或退出后不能再停掉已恢复的来源窗口
    PENDING_PARK.with_borrow_mut(|slot| *slot = None);
}

fn sync_history_flags(win: &EditorWindow) {
    let (can_undo, can_redo) = DRAFT_HISTORY.with(|history| {
        let history = history.borrow();
        (history.can_undo(), history.can_redo())
    });
    win.set_can_undo(can_undo);
    win.set_can_redo(can_redo);
}

/// 载入条目详情并填充界面（同步读库：单条查询延迟可忽略，省去加载态）
fn load_session(app: &App, win: &EditorWindow, item_id: &str) {
    win.invoke_close_cleanup_menu();
    DRAFT_HISTORY.with(|history| history.borrow_mut().reset("".into()));
    sync_history_flags(win);
    win.set_is_text(false);
    win.set_has_html(false);
    win.set_monospace(false);
    win.set_draft_text("".into());
    win.set_saved_text("".into());
    win.set_item_missing(false);
    win.set_load_failed(false);
    win.set_error_text("".into());
    win.set_notice_text("".into());
    win.set_image_loading(false);
    win.set_image_failed(false);
    win.set_has_image(false);
    let detail = app.core().repository.get_item_detail(item_id);
    let detail = match detail {
        Ok(detail) => detail,
        Err(error) => {
            warn!("读取条目详情失败: {error}");
            win.set_has_session(true);
            match error {
                AppError::ItemNotFound => win.set_item_missing(true),
                _ => win.set_load_failed(true),
            }
            focus_loaded(win);
            return;
        }
    };

    win.set_has_session(true);
    win.set_item_missing(false);
    win.set_is_text(detail.r#type == "text");
    win.set_has_html(detail.has_html);
    win.set_monospace(detail.r#type == "text" && detail.text_kind == TextKind::Code);
    win.set_meta_source(
        detail
            .source_app
            .clone()
            .unwrap_or_else(|| "未知来源".into())
            .into(),
    );
    win.set_meta_time(
        format_relative_time_or_unused(
            detail
                .last_used_at
                .as_deref()
                .or(Some(detail.created_at.as_str())),
        )
        .into(),
    );
    win.set_meta_extra(build_meta_extra(&detail).into());

    if detail.r#type == "text" {
        let full = detail.full_text.clone();
        win.set_char_count(full.chars().count() as i32);
        // set-selection-offsets 要 UTF-8 字节偏移（Slint 内置语义），
        // Slint 侧拿不到字节长度（只有 character-count），由这里供给
        win.set_draft_byte_len(full.len() as i32);
        let draft: slint::SharedString = full.as_str().into();
        DRAFT_HISTORY.with(|history| history.borrow_mut().reset(draft.clone()));
        sync_history_flags(win);
        win.set_draft_text(draft);
        win.set_saved_text(full.into());
    } else {
        // 非文本条目：预览区只读，无草稿
        win.set_char_count(0);
        win.set_draft_text("".into());
        win.set_saved_text("".into());
        sync_history_flags(win);
    }

    // 图片大图：后台解码原始像素，事件循环侧构造 slint::Image
    if detail.r#type == "image" {
        // image-path 仅供「打开」按钮消费，shell_open 需要能独立存在的
        // 绝对路径；解码仍用库内相对原值（resolve 拒绝绝对路径）
        let absolute = detail
            .image_path
            .as_deref()
            .and_then(|p| app.core().image_storage.resolve_existing_image_path(p).ok())
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        win.set_image_path(absolute.into());
        load_image_preview(app, win, &detail);
    }
    let paths: Vec<slint::SharedString> =
        detail.file_paths.iter().map(|p| p.clone().into()).collect();
    win.set_file_paths(slint::ModelRc::new(std::rc::Rc::new(VecModel::from(paths))));

    set_tags_model(win, &detail.tags);
    refresh_all_tags(app);
    rebuild_suggestions_for(app, "");

    focus_loaded(win);
}

/// 焦点收尾（数据全部就绪后调用）：序号自增驱动文本编辑区 changed 重新
/// 聚焦并把光标置尾——自增必须在 draft/char-count 写入之后，changed 里
/// 读到的才是本条目值；同窗口再次打开时编辑区 init 不再执行，重开路径
/// 全靠这条链路。非文本/缺失条目没有输入框，焦点先落在窗口级 FocusScope
/// 接收 Esc/Ctrl+S，文本条目的输入框随后由编辑区 init/changed 抢走
fn focus_loaded(win: &EditorWindow) {
    win.set_session_seq(win.get_session_seq() + 1);
    win.invoke_focus_root_scope();
}

fn load_image_preview(app: &App, win: &EditorWindow, detail: &ClipItemDetail) {
    let Some(path) = detail.image_path.clone() else {
        win.set_image_failed(true);
        return;
    };
    win.set_image_loading(true);
    let core = app.core().clone();
    let app_cb = app.clone();
    let item_id = detail.id.clone();
    std::thread::spawn(move || {
        let raw = thumbnails::load_full_image_raw(&core, &path);
        let _ = slint::invoke_from_event_loop(move || {
            // 会话可能已切换条目或关闭：过期解码结果直接丢弃，避免覆盖
            // 后开条目的预览态（对齐 search.rs 的 still_selected 守卫）
            if !app_cb
                .state
                .editor_session()
                .is_some_and(|session| session.item_id == item_id)
            {
                return;
            }
            let Some(win) = app_cb.editor.upgrade() else {
                return;
            };
            win.set_image_loading(false);
            match raw.map(thumbnails::image_from_rgba) {
                Some(image) => {
                    win.set_image_preview(image);
                    win.set_has_image(true);
                }
                None => win.set_image_failed(true),
            }
        });
    });
}

/// 顶部元信息附加段：图片附尺寸，文件附个数与总大小
fn build_meta_extra(detail: &ClipItemDetail) -> String {
    let mut parts: Vec<String> = Vec::new();
    if detail.r#type == "image" {
        if let (Some(width), Some(height)) = (detail.image_width, detail.image_height) {
            parts.push(format!("{width} × {height}"));
        }
    }
    if detail.r#type == "file" && detail.file_count > 0 {
        parts.push(format!("{} 个文件", detail.file_count));
    }
    let size_bytes = if detail.r#type == "file" {
        detail.total_size.or(detail.file_size)
    } else {
        detail.file_size
    };
    if let Some(label) = format_file_size(size_bytes) {
        parts.push(label);
    }
    parts.join(" · ")
}

// ── 保存 / 关闭 / 删除 ────────────────────────────────────

pub fn text_edited(app: &App, text: &str) {
    if let Some(win) = app.editor.upgrade() {
        win.set_char_count(text.chars().count() as i32);
        win.set_draft_byte_len(text.len() as i32);
    }
}

fn apply_draft(app: &App, win: &EditorWindow, text: slint::SharedString, selection: Selection) {
    text_edited(app, text.as_str());
    win.set_draft_text(text);
    win.set_restore_anchor(selection.anchor);
    win.set_restore_cursor(selection.cursor);
    win.set_restore_selection_seq(win.get_restore_selection_seq() + 1);
}

fn cleanup_draft(app: &App, action: EditorCleanup, selection: Selection) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    if !win.get_is_text() || app.state.editor_session().is_none() || win.get_close_confirm_open() {
        return;
    }
    let draft = win.get_draft_text();
    let selected = selection.anchor != selection.cursor;
    let range = if selected {
        selection.anchor.min(selection.cursor) as usize
            ..selection.anchor.max(selection.cursor) as usize
    } else {
        0..draft.len()
    };
    let Some(text) = draft.get(range.clone()) else {
        return;
    };
    let Some(replacement) = text_cleanup::clean(action, text) else {
        show_notice(app, "无法合并这些 PowerShell 续行，请检查反引号和引号");
        return;
    };
    if replacement == text {
        return;
    }
    let (text, selection) = DRAFT_HISTORY.with(|history| {
        let mut history = history.borrow_mut();
        history.sync(draft.clone());
        history.replace(range, &replacement, selection, selected)
    });
    sync_history_flags(&win);
    apply_draft(app, &win, text, selection);
}

/// 光标移动（含载入置尾触发）：按 UTF-8 byte offset 计算行列写回底栏。
/// offset 由 Slint 侧从 TextInput 内部属性读出，异常值按边界钳制
fn cursor_moved(app: &App, text: &str, byte_offset: i32) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let (line, col) = cursor_line_col(text, byte_offset.max(0) as usize);
    win.set_cursor_line(line as i32);
    win.set_cursor_col(col as i32);
}

/// 行列计算（1 起）：列按字符数（中英文同权），offset 越界或落在
/// char 中间时向前钳到合法边界
fn cursor_line_col(text: &str, byte_offset: usize) -> (usize, usize) {
    let mut offset = byte_offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &text[..offset];
    let line = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let col = before[line_start..].chars().count() + 1;
    (line, col)
}

/// 用系统默认程序打开路径（图片预览「打开」按钮 / 文件路径行点击）。
/// 外部程序会抢走前台，属预期行为；失败以错误条提示
pub fn open_externally(app: &App, path: &str) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    if let Err(error) = floatpaste_core::platform::windows::shell_open::open_path(path) {
        warn!("打开路径失败: {error}");
        win.set_notice_text("".into());
        win.set_error_text("无法打开该文件".into());
    }
}

/// 文件条目：按行索引取路径打开
pub fn open_file_path_at(app: &App, index: usize) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let Some(path) = win.get_file_paths().row_data(index).map(|s| s.to_string()) else {
        return;
    };
    open_externally(app, &path);
}

// ── 按钮 tooltip（悬浮气泡 simple 模式，锚点=按钮下方）────

pub fn editor_is_active(app: &App) -> bool {
    // 编辑窗显示期间会话恒存在（close_editor 先清会话再还原来源）
    app.state.editor_session().is_some()
}

pub(crate) fn discard_history_view(app: &App) {
    cancel_reveal();
    DRAFT_HISTORY.with(|history| history.borrow_mut().reset("".into()));
    app.state.set_editor_session(None);
    if let Some(win) = app.editor.upgrade() {
        sync_history_flags(&win);
        win.set_has_session(false);
        win.invoke_close_cleanup_menu();
        win.set_draft_text("".into());
        win.set_saved_text("".into());
        win.set_image_path("".into());
        win.set_image_preview(slint::Image::default());
        win.set_file_paths(slint::ModelRc::default());
        win.set_tags(slint::ModelRc::default());
        win.set_tag_suggestions(slint::ModelRc::default());
        win.set_tag_input_text("".into());
        win.set_meta_source("".into());
        win.set_meta_extra("".into());
        win.set_meta_time("".into());
    }
    ALL_TAGS.with(|tags| tags.borrow_mut().clear());
}

fn button_hint(app: &App, text: &str, x: f32, y: f32) {
    // 活跃校验由 schedule_static 的定时器回调统一兜（host_active），
    // 此处不再重复守卫
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let Some(hwnd) = win32_ext::window_hwnd(&win) else {
        return;
    };
    let host = HoverHost {
        hwnd,
        is_active: editor_is_active,
    };
    crate::tooltip::schedule_static(app, host, text.to_string(), x, y);
}

pub fn save(app: &App) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    if !win.get_is_text() {
        return;
    }
    let Some(session) = app.state.editor_session() else {
        return;
    };
    let draft = win.get_draft_text().to_string();
    match ClipService::update_text(&app.core(), &session.item_id, &draft) {
        Ok(detail) => {
            win.set_has_html(detail.has_html);
            // 对齐旧版 markSaved(draftText)：草稿即视为已保存基线。
            // UI 侧 saved-text 必须同步回写，否则 is-dirty（draft!=saved）
            // 恒为真，保存后 Esc 仍会弹"未保存"确认框
            win.set_saved_text(draft.into());
            win.set_notice_text("".into());
            win.set_error_text("".into());
            refresh_lists(app);
        }
        Err(error) => {
            warn!("保存条目失败: {error}");
            win.set_notice_text("".into());
            win.set_error_text("保存失败，请重试".into());
        }
    }
}

/// 确认框"保存并关闭"：保存成功才关闭，失败留在编辑器（对齐旧版）
pub fn save_then_close(app: &App) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    if !win.get_is_text() {
        close_editor(app, "confirm_save_close");
        return;
    }
    save(app);
    // 保存失败时 error 条已展示且 saved 仍是旧值（dirty 保持），不关闭
    if !win.get_is_dirty() {
        close_editor(app, "confirm_save_close");
    }
}

pub fn request_close(app: &App) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    if win.get_is_dirty() {
        win.set_close_confirm_open(true);
        return;
    }
    close_editor(app, "request_close");
}

pub fn cancel_confirm(app: &App) {
    if let Some(win) = app.editor.upgrade() {
        win.set_close_confirm_open(false);
    }
}

pub fn close_editor(app: &App, source: &str) {
    let preparing = PENDING_REVEAL.with_borrow(Option::is_some);
    cancel_reveal();
    DRAFT_HISTORY.with(|history| history.borrow_mut().reset("".into()));
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    sync_history_flags(&win);
    // 关闭来源诊断：排查「编辑窗闪开即关」（打开后亚秒级返回速贴）
    info!(
        session_id = ?app.state.editor_session().map(|session| session.session_id),
        source,
        dirty = win.get_is_dirty(),
        "关闭 Editor"
    );
    win.set_close_confirm_open(false);
    win.invoke_close_cleanup_menu();
    win.set_error_text("".into());
    // 在停屏前读取几何，准备期取消不更新记忆。
    let hwnd = app.state.editor_hwnd.load(Ordering::SeqCst);
    let position = win.window().position();
    if !preparing && window_control::is_window_visible(hwnd) {
        remember_window_size(hwnd, win.window().scale_factor());
    }
    if !preparing && (position.x, position.y) != (-32000, -32000) {
        LAST_POSITION.set(Some((position.x, position.y)));
    }
    // 停屏：真隐藏（任务栏按钮与 Alt+Tab 随可见性消失）+ 平移屏外。
    // 不走 Slint hide——SLINT_DESTROY_WINDOW_ON_HIDE 下 hide 即销毁
    // winit 窗口，下次打开重建是首开无材质、透明首帧等问题的根源；
    // Win32 隐藏对 Slint 不可见，Slint 端保持「已显示」，表面内容有效
    win32_ext::set_window_visible(hwnd, false);
    win.window()
        .set_position(slint::PhysicalPosition::new(-32000, -32000));
    // winit 移动最大化窗口时会还原窗口，并可能重新带回可见样式。
    if window_control::is_window_visible(hwnd) {
        win32_ext::set_window_visible(hwnd, false);
    }
    if let Err(error) = win32_ext::set_window_cloaked(hwnd, false) {
        warn!("编辑窗口停屏后解除首帧遮罩失败: {error}");
    }
    hide_and_restore_source(app);
}

/// 标题栏 X 关闭：脏 → 弹确认框拦截；干净 → 放行隐藏（返回流程同上）
pub fn window_close_requested(app: &App) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    if win.get_is_dirty() {
        win.set_close_confirm_open(true);
        return;
    }
    close_editor(app, "titlebar_x");
}

pub fn delete_requested(app: &App) {
    let Some(session) = app.state.editor_session() else {
        return;
    };
    let armed = DELETE_ARMED.with(|slot| slot.get());
    if !armed {
        // 首次点击进入待确认态，3 秒未确认自动解除（对齐 useArmedConfirm）
        DELETE_ARMED.with(|slot| slot.set(true));
        let token = DELETE_TOKEN.with(|slot| {
            slot.set(slot.get() + 1);
            slot.get()
        });
        if let Some(win) = app.editor.upgrade() {
            win.set_delete_armed(true);
        }
        let app_cb = app.clone();
        slint::Timer::single_shot(Duration::from_millis(DELETE_ARM_TIMEOUT_MS), move || {
            if DELETE_TOKEN.with(|slot| slot.get()) != token {
                return;
            }
            DELETE_ARMED.with(|slot| slot.set(false));
            if let Some(win) = app_cb.editor.upgrade() {
                win.set_delete_armed(false);
            }
        });
        return;
    }

    DELETE_ARMED.with(|slot| slot.set(false));
    DELETE_TOKEN.with(|slot| slot.set(slot.get() + 1));
    if let Some(win) = app.editor.upgrade() {
        win.set_delete_armed(false);
    }
    match crate::undo_delete::delete(app, &session.item_id) {
        Ok(()) => {
            refresh_lists(app);
            close_editor(app, "deleted");
        }
        Err(error) => {
            warn!("删除条目失败: {error}");
            if let Some(win) = app.editor.upgrade() {
                win.set_notice_text("".into());
                win.set_error_text("删除失败，请重试".into());
            }
        }
    }
}

fn reset_delete_arm(win: &EditorWindow) {
    DELETE_ARMED.with(|slot| slot.set(false));
    DELETE_TOKEN.with(|slot| slot.set(slot.get() + 1));
    win.set_delete_armed(false);
}

/// 自绘标题栏拖拽手势（search 同款：begin/update/end 三段）
fn drag_started(app: &App) {
    let hwnd = app.state.editor_hwnd.load(Ordering::SeqCst);
    if hwnd != 0 {
        window_control::begin_window_gesture(hwnd, window_control::GestureMode::Move, 0, 0);
    }
}

fn drag_moved(app: &App) {
    let hwnd = app.state.editor_hwnd.load(Ordering::SeqCst);
    if hwnd != 0 {
        window_control::update_window_gesture(hwnd);
    }
}

fn drag_finished(app: &App) {
    let hwnd = app.state.editor_hwnd.load(Ordering::SeqCst);
    if hwnd != 0 {
        window_control::end_window_gesture(hwnd);
    }
}

fn hide_and_restore_source(app: &App) {
    let Some(session) = app.state.editor_session() else {
        return;
    };
    app.state.set_editor_session(None);
    match session.return_to {
        0 => picker::restore_after_editor(
            app,
            TargetSession {
                session_id: session.session_id,
                target_window_hwnd: session.target_window_hwnd,
                target_focus_hwnd: session.target_focus_hwnd,
            },
        ),
        _ => search::restore_after_editor(app),
    }
}

fn refresh_lists(app: &App) {
    // 两窗此时都可能处于失活态：走无条件的编辑后刷新
    picker::refresh_after_editor(app);
    search::refresh_after_editor(app);
}

#[allow(dead_code)]
fn show_notice(app: &App, text: &str) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    win.set_notice_text(text.into());
    let token = NOTICE_TOKEN.with(|slot| {
        slot.set(slot.get() + 1);
        slot.get()
    });
    let app_cb = app.clone();
    slint::Timer::single_shot(Duration::from_millis(NOTICE_TIMEOUT_MS), move || {
        if NOTICE_TOKEN.with(|slot| slot.get()) != token {
            return;
        }
        if let Some(win) = app_cb.editor.upgrade() {
            win.set_notice_text("".into());
        }
    });
}

// ── 标签编辑 ──────────────────────────────────────────────

pub fn tag_input_changed(app: &App, input: &str) {
    rebuild_suggestions_for(app, input);
}

/// 回车：浮层开着采纳高亮建议，否则按输入文本添加
pub fn tag_commit_add(app: &App) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    if win.get_tag_open() {
        let index = win.get_tag_active().max(0) as usize;
        tag_adopt(app, index);
        return;
    }
    let input = win.get_tag_input_text().to_string();
    add_tag(app, &input);
}

pub fn tag_adopt(app: &App, index: usize) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let suggestions = win.get_tag_suggestions();
    let Some(suggestion) = suggestions.row_data(index) else {
        return;
    };
    if suggestion.kind == 2 {
        // 已添加：仅清空输入，不重复提交（对齐 adoptSuggestion exists）
        win.set_tag_input_text("".into());
        return;
    }
    add_tag(app, &suggestion.name);
}

pub fn tag_complete(app: &App) {
    // Tab 仅补全文本（match/create），让用户在此基础上继续编辑
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let suggestions = win.get_tag_suggestions();
    let index = win.get_tag_active().max(0) as usize;
    let Some(suggestion) = suggestions.row_data(index) else {
        return;
    };
    if suggestion.kind != 2 {
        win.set_tag_input_text(suggestion.name.clone());
        win.set_tag_highlight(0);
    }
}

pub fn tag_remove(app: &App, index: usize) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let current: Vec<String> = win
        .get_tags()
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != index)
        .map(|(_, name)| name.to_string())
        .collect();
    commit_tags(app, current);
}

pub fn tag_remove_last(app: &App) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let current: Vec<String> = win.get_tags().iter().map(|s| s.to_string()).collect();
    let Some(last) = current.last().cloned() else {
        return;
    };
    commit_tags(
        app,
        current
            .iter()
            .filter(|name| **name != last)
            .cloned()
            .collect(),
    );
}

pub fn tag_escape(app: &App) {
    // Esc 分层退出：清空输入、收起面板；Slint 在关闭后将文本焦点归还正文。
    // 输入非空时 Slint 侧 capture 已先按「仅清空」处理，不会到这里；
    // 此处兜底清空并关闭
    if let Some(win) = app.editor.upgrade() {
        win.set_tag_input_text("".into());
        win.set_tag_open(false);
        win.invoke_focus_root_scope();
    }
}

fn add_tag(app: &App, raw_name: &str) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let name = normalize_tag_input(raw_name);
    if name.is_empty() {
        win.set_tag_input_text("".into());
        return;
    }
    if name.chars().count() > MAX_TAG_NAME_LEN {
        win.set_notice_text("".into());
        win.set_error_text(format!("标签名不能超过 {MAX_TAG_NAME_LEN} 个字符").into());
        return;
    }
    let current: Vec<String> = win.get_tags().iter().map(|s| s.to_string()).collect();
    if current
        .iter()
        .any(|existing| existing.to_lowercase() == name.to_lowercase())
    {
        win.set_tag_input_text("".into());
        return;
    }
    if current.len() >= MAX_TAGS_PER_ITEM {
        win.set_notice_text("".into());
        win.set_error_text(format!("一个条目最多添加 {MAX_TAGS_PER_ITEM} 个标签").into());
        return;
    }
    let mut next = current;
    next.push(name);
    commit_tags(app, next);
}

fn commit_tags(app: &App, next: Vec<String>) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let Some(session) = app.state.editor_session() else {
        return;
    };
    match TagService::set_item_tags(&app.core(), &session.item_id, &next) {
        Ok(detail) => {
            // 失败回滚等效于"成功才动模型"：这里只提交服务端规范名
            set_tags_model(&win, &detail.tags);
            win.set_tag_input_text("".into());
            refresh_all_tags(app);
            let input = win.get_tag_input_text().to_string();
            rebuild_suggestions_for(app, &input);
            refresh_lists(app);
        }
        Err(error) => {
            warn!("标签保存失败: {error}");
            win.set_notice_text("".into());
            win.set_error_text("标签保存失败，请重试".into());
        }
    }
}

fn set_tags_model(win: &EditorWindow, tags: &[String]) {
    let model = VecModel::from(
        tags.iter()
            .map(|name| slint::SharedString::from(name.as_str()))
            .collect::<Vec<_>>(),
    );
    win.set_tags(slint::ModelRc::new(std::rc::Rc::new(model)));
}

fn refresh_all_tags(app: &App) {
    match app.core().repository.list_tags() {
        Ok(tags) => {
            ALL_TAGS.with(|slot| {
                *slot.borrow_mut() = tags
                    .into_iter()
                    .map(|tag| (tag.name, tag.item_count))
                    .collect();
            });
        }
        Err(error) => warn!("读取标签列表失败: {error}"),
    }
}

fn rebuild_suggestions_for(app: &App, input: &str) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let current: Vec<String> = win.get_tags().iter().map(|s| s.to_string()).collect();
    let suggestions = ALL_TAGS.with(|slot| build_suggestions(&slot.borrow(), &current, input));
    win.set_tag_highlight(0);
    win.set_tag_suggestions(slint::ModelRc::new(std::rc::Rc::new(VecModel::from(
        suggestions,
    ))));
}

fn normalize_tag_input(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 建议算法（对齐 buildTagSuggestions）：空输入给常用标签；
/// 非空输入大小写不敏感包含匹配，末尾按需追加"已添加/创建"状态项
fn build_suggestions(
    all: &[(String, u32)],
    current: &[String],
    keyword: &str,
) -> Vec<EditorTagSuggestion> {
    let keyword = normalize_tag_input(keyword);
    let keyword_lower = keyword.to_lowercase();
    let added: HashSet<String> = current.iter().map(|name| name.to_lowercase()).collect();
    let pool: Vec<&(String, u32)> = all
        .iter()
        .filter(|(name, _)| !added.contains(&name.to_lowercase()))
        .collect();
    let matched: Vec<&(String, u32)> = if keyword.is_empty() {
        pool.clone()
    } else {
        pool.iter()
            .filter(|(name, _)| name.to_lowercase().contains(&keyword_lower))
            .copied()
            .collect()
    };

    let mut suggestions: Vec<EditorTagSuggestion> = matched
        .into_iter()
        .take(MAX_SUGGESTIONS)
        .map(|(name, count)| EditorTagSuggestion {
            kind: 0,
            name: name.clone().into(),
            count_text: format!("{count} 条").into(),
        })
        .collect();

    if keyword.is_empty() {
        return suggestions;
    }
    if added.contains(&keyword_lower) {
        // 展示已添加标签的规范写法，让用户看到与输入的差异
        let existing = current
            .iter()
            .find(|name| name.to_lowercase() == keyword_lower)
            .cloned()
            .unwrap_or(keyword);
        suggestions.push(EditorTagSuggestion {
            kind: 2,
            name: existing.into(),
            count_text: "".into(),
        });
        return suggestions;
    }
    // 全库已有仅大小写不同的标签时不提示"创建"：提交会被对齐到既有写法
    let canonical_exists = pool
        .iter()
        .any(|(name, _)| name.to_lowercase() == keyword_lower);
    if !canonical_exists {
        suggestions.push(EditorTagSuggestion {
            kind: 1,
            name: keyword.into(),
            count_text: "".into(),
        });
    }
    suggestions
}

/* ───────────────── 回调装配 ───────────────── */

/// 编辑窗口回调绑定（main 装配期调用一次）
pub fn wire(app: &App) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    refresh_copy(app);

    let app_cb = app.clone();
    win.on_retry_clicked(move || {
        if let (Some(win), Some(session)) = (app_cb.editor.upgrade(), app_cb.state.editor_session())
        {
            load_session(&app_cb, &win, &session.item_id);
        }
    });

    let app_cb = app.clone();
    win.on_text_edited(move |text, anchor, cursor| {
        text_edited(&app_cb, text.as_str());
        DRAFT_HISTORY.with(|history| {
            history
                .borrow_mut()
                .record_input(text, Selection { anchor, cursor });
        });
        if let Some(win) = app_cb.editor.upgrade() {
            sync_history_flags(&win);
        }
    });
    let app_cb = app.clone();
    win.on_cleanup_requested(move |action, anchor, cursor| {
        cleanup_draft(&app_cb, action, Selection { anchor, cursor });
    });
    let app_cb = app.clone();
    win.on_draft_history_step(move |redo| {
        let Some(win) = app_cb.editor.upgrade() else {
            return;
        };
        let step = DRAFT_HISTORY.with(|history| {
            let mut history = history.borrow_mut();
            history.sync(win.get_draft_text());
            history.step(redo)
        });
        sync_history_flags(&win);
        if let Some((text, selection)) = step {
            apply_draft(&app_cb, &win, text, selection);
        }
    });
    let app_cb = app.clone();
    win.on_editor_cursor_moved(move |text, anchor, cursor| {
        // Slint 在 edited 之前上报新光标。只接收旧正文匹配时的位置，
        // 避免把编辑后的光标当作撤销前的位置。
        DRAFT_HISTORY.with(|history| {
            history
                .borrow_mut()
                .observe_selection(text.as_str(), Selection { anchor, cursor });
        });
        cursor_moved(&app_cb, text.as_str(), cursor);
    });
    win.on_editor_input_started(|text, anchor, cursor| {
        DRAFT_HISTORY.with(|history| {
            history
                .borrow_mut()
                .observe_selection(text.as_str(), Selection { anchor, cursor });
        });
    });
    let app_cb = app.clone();
    win.on_open_externally(move |path| {
        open_externally(&app_cb, path.as_str());
    });
    let app_cb = app.clone();
    win.on_open_file_path_at(move |index| {
        open_file_path_at(&app_cb, index.max(0) as usize);
    });
    let app_cb = app.clone();
    win.on_button_hint(move |text, x, y| {
        button_hint(&app_cb, text.as_str(), x, y);
    });
    let app_cb = app.clone();
    win.on_button_hint_left(move || {
        crate::tooltip::cancel(&app_cb);
    });
    let app_cb = app.clone();
    win.on_save_requested(move || {
        save(&app_cb);
    });
    let app_cb = app.clone();
    win.on_request_close(move || {
        request_close(&app_cb);
    });
    // 自绘标题栏：拖拽手势与窗控
    {
        let app_cb = app.clone();
        win.on_drag_started(move || drag_started(&app_cb));
    }
    {
        let app_cb = app.clone();
        win.on_drag_moved(move || drag_moved(&app_cb));
    }
    {
        let app_cb = app.clone();
        win.on_drag_finished(move || drag_finished(&app_cb));
    }
    {
        let app_cb = app.clone();
        win.on_minimize_requested(move || {
            let hwnd = app_cb.state.editor_hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                let _ = window_control::minimize_window(hwnd);
            }
        });
    }
    {
        let app_cb = app.clone();
        win.on_max_toggle_requested(move || {
            let hwnd = app_cb.state.editor_hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                let _ = window_control::toggle_maximize_window(hwnd);
                // 切换后回写最大化态，标题栏随之切换还原图标
                if let Some(win) = app_cb.editor.upgrade() {
                    win.set_is_maximized(window_control::is_window_maximized(hwnd));
                }
            }
        });
    }
    let app_cb = app.clone();
    win.on_close_discard(move || {
        close_editor(&app_cb, "confirm_discard");
    });
    let app_cb = app.clone();
    win.on_close_save(move || {
        save_then_close(&app_cb);
    });
    let app_cb = app.clone();
    win.on_confirm_cancel(move || {
        cancel_confirm(&app_cb);
    });
    let app_cb = app.clone();
    win.on_delete_requested(move || {
        delete_requested(&app_cb);
    });
    let app_cb = app.clone();
    win.on_tag_input_changed(move |input| {
        tag_input_changed(&app_cb, input.as_str());
    });
    let app_cb = app.clone();
    win.on_tag_commit_add(move || {
        tag_commit_add(&app_cb);
    });
    let app_cb = app.clone();
    win.on_tag_adopt(move |index| {
        tag_adopt(&app_cb, index.max(0) as usize);
    });
    let app_cb = app.clone();
    win.on_tag_complete(move || {
        tag_complete(&app_cb);
    });
    let app_cb = app.clone();
    win.on_tag_remove(move |index| {
        tag_remove(&app_cb, index.max(0) as usize);
    });
    let app_cb = app.clone();
    win.on_tag_remove_last(move || {
        tag_remove_last(&app_cb);
    });
    let app_cb = app.clone();
    win.on_tag_escape(move || {
        tag_escape(&app_cb);
    });
    // 标题栏 X：脏 → 确认框拦截；干净 → 停屏并返回来源窗口。
    // 一律 KeepWindowShown：HideWindow 走 Slint hide → 销毁 winit 窗口，
    // 停屏模型下窗口由 close_editor 内部平移屏外
    let app_cb = app.clone();
    win.window().on_close_requested(move || {
        window_close_requested(&app_cb);
        slint::CloseRequestResponse::KeepWindowShown
    });
}

#[cfg(test)]
pub(crate) mod load_error_tests {
    use super::*;

    /// 复用编辑后刷新段的临时库与窗口，不触碰系统剪贴板。
    pub(crate) fn run(app: &App, win: &EditorWindow, path: &std::path::Path, item_id: &str) {
        app.state.set_editor_session(Some(EditorSession {
            item_id: item_id.into(),
            ..Default::default()
        }));
        wire(app);
        load_session(app, win, item_id);
        assert!(win.get_is_text());

        // 富文本仍走普通编辑器；标签与原文未变时保留格式，正文保存后撤销提示。
        let html = floatpaste_core::services::html_format::encode_html_fragment(
            "<p><b>富文本 中文😀</b></p>",
        );
        let rich = floatpaste_core::services::history_service::HistoryService::ingest_text_formats(
            app.core(),
            "富文本 中文😀",
            Some(html),
            None,
        )
        .unwrap()
        .unwrap();
        app.state.set_editor_session(Some(EditorSession {
            item_id: rich.id.clone(),
            ..Default::default()
        }));
        load_session(app, win, &rich.id);
        assert!(win.get_has_html());
        assert!(!win.get_is_dirty());
        editor_workspace_contract(app, win, &rich.id);
        assert!(
            crate::search::make_row(
                &rich.to_summary(),
                &floatpaste_core::domain::settings::SessionKeys::default(),
                &floatpaste_core::domain::settings::SecondaryPasteDefaults::default(),
                false,
            )
            .has_html
        );
        save(app);
        assert!(win.get_has_html(), "原文未改的保存保留格式提示");
        if std::env::var_os("FLOATPASTE_UI_SNAPSHOTS").is_some() {
            let snapshot_dir = crate::ui_snapshot_dir();
            std::fs::create_dir_all(&snapshot_dir).unwrap();
            for (name, theme) in [
                ("light", floatpaste_core::theme::ResolvedTheme::Light),
                ("dark", floatpaste_core::theme::ResolvedTheme::Dark),
            ] {
                let tokens = floatpaste_core::theme::derive_tokens("default", "", theme);
                crate::theme_bridge::reapply_theme(app, &tokens);
                win.window().set_size(slint::LogicalSize::new(800.0, 600.0));
                win.show().unwrap();
                let search = app.search.upgrade().unwrap();
                search.set_rows(slint::ModelRc::new(std::rc::Rc::new(VecModel::from(vec![
                    crate::search::make_row(
                        &rich.to_summary(),
                        &floatpaste_core::domain::settings::SessionKeys::default(),
                        &floatpaste_core::domain::settings::SecondaryPasteDefaults::default(),
                        false,
                    ),
                ]))));
                search.set_selected(0);
                search.set_result_count(1);
                search.set_result_total(1);
                search.show().unwrap();
                let closer = std::thread::spawn(|| {
                    std::thread::sleep(Duration::from_millis(150));
                    let _ = slint::quit_event_loop();
                });
                let _ = slint::run_event_loop_until_quit();
                closer.join().unwrap();
                for (label, window) in [("editor", win.window()), ("search", search.window())] {
                    let pixels = window.take_snapshot().unwrap();
                    image::save_buffer(
                        snapshot_dir.join(format!(
                            "rich-text-{label}-{name}-{}.png",
                            (window.scale_factor() * 100.0).round() as u32
                        )),
                        pixels.as_bytes(),
                        pixels.width(),
                        pixels.height(),
                        image::ColorType::Rgba8,
                    )
                    .unwrap();
                }
            }
        }
        win.set_draft_text("修改后的正文".into());
        save(app);
        assert!(!win.get_has_html());
        assert!(!win.get_is_dirty());
        app.state.set_editor_session(Some(EditorSession {
            item_id: item_id.into(),
            ..Default::default()
        }));

        // 无记录与数据库读取错误必须进入不同状态；错误不能留下旧草稿可保存。
        win.set_draft_text("未保存的旧草稿".into());
        load_session(app, win, "missing-item");
        assert!(win.get_item_missing());
        assert!(!win.get_load_failed());
        assert!(!win.get_is_dirty());
        assert!(!win.get_is_text());

        let connection = rusqlite::Connection::open(path).unwrap();
        connection
            .execute(
                "UPDATE clip_items SET file_count = 'invalid' WHERE id = ?1",
                [item_id],
            )
            .unwrap();
        load_session(app, win, item_id);
        assert!(!win.get_item_missing());
        assert!(win.get_load_failed());
        assert!(!win.get_is_text());

        connection
            .execute(
                "UPDATE clip_items SET file_count = 0 WHERE id = ?1",
                [item_id],
            )
            .unwrap();
        win.invoke_retry_clicked();
        assert!(!win.get_load_failed());
        assert!(!win.get_item_missing());
        assert!(win.get_is_text());
        assert!(!win.get_draft_text().is_empty());
        reveal_tests::run(app, win, item_id);
        app.state.set_editor_session(None);
    }

    fn editor_workspace_contract(app: &App, win: &EditorWindow, item_id: &str) {
        use slint::platform::{PointerEventButton, WindowEvent};
        fn pump() {
            slint::Timer::single_shot(Duration::from_millis(200), || {
                slint::quit_event_loop().unwrap();
            });
            slint::run_event_loop_until_quit().unwrap();
        }
        // winit 的逻辑尺寸换算使用系统 DPI；测试缩放由 SLINT_SCALE_FACTOR
        // 覆盖，故显式换算物理尺寸，保证三档都验证相同的逻辑工作区。
        let resize = |width: f32, height: f32| {
            let scale = win.window().scale_factor();
            let expected = slint::PhysicalSize::new(
                (width * scale).round() as u32,
                (height * scale).round() as u32,
            );
            win.window().set_size(expected);
            pump();
            assert_eq!(
                win.window().size(),
                expected,
                "工作区物理尺寸必须匹配请求缩放"
            );
        };
        let key = |text: slint::SharedString| {
            win.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            win.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        };
        let click = |x, y| {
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
        let original_tags = app.core().repository.get_item_detail(item_id).unwrap().tags;
        commit_tags(
            app,
            vec![
                "产品设计".into(),
                "待整理".into(),
                "一个较长的标签名称".into(),
            ],
        );
        let sample = "设计草稿\n\n让每次编辑都更从容。\n正文与标签各有归属，修改后按 Ctrl+S 保存。\n\nconst message = \"Hello, FloatPaste 👋\";";
        win.set_notice_text("".into());
        win.set_draft_text(sample.into());
        win.set_saved_text(sample.into());
        text_edited(app, sample);
        win.set_session_seq(win.get_session_seq() + 1);
        win.show().unwrap();
        let tokens = floatpaste_core::theme::derive_tokens(
            "default",
            "",
            floatpaste_core::theme::ResolvedTheme::Light,
        );
        crate::theme_bridge::reapply_theme(app, &tokens);
        resize(800.0, 600.0);
        if std::env::var_os("FLOATPASTE_UI_SNAPSHOTS").is_some()
            || std::env::var_os("FLOATPASTE_SAVE_EDITOR_SNAPSHOTS").is_some()
        {
            win.set_saved_text("设计草稿".into());
            let dir = crate::ui_snapshot_dir();
            std::fs::create_dir_all(&dir).unwrap();
            for (name, theme) in [
                ("light", floatpaste_core::theme::ResolvedTheme::Light),
                ("dark", floatpaste_core::theme::ResolvedTheme::Dark),
            ] {
                crate::theme_bridge::reapply_theme(
                    app,
                    &floatpaste_core::theme::derive_tokens("default", "", theme),
                );
                for (label, w, h) in [("normal", 800.0, 600.0), ("compact", 400.0, 300.0)] {
                    resize(w, h);
                    win.set_saved_text(win.get_draft_text());
                    pump();
                    let pixels = win.window().take_snapshot().unwrap();
                    image::save_buffer(
                        dir.join(format!(
                            "editor-note-{name}-{label}-{}.png",
                            (win.window().scale_factor() * 100.0).round() as u32
                        )),
                        pixels.as_bytes(),
                        pixels.width(),
                        pixels.height(),
                        image::ColorType::Rgba8,
                    )
                    .unwrap();

                    // 截取未保存（dirty）状态下的完整界面（标题栏未保存圆点 + 底栏高亮保存按钮）
                    win.set_saved_text("原始文本".into());
                    pump();
                    let dirty_pixels = win.window().take_snapshot().unwrap();
                    image::save_buffer(
                        dir.join(format!(
                            "editor-note-{name}-dirty-{label}-{}.png",
                            (win.window().scale_factor() * 100.0).round() as u32
                        )),
                        dirty_pixels.as_bytes(),
                        dirty_pixels.width(),
                        dirty_pixels.height(),
                        image::ColorType::Rgba8,
                    )
                    .unwrap();
                    win.set_saved_text(win.get_draft_text());
                    pump();

                    if label == "normal" {
                        let orig_tags = win.get_tags();
                        let orig_sug = win.get_tag_suggestions();
                        win.set_tags(slint::ModelRc::default());
                        win.set_tag_suggestions(slint::ModelRc::new(std::rc::Rc::new(
                            slint::VecModel::from(vec![
                                EditorTagSuggestion {
                                    kind: 0,
                                    name: "deepseek".into(),
                                    count_text: "1 条".into(),
                                },
                                EditorTagSuggestion {
                                    kind: 0,
                                    name: "Gitea".into(),
                                    count_text: "1 条".into(),
                                },
                                EditorTagSuggestion {
                                    kind: 0,
                                    name: "Gitea token".into(),
                                    count_text: "1 条".into(),
                                },
                                EditorTagSuggestion {
                                    kind: 0,
                                    name: "定向补证".into(),
                                    count_text: "1 条".into(),
                                },
                                EditorTagSuggestion {
                                    kind: 0,
                                    name: "独立复核".into(),
                                    count_text: "1 条".into(),
                                },
                            ]),
                        )));
                        win.invoke_open_tag_panel();
                        pump();
                        let pixels = win.window().take_snapshot().unwrap();
                        image::save_buffer(
                            dir.join(format!(
                                "editor-note-{name}-tags-normal-{}.png",
                                (win.window().scale_factor() * 100.0).round() as u32
                            )),
                            pixels.as_bytes(),
                            pixels.width(),
                            pixels.height(),
                            image::ColorType::Rgba8,
                        )
                        .unwrap();
                        tag_escape(app);
                        pump();
                        win.set_tags(orig_tags);
                        win.set_tag_suggestions(orig_sug);
                    }

                    if label == "compact" {
                        win.invoke_open_tag_panel();
                        pump();
                        let pixels = win.window().take_snapshot().unwrap();
                        image::save_buffer(
                            dir.join(format!(
                                "editor-note-{name}-tags-{}.png",
                                (win.window().scale_factor() * 100.0).round() as u32
                            )),
                            pixels.as_bytes(),
                            pixels.width(),
                            pixels.height(),
                            image::ColorType::Rgba8,
                        )
                        .unwrap();
                        tag_escape(app);
                        pump();
                    }
                }
            }
        }
        win.set_saved_text(sample.into());
        win.set_draft_text(sample.into());
        DRAFT_HISTORY.with(|history| history.borrow_mut().reset(sample.into()));
        sync_history_flags(win);
        resize(800.0, 600.0);
        let hint = std::rc::Rc::new(std::cell::Cell::new(None));
        let observed = hint.clone();
        win.on_button_hint(move |text, x, y| {
            if text == "添加标签 · 更改后自动保存" {
                observed.set(Some((x, y)));
            }
        });
        // 标签宽度随字体变化，沿工具栏寻找实际的「+」命中区。
        for x in (10..520).step_by(4) {
            win.window().dispatch_event(WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(x as f32, 53.0),
            });
            if hint.get().is_some() {
                break;
            }
        }
        let (x, y) = hint.get().expect("悬停 + 应出现添加标签提示");
        assert!(x > 30.0 && y > 55.0, "提示应锚定在按钮下方 ({x}, {y})");

        // 窄窗 + 多长标签溢出时，+ 按钮仍固定在右侧可见区，不随 chips 被裁出视口
        let saved_tags: Vec<String> = win.get_tags().iter().map(|s| s.to_string()).collect();
        resize(400.0, 600.0);
        commit_tags(
            app,
            vec![
                "非常长的溢出标签甲".into(),
                "非常长的溢出标签乙".into(),
                "非常长的溢出标签丙".into(),
                "非常长的溢出标签丁".into(),
                "非常长的溢出标签戊".into(),
                "非常长的溢出标签己".into(),
            ],
        );
        pump();
        hint.set(None);
        for px in (40..280).step_by(4) {
            win.window().dispatch_event(WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(px as f32, 53.0),
            });
            if hint.get().is_some() {
                break;
            }
        }
        let (hx, hy) = hint
            .get()
            .expect("窄窗多标签溢出时，固定右侧 + 按钮仍应可悬停触发提示");
        assert!(
            hx > 40.0 && hx < 280.0 && hy > 55.0,
            "固定 + 位置 ({hx}, {hy})"
        );
        resize(800.0, 600.0);
        commit_tags(app, saved_tags);
        pump();

        let app_cb = app.clone();
        win.on_button_hint(move |text, x, y| button_hint(&app_cb, text.as_str(), x, y));
        // 标签行空白处同样可打开面板：chips 的实际宽度随字体度量变化，
        // 固定坐标只有在整行可点时才在任何环境都落在标签行上。
        click(520.0, 53.0);
        assert!(win.get_tag_open(), "标签行空白处可打开标签面板");
        tag_escape(app);
        pump();
        click(355.0, 53.0);
        assert!(win.get_tag_open(), "常驻标签行可打开标签面板");
        pump();
        key("工作区回归".into());
        key(slint::platform::Key::Return.into());
        assert!(
            app.core()
                .repository
                .get_item_detail(item_id)
                .unwrap()
                .tags
                .iter()
                .any(|t| t == "工作区回归"),
            "标签须立即入库"
        );
        assert!(!win.get_is_dirty(), "只改标签不得产生正文草稿");
        let added_index = app
            .core()
            .repository
            .get_item_detail(item_id)
            .unwrap()
            .tags
            .iter()
            .position(|tag| tag == "工作区回归")
            .unwrap();
        tag_remove(app, added_index);
        key(slint::platform::Key::Escape.into());
        assert!(!win.get_tag_open());
        win.set_notice_text("".into());
        pump();
        assert!(
            !win.get_can_undo() && !win.get_can_redo(),
            "初始撤销重做均不可用"
        );
        key("!".into());
        assert_eq!(
            win.get_draft_text(),
            format!("{sample}!"),
            "关闭标签面板后焦点返回正文并保留光标"
        );
        assert!(win.get_is_dirty());
        assert!(win.get_can_undo() && !win.get_can_redo());
        // 坐标由单行整合工作栏量测；走实际指针命中，不能只调用编辑回调。
        click(556.0, 53.0);
        assert_eq!(win.get_draft_text(), sample, "撤销恢复输入前的正文");
        assert!(!win.get_is_dirty());
        assert!(
            !win.get_can_undo() && win.get_can_redo(),
            "撤销后仅重做可用"
        );
        click(586.0, 53.0);
        assert_eq!(win.get_draft_text(), format!("{sample}!"), "重做恢复编辑");
        assert!(win.get_can_undo() && !win.get_can_redo());
        click(616.0, 53.0);
        key("替换😀".into());
        assert_eq!(win.get_draft_text(), "替换😀", "全选后输入替换全文");
        assert_eq!(win.get_char_count(), 3);
        assert_eq!(win.get_cursor_col(), 4);
        click(650.0, 53.0);
        assert!(!win.get_wrap_text(), "工具栏切换换行");
        click(692.0, 53.0);
        assert!(win.get_monospace(), "工具栏切换等宽字体");
        assert_eq!(win.get_draft_text(), "替换😀", "显示切换不得改正文");
        let long_line = format!("START 中文😀 {} END", "abcdefghij".repeat(60));
        win.set_draft_text(long_line.clone().into());
        text_edited(app, &long_line);
        win.set_session_seq(win.get_session_seq() + 1);
        pump();
        click(60.0, 101.0);
        assert!(
            win.get_cursor_col() > 500,
            "关闭换行后视口须跟随行尾，点击仍命中行尾附近"
        );
        key(slint::platform::Key::Home.into());
        pump();
        click(60.0, 101.0);
        assert!(win.get_cursor_col() < 80, "Home 后视口须回到行首");
        win.set_wrap_text(true);
        win.set_monospace(false);
        commit_tags(app, original_tags);

        let original = "前缀😀\n  中文  甲\r\n\r\n  乙\n后缀";
        let entry =
            floatpaste_core::services::history_service::HistoryService::ingest_text_formats(
                app.core(),
                original,
                None,
                None,
            )
            .unwrap()
            .unwrap();
        let reopen = || {
            app.state.set_editor_session(Some(EditorSession {
                item_id: entry.id.clone(),
                ..Default::default()
            }));
            load_session(app, win, &entry.id);
            pump();
        };
        let modifier = |text: slint::SharedString, pressed| {
            win.window().dispatch_event(if pressed {
                WindowEvent::KeyPressed { text }
            } else {
                WindowEvent::KeyReleased { text }
            });
        };
        let control_key = |text: &str, shift: bool| {
            use slint::platform::Key;
            modifier(Key::Control.into(), true);
            if shift {
                modifier(Key::Shift.into(), true);
            }
            key(text.into());
            if shift {
                modifier(Key::Shift.into(), false);
            }
            modifier(Key::Control.into(), false);
        };
        reopen();
        let start = "前缀😀\n".len();
        let end = original.len() - "\n后缀".len();
        win.set_restore_anchor(end as i32);
        win.set_restore_cursor(start as i32);
        win.set_restore_selection_seq(win.get_restore_selection_seq() + 1);
        pump();
        click(744.0, 53.0);
        pump();
        key(slint::platform::Key::Escape.into());
        assert!(app.state.editor_session().is_some(), "Esc 先关闭整理菜单");
        assert_eq!(win.get_draft_text(), original);

        control_key("T", true);
        pump();
        if std::env::var_os("FLOATPASTE_UI_SNAPSHOTS").is_some() {
            let dir = crate::ui_snapshot_dir();
            std::fs::create_dir_all(&dir).unwrap();
            let pixels = win.window().take_snapshot().unwrap();
            image::save_buffer(
                dir.join(format!(
                    "editor-cleanup-menu-{}.png",
                    (win.window().scale_factor() * 100.0).round() as u32
                )),
                pixels.as_bytes(),
                pixels.width(),
                pixels.height(),
                image::ColorType::Rgba8,
            )
            .unwrap();
        }
        click(670.0, 89.0);
        pump();
        let joined = "前缀😀\n中文  甲 乙\n后缀";
        assert_eq!(win.get_draft_text(), joined, "指针选择菜单项只整理反向选区");
        assert!(win.get_is_dirty());
        control_key("z", false);
        pump();
        assert_eq!(win.get_draft_text(), original, "一次撤销完整恢复");
        assert!(!win.get_is_dirty());
        control_key("y", false);
        pump();
        assert_eq!(win.get_draft_text(), joined);
        control_key("s", false);
        assert!(!win.get_is_dirty());
        key(slint::platform::Key::Escape.into());
        assert!(app.state.editor_session().is_none());
        reopen();
        assert_eq!(win.get_draft_text(), joined, "保存后重新打开显示整理结果");

        win.set_notice_text("整理菜单定位".into());
        pump();
        click(744.0, 53.0 + 36.0);
        pump();
        click(670.0, 89.0 + 36.0);
        pump();
        assert_eq!(
            win.get_draft_text(),
            "前缀😀 中文  甲 乙 后缀",
            "通知条下仍命中首项"
        );
        control_key("z", false);
        win.set_notice_text("".into());
        pump();
        assert_eq!(win.get_draft_text(), joined);

        control_key("T", true);
        pump();
        key(slint::platform::Key::DownArrow.into());
        key(slint::platform::Key::Return.into());
        pump();
        assert_eq!(win.get_draft_text(), "前缀😀中文  甲 乙后缀");
        key(slint::platform::Key::Escape.into());
        assert!(win.get_close_confirm_open());
        pump();
        let wrap = win.get_wrap_text();
        click(650.0, 53.0);
        assert_eq!(win.get_wrap_text(), wrap, "遮罩应阻断背景换行按钮");
        // 保存 → 继续编辑 → 放弃 → 保存 → 继续编辑。
        for _ in 0..4 {
            key(Key::Tab.into());
        }
        key(Key::Return.into());
        pump();
        assert!(!win.get_close_confirm_open());
        assert!(app.state.editor_session().is_some() && win.get_is_dirty());
        key(Key::Escape.into());
        pump();
        assert!(win.get_close_confirm_open());
        modifier(Key::Shift.into(), true);
        key(Key::Tab.into());
        modifier(Key::Shift.into(), false);
        key(Key::Return.into());
        assert!(app.state.editor_session().is_none());
        reopen();
        assert_eq!(win.get_draft_text(), joined, "放弃后仍读取已保存的正文");
        control_key("z", false);
        assert_eq!(win.get_draft_text(), joined, "重开后撤销栈随会话重置");

        use slint::platform::Key;
        let home: slint::SharedString = Key::Home.into();
        control_key(home.as_str(), false);
        key(Key::RightArrow.into());
        assert_eq!((win.get_cursor_line(), win.get_cursor_col()), (1, 2));
        key(Key::Delete.into());
        assert_eq!(win.get_draft_text(), "前😀\n中文  甲 乙\n后缀");
        control_key("z", false);
        pump();
        assert_eq!(win.get_draft_text(), joined);
        assert_eq!((win.get_cursor_line(), win.get_cursor_col()), (1, 2));
        modifier(Key::Shift.into(), true);
        key(Key::RightArrow.into());
        modifier(Key::Shift.into(), false);
        key("X".into());
        assert_eq!(win.get_draft_text(), "前X😀\n中文  甲 乙\n后缀");
        control_key("z", false);
        pump();
        key("Y".into());
        assert_eq!(
            win.get_draft_text(),
            "前Y😀\n中文  甲 乙\n后缀",
            "撤销替换后，下一次输入应覆盖恢复的选区"
        );
        let to_save = win.get_draft_text();
        key(Key::Escape.into());
        assert!(win.get_close_confirm_open());
        key(Key::Return.into());
        assert!(app.state.editor_session().is_none());
        reopen();
        assert_eq!(win.get_draft_text(), to_save, "默认回车应保存并关闭");

        // 代码条目自动等宽；普通文本不自动开启；富文本编辑保存前保留 has_html、保存后清除。
        let code_entry =
            floatpaste_core::services::history_service::HistoryService::ingest_text_formats(
                app.core(),
                "fn auto_mono() {\n    println!(\"hi\");\n}",
                None,
                None,
            )
            .unwrap()
            .unwrap();
        app.state.set_editor_session(Some(EditorSession {
            item_id: code_entry.id.clone(),
            ..Default::default()
        }));
        load_session(app, win, &code_entry.id);
        pump();
        assert!(win.get_monospace(), "代码条目载入编辑窗口应自动开启等宽");
        reopen();
        assert!(!win.get_monospace(), "普通文本载入应复位等宽为关闭");

        let html = "Version:0.9\r\nStartHTML:00000097\r\nEndHTML:00000147\r\nStartFragment:00000131\r\nEndFragment:00000141\r\n<html><body><!--StartFragment--><b>Rich</b><!--EndFragment--></body></html>";
        let rich_entry =
            floatpaste_core::services::history_service::HistoryService::ingest_text_formats(
                app.core(),
                "Rich",
                Some(html.as_bytes().to_vec()),
                None,
            )
            .unwrap()
            .unwrap();
        app.state.set_editor_session(Some(EditorSession {
            item_id: rich_entry.id.clone(),
            ..Default::default()
        }));
        load_session(app, win, &rich_entry.id);
        pump();
        assert!(win.get_has_html(), "富文本条目载入应展示富文本标识");
        key("!".into());
        pump();
        assert!(win.get_is_dirty() && win.get_has_html());
        control_key("s", false);
        assert!(!win.get_has_html(), "保存修改后的富文本正文应转为纯文本");
        reopen();
        app.state.set_editor_session(Some(EditorSession {
            item_id: item_id.into(),
            ..Default::default()
        }));
        if std::env::var_os("FLOATPASTE_UI_SNAPSHOTS").is_some() {
            let paths = vec![
                format!(r"D:\{}报告🦀.pdf", "long-directory\\".repeat(8)),
                r"C:\备份\报告🦀.pdf".into(),
            ];
            let file =
                floatpaste_core::services::normalize_service::NormalizeService::normalize_files(
                    paths.clone(),
                    0,
                    None,
                    None,
                )
                .unwrap();
            let detail = app.core().repository.save_file_item(&file).unwrap();
            load_session(app, win, &detail.id);
            assert!(win
                .get_file_paths()
                .iter()
                .eq(paths.iter().map(|p| slint::SharedString::from(p.as_str()))));
            resize(400.0, 300.0);
            let pixels = win.window().take_snapshot().unwrap();
            let path = crate::ui_snapshot_dir().join(format!(
                "editor-file-paths-{}.png",
                (win.window().scale_factor() * 100.0).round() as u32,
            ));
            image::save_buffer(
                path,
                pixels.as_bytes(),
                pixels.width(),
                pixels.height(),
                image::ColorType::Rgba8,
            )
            .unwrap();
            resize(800.0, 600.0);
        }
        load_session(app, win, item_id);
        pump();
    }
}

#[cfg(test)]
mod reveal_tests {
    use super::*;
    use slint::winit_030::winit::event::ElementState;

    fn pump(ms: u64) {
        slint::Timer::single_shot(Duration::from_millis(ms), || {
            slint::quit_event_loop().unwrap();
        });
        slint::run_event_loop_until_quit().unwrap();
    }

    fn parked(hwnd: isize) -> bool {
        let rect = win32_ext::physical_rect(hwnd).unwrap();
        (rect.left, rect.top) == (-32000, -32000)
    }

    fn cloaked(hwnd: isize) -> bool {
        use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
        let mut value = 0u32;
        unsafe {
            DwmGetWindowAttribute(
                windows::Win32::Foundation::HWND(hwnd as *mut _),
                DWMWA_CLOAKED,
                &mut value as *mut u32 as *mut _,
                std::mem::size_of::<u32>() as u32,
            )
            .unwrap();
        }
        value & 1 != 0
    }

    fn assert_resize_border(hwnd: isize) {
        use windows::Win32::Foundation::{HWND, LPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            SendMessageW, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCLIENT, HTLEFT, HTRIGHT, HTTOP,
            HTTOPLEFT, HTTOPRIGHT, WM_NCHITTEST,
        };

        let rect = win32_ext::physical_rect(hwnd).unwrap();
        let (left, top, right, bottom) = (rect.left, rect.top, rect.right - 1, rect.bottom - 1);
        let center_x = (left + right) / 2;
        let center_y = (top + bottom) / 2;
        let dpi = win32_ext::window_dpi(hwnd) as i32;
        for (x, y, expected) in [
            (left, top, HTTOPLEFT),
            (center_x, top, HTTOP),
            (right, top, HTTOPRIGHT),
            (left, center_y, HTLEFT),
            (right, center_y, HTRIGHT),
            (left, bottom, HTBOTTOMLEFT),
            (center_x, bottom, HTBOTTOM),
            (right, bottom, HTBOTTOMRIGHT),
            (center_x, center_y, HTCLIENT),
            (right - 23 * dpi / 96, top + 16 * dpi / 96, HTCLIENT),
        ] {
            let point = LPARAM(((x as u16 as u32) | ((y as u16 as u32) << 16)) as isize);
            let hit =
                unsafe { SendMessageW(HWND(hwnd as *mut _), WM_NCHITTEST, None, Some(point)) };
            assert_eq!(hit.0, expected as isize, "编辑窗口的命中点 ({x}, {y})");
        }
    }

    /// 打开过程的一帧桌面合成采样；窗口仍在屏外时只有状态没有像素。
    struct RevealFrame {
        at_ms: u128,
        size: (i32, i32),
        pixels: Option<Vec<u8>>,
        cloaked: bool,
        foreground: bool,
    }

    /// 自调用打开起连续采样桌面，直至显露后稳定一段时间。采样与事件循环
    /// 同线程交替进行，会拖慢打开过程；解除遮罩后的首个采样即用户看到的首帧。
    fn sample_reveal(hwnd: isize, label: &str) -> Vec<RevealFrame> {
        use floatpaste_core::platform::windows::active_app::ActiveAppResolver;

        // 截图目录须保持平铺：沙盒入口按顶层 PNG 收集并删除整个目录。
        let dir = crate::ui_snapshot_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let start = std::time::Instant::now();
        let mut frames = Vec::new();
        let mut revealed_at = None;
        loop {
            let now = start.elapsed().as_millis();
            let rect = win32_ext::physical_rect(hwnd).unwrap();
            let size = (rect.right - rect.left, rect.bottom - rect.top);
            let onscreen = rect.left > -30000;
            let cloaked = cloaked(hwnd);
            let foreground = ActiveAppResolver::current_foreground_hwnd() == Some(hwnd);
            let pixels = onscreen.then(|| {
                floatpaste_core::platform::windows::screen_capture::capture_region_rgba(
                    rect.left, rect.top, size.0, size.1,
                )
                .expect("交互桌面抓屏失败")
            });
            frames.push(RevealFrame {
                at_ms: now,
                size,
                pixels,
                cloaked,
                foreground,
            });
            if onscreen && !cloaked && revealed_at.is_none() {
                revealed_at = Some(std::time::Instant::now());
            }
            let settled = revealed_at.is_some_and(|at| at.elapsed() >= Duration::from_millis(600));
            if settled || start.elapsed() >= Duration::from_secs(4) {
                break;
            }
            pump(1);
        }
        assert!(revealed_at.is_some(), "{label} 编辑窗口未在采样期内显露");
        for (index, frame) in frames.iter().enumerate() {
            if let Some(pixels) = &frame.pixels {
                image::save_buffer(
                    dir.join(format!("editor-reveal-burst-{label}-{index:03}.png")),
                    pixels,
                    frame.size.0 as u32,
                    frame.size.1 as u32,
                    image::ColorType::Rgba8,
                )
                .unwrap();
            }
        }
        frames
    }

    /// 逐帧相对末帧与上一帧的变化像素数；尺寸不同的帧不参与比较。
    /// 只比较 RGB：桌面采样的透明通道不代表可见内容。
    fn report_reveal_frames(frames: &[RevealFrame], label: &str) {
        let changed = |a: &RevealFrame, b: &RevealFrame| -> Option<usize> {
            if a.size != b.size || a.pixels.is_none() || b.pixels.is_none() {
                return None;
            }
            Some(
                a.pixels
                    .as_ref()?
                    .chunks_exact(4)
                    .zip(b.pixels.as_ref()?.chunks_exact(4))
                    .filter(|(a, b)| a[..3].iter().zip(&b[..3]).any(|(a, b)| a.abs_diff(*b) > 16))
                    .count(),
            )
        };
        let (last, earlier) = frames.split_last().unwrap();
        for (index, frame) in earlier.iter().enumerate() {
            println!(
                "editor-reveal {label} 帧 {index:03} t={}ms cloaked={} foreground={} shown={} \
                 相对末帧变化={:?} 相对上帧变化={:?}",
                frame.at_ms,
                frame.cloaked,
                frame.foreground,
                frame.pixels.is_some() && !frame.cloaked,
                changed(frame, last),
                index
                    .checked_sub(1)
                    .and_then(|previous| changed(frame, &frames[previous])),
            );
        }
    }

    /// 显露后的首批合成采样须包含静态标题文字，不能只有背景与光标脏区；
    /// 解除遮罩早于首帧提交时，这里会读到整窗空白。
    fn assert_title_frames(frames: &[RevealFrame], scale: f32, label: &str) {
        let dir = crate::ui_snapshot_dir();
        let shown: Vec<_> = frames
            .iter()
            .filter(|frame| frame.pixels.is_some() && !frame.cloaked)
            .collect();
        for (frame, sample) in shown.iter().take(4).enumerate() {
            let (w, pixels) = (sample.size.0 as usize, sample.pixels.as_ref().unwrap());
            image::save_buffer(
                dir.join(format!("editor-reveal-{label}-{frame}.png")),
                pixels,
                w as u32,
                sample.size.1 as u32,
                image::ColorType::Rgba8,
            )
            .unwrap();
            let (mut darkest, mut lightest) = (255u8, 0u8);
            for y in (8.0 * scale) as usize..(24.0 * scale) as usize {
                for x in (34.0 * scale) as usize..(120.0 * scale) as usize {
                    let offset = (y * w + x) * 4;
                    darkest = darkest.min(pixels[offset]);
                    lightest = lightest.max(pixels[offset]);
                }
            }
            assert!(
                lightest.saturating_sub(darkest) > 40,
                "{label} 第 {frame} 个桌面采样缺少静态标题文字"
            );
        }
        assert!(shown.len() >= 4, "{label} 显露后的桌面采样不足");
    }

    pub(super) fn run(app: &App, win: &EditorWindow, item_id: &str) {
        let _ = overlay::silent_assemble_content(win);
        pump(80);
        let hwnd = assemble_window(win).unwrap();
        app.state.editor_hwnd.store(hwnd, Ordering::SeqCst);
        let open = || {
            show_editor(
                app,
                EditorSession {
                    item_id: item_id.into(),
                    ..Default::default()
                },
                Some(HostAnchor {
                    center: (100, 100),
                    dpi: win.window().scale_factor(),
                }),
            );
        };
        LAST_POSITION.set(None);
        LAST_SIZE.set(DEFAULT_EDITOR_SIZE);
        let resized = slint::LogicalSize::new(640.0, 420.0);
        for (label, theme, expected) in [
            (
                "light",
                floatpaste_core::theme::ResolvedTheme::Light,
                DEFAULT_EDITOR_SIZE,
            ),
            ("dark", floatpaste_core::theme::ResolvedTheme::Dark, resized),
        ] {
            let tokens = floatpaste_core::theme::derive_tokens("default", "", theme);
            crate::theme_bridge::reapply_theme(app, &tokens);
            open();
            assert!(cloaked(hwnd), "新内容未经过事件循环渲染前必须遮住");
            let burst = std::env::var_os("FLOATPASTE_UI_SNAPSHOTS")
                .is_some()
                .then(|| sample_reveal(hwnd, label));
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while burst.is_none() && cloaked(hwnd) && std::time::Instant::now() < deadline {
                pump(10);
            }
            assert!(
                !parked(hwnd) && !cloaked(hwnd),
                "准备完成后编辑窗口必须实际显示"
            );
            assert!(win.get_is_text());
            assert!(!win.get_is_dirty());
            assert!(!win.get_draft_text().is_empty());
            assert_resize_border(hwnd);
            let scale = win.window().scale_factor();
            let rect = win32_ext::physical_rect(hwnd).unwrap();
            assert_eq!(
                (rect.right - rect.left, rect.bottom - rect.top),
                (
                    (expected.width * scale).round() as i32,
                    (expected.height * scale).round() as i32
                ),
                "首次打开用默认尺寸，重开用上次普通尺寸"
            );
            if let Some(burst) = burst {
                report_reveal_frames(&burst, label);
                assert_title_frames(&burst, win.window().scale_factor(), label);
            }
            if label == "light" {
                window_control::set_window_size_no_activate(
                    hwnd,
                    (resized.width * scale).round() as i32,
                    (resized.height * scale).round() as i32,
                );
            } else {
                window_control::toggle_maximize_window(hwnd).unwrap();
                assert!(window_control::is_window_maximized(hwnd));
            }
            close_editor(app, "reveal_test");
            assert!(parked(hwnd));
            assert!(!window_control::is_window_visible(hwnd));
            assert!(!cloaked(hwnd));
            assert!(app.state.editor_session().is_none());
            assert_eq!(LAST_SIZE.get(), resized, "关闭记住普通窗口尺寸");
        }

        // 同条目、同 session_id 快速重开，旧回调不能在关闭后把窗口弹回。
        let memory = LAST_POSITION.get();
        open();
        close_editor(app, "cancel_reveal_test");
        open();
        close_editor(app, "cancel_reopen_test");
        pump(500);
        assert!(parked(hwnd), "准备期关闭必须取消延迟显示");
        assert!(!cloaked(hwnd));
        assert_eq!(LAST_POSITION.get(), memory, "准备期关闭保留上次位置");
        assert_eq!(LAST_SIZE.get(), resized, "准备期关闭保留上次尺寸");
        assert!(app.state.editor_session().is_none());
        source_handover(app, hwnd, item_id);
        LAST_POSITION.set(None);
        LAST_SIZE.set(DEFAULT_EDITOR_SIZE);
        app.state.editor_hwnd.store(0, Ordering::SeqCst);
    }

    /// `hwnd` 在 Z 序上是否排在 `other` 之上（它前面的窗口里没有 `other`）
    fn above(hwnd: isize, other: isize) -> bool {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{GetWindow, GW_HWNDPREV};
        let mut cursor = HWND(hwnd as *mut _);
        for _ in 0..256 {
            let Some(previous) = (unsafe { GetWindow(cursor, GW_HWNDPREV) }).ok() else {
                return true;
            };
            if previous.0 as isize == other {
                return false;
            }
            cursor = previous;
        }
        false
    }

    fn mouse_button(state: ElementState) -> WindowEvent {
        use slint::winit_030::winit::event::{DeviceId, MouseButton};
        WindowEvent::MouseInput {
            device_id: DeviceId::dummy(),
            state,
            button: MouseButton::Left,
        }
    }

    /// 来源窗口交接契约：进入编辑器后来源窗口留屏遮住首帧准备期，编辑窗
    /// 上屏后才停屏，关闭编辑窗回到原位。来源先撤会露出桌面（实机逐帧取证）
    fn source_handover(app: &App, hwnd: isize, item_id: &str) {
        // 复用本段的搜索窗作来源。句柄要等事件循环建好窗口，同启动期装配：
        // 首次取不到时跑一轮事件循环再装配
        let search_win = app.search.upgrade().expect("本段须有搜索窗口");
        let assemble = || overlay::silent_assemble_focusable(&search_win);
        let search_hwnd = assemble()
            .or_else(|| {
                pump(80);
                assemble()
            })
            .expect("搜索窗口句柄未就绪");
        app.state.search_hwnd.store(search_hwnd, Ordering::SeqCst);
        let origin = (120, 120);
        let place = || {
            search_win
                .window()
                .set_position(slint::PhysicalPosition::new(origin.0, origin.1));
        };
        place();
        app.state
            .set_search_session(crate::app_state::SearchSession {
                session_id: 7,
                target_window_hwnd: None,
            });
        app.state.begin_search_activation();

        open_from_search(app, item_id.into());
        assert_eq!(
            win32_ext::physical_rect(search_hwnd).unwrap().left,
            origin.0,
            "首帧准备期来源窗口必须留屏"
        );
        assert!(cloaked(hwnd), "来源窗口留屏期间编辑窗口保持遮罩");
        assert!(!app.state.is_search_active(), "进入编辑器即结束搜索激活");
        // 留屏的来源窗口点得到：让位期间的按下不得生效，等同已经停屏
        assert!(
            source_yielded_input(app, 1, &mouse_button(ElementState::Pressed)),
            "让位期间的来源窗口不得响应按下"
        );
        assert!(
            !source_yielded_input(app, 1, &mouse_button(ElementState::Released)),
            "释放照常放行"
        );
        assert!(
            !source_yielded_input(app, 0, &mouse_button(ElementState::Pressed)),
            "不是本次来源的窗口不受影响"
        );

        // 停屏只从解除遮罩起计时：遮罩期间来源必须一直留屏
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while cloaked(hwnd) && std::time::Instant::now() < deadline {
            assert!(!parked(search_hwnd), "编辑窗口显露之前来源窗口不得停屏");
            pump(5);
        }
        assert!(!cloaked(hwnd) && !parked(hwnd), "编辑窗口须完成显露");
        // 来源留屏期间编辑窗压在它上面，上屏时露出的才是编辑窗。事件循环
        // 卡顿超过停屏延时时采不到这段窗口期；逐帧时序由外部取证覆盖
        if !parked(search_hwnd) {
            assert!(
                above(hwnd, search_hwnd),
                "来源窗口留屏期间编辑窗口须压在它上面"
            );
        } else {
            println!("editor-handover 未采到来源窗口留屏的窗口期");
        }

        while !parked(search_hwnd) && std::time::Instant::now() < deadline {
            pump(10);
        }
        assert!(parked(search_hwnd), "编辑窗口上屏后来源窗口须已停屏");
        assert!(
            !window_control::is_topmost(hwnd),
            "来源窗口停屏后编辑窗口须退出置顶带"
        );

        close_editor(app, "handover_test");
        assert_eq!(
            win32_ext::physical_rect(search_hwnd).unwrap().left,
            origin.0,
            "关闭编辑窗口后来源窗口回到原位"
        );
        assert!(
            !source_yielded_input(app, 1, &mouse_button(ElementState::Pressed)),
            "编辑窗口关闭后来源窗口恢复响应"
        );

        app.state.end_search_activation();
        search::park_for_editor(app);
        app.state.set_search_session(Default::default());

        // 停屏延时期间来源被重新呼出：它已属于新会话，延后的停屏不得收走它
        place();
        app.state
            .set_search_session(crate::app_state::SearchSession {
                session_id: 8,
                target_window_hwnd: None,
            });
        app.state.begin_search_activation();
        open_from_search(app, item_id.into());
        app.state.begin_search_activation();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while cloaked(hwnd) && std::time::Instant::now() < deadline {
            pump(10);
        }
        assert!(!cloaked(hwnd), "编辑窗口须完成显露");
        pump(SOURCE_PARK_DELAY.as_millis() as u64 + 300);
        assert_eq!(
            win32_ext::physical_rect(search_hwnd).unwrap().left,
            origin.0,
            "来源窗口被重新呼出后不得被延后的停屏收走"
        );
        close_editor(app, "handover_revoked_test");

        app.state.end_search_activation();
        search::park_for_editor(app);
        app.state.set_search_session(Default::default());

        // 换来源重开会丢弃旧会话的延后停屏，而让位过滤随会话解除：准备期
        // 与停屏延时内重开，都须先把仍在让位的旧来源停掉，否则它留屏且可点
        let anchor = || {
            app.editor.upgrade().map(|win| HostAnchor {
                center: (100, 100),
                dpi: win.window().scale_factor(),
            })
        };
        for revealed in [false, true] {
            place();
            app.state
                .set_search_session(crate::app_state::SearchSession {
                    session_id: 9,
                    target_window_hwnd: None,
                });
            app.state.begin_search_activation();
            open_from_search(app, item_id.into());
            if revealed {
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                while cloaked(hwnd) && std::time::Instant::now() < deadline {
                    pump(10);
                }
                assert!(!cloaked(hwnd), "编辑窗口须完成显露");
                assert!(!parked(search_hwnd), "前置：停屏延时内来源窗口仍留屏");
            }
            show_editor(
                app,
                EditorSession {
                    item_id: item_id.into(),
                    return_to: 0,
                    ..Default::default()
                },
                anchor(),
            );
            assert!(
                parked(search_hwnd),
                "换来源重开时，须先停掉仍在让位的旧来源"
            );
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while cloaked(hwnd) && std::time::Instant::now() < deadline {
                pump(10);
            }
            assert!(!cloaked(hwnd), "换来源重开后编辑窗口须完成显露");
            pump(SOURCE_PARK_DELAY.as_millis() as u64 + 300);
            assert!(
                parked(search_hwnd) && !window_control::is_topmost(hwnd),
                "旧来源保持停屏，编辑窗口随新的延后停屏退出置顶带"
            );
            close_editor(app, "handover_other_source_test");

            app.state.end_search_activation();
            search::park_for_editor(app);
            app.state.set_search_session(Default::default());
        }
        app.state.search_hwnd.store(0, Ordering::SeqCst);
        pump(80);
    }
}

#[cfg(test)]
mod tests {
    use super::{cursor_line_col, resolve_target_position};
    use floatpaste_core::platform::windows::picker_position::ScreenRect;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> ScreenRect {
        ScreenRect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn cursor_line_col_counts_chars_and_clamps_offsets() {
        assert_eq!(cursor_line_col("", 0), (1, 1));
        assert_eq!(cursor_line_col("abc", 0), (1, 1));
        assert_eq!(cursor_line_col("abc", 3), (1, 4));
        assert_eq!(cursor_line_col("a\nb", 3), (2, 2));
        // 换行符之后即新行行首
        assert_eq!(cursor_line_col("a\nb", 2), (2, 1));
        // 中文按字符计列（每字 3 字节）
        assert_eq!(cursor_line_col("中文", 3), (1, 2));
        // offset 落在 char 中间：钳到前一个边界
        assert_eq!(cursor_line_col("中文", 4), (1, 2));
        // offset 越界：钳到文本末尾
        assert_eq!(cursor_line_col("ab", 99), (1, 3));
    }

    #[test]
    fn resolve_target_prefers_same_screen_memory() {
        let work = rect(0, 0, 1920, 1040);
        assert_eq!(
            resolve_target_position(Some((100, 90)), Some(work), Some((work, 800, 600))),
            Some((100, 90))
        );
    }

    #[test]
    fn resolve_target_drops_cross_screen_memory() {
        let main = rect(0, 0, 1920, 1040);
        let second = rect(1920, 0, 3840, 1040);
        // 记忆在另一块屏：弃记忆，落宿主屏工作区中央
        assert_eq!(
            resolve_target_position(Some((2000, 100)), Some(second), Some((main, 800, 600))),
            Some(((1920 - 800) / 2, (1040 - 600) / 2))
        );
    }

    #[test]
    fn resolve_target_rejects_offscreen_memory() {
        let work = rect(0, 0, 1920, 1040);
        // 工作区查询失败（memory_area=None）：弃记忆
        assert_eq!(
            resolve_target_position(Some((5, 5)), None, Some((work, 800, 600))),
            Some(((1920 - 800) / 2, (1040 - 600) / 2))
        );
        // 屏外点按最近屏也能查到工作区，须靠区内判断拦下停屏坐标
        assert_eq!(
            resolve_target_position(Some((-32000, -32000)), Some(work), Some((work, 800, 600))),
            Some(((1920 - 800) / 2, (1040 - 600) / 2))
        );
    }

    #[test]
    fn resolve_target_memory_survives_without_anchor() {
        let work = rect(0, 0, 1920, 1040);
        // 宿主信息缺失时不做屏匹配，记忆保底
        assert_eq!(
            resolve_target_position(Some((10, 20)), Some(work), None),
            Some((10, 20))
        );
        // 全部缺失：无可用位置，保持停屏
        assert_eq!(resolve_target_position(None, None, None), None);
    }
}
