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

mod content;
mod tags;

use content::*;
use tags::*;

#[cfg(test)]
pub(crate) mod load_error_tests;
#[cfg(test)]
mod reveal_tests;
#[cfg(test)]
mod tests;
