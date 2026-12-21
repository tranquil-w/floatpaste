//! 悬停预览 tooltip：400ms 延迟触发、请求失效、内容构建、排版度量与翻转定位。
//!
//! 对齐原版 useHoverTooltip + tooltip.html + TooltipWindow：
//! - 同一目标只计时一次，等待期更新锚点，显示后保持稳定；离开立即取消；
//! - 文本条目按需取全文（detail），图片条目解码原图预览（≤560×420）；
//!   静态文案模式（工具栏按钮提示）由调用方给定文案与锚点；
//! - 定位：宿主客户区原点 + 锚点×scale，在目标所在工作区翻转并约束；
//! - 点击穿透 + 置顶不激活显示（winit 样式重置统一交 overlay 公共层处理）。

use std::rc::Rc;
use std::sync::atomic::Ordering;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use floatpaste_core::domain::clip_item::{ClipItemSummary, TextKind};
use floatpaste_core::platform::windows::active_app::ActiveAppResolver;
use floatpaste_core::platform::windows::picker_position::{
    primary_monitor_work_area, work_area_from_point, ScreenPoint, ScreenRect,
};
use floatpaste_core::platform::windows::window_control;
use floatpaste_core::services::clip_display::{
    clip_type_label, file_count_label, format_file_size,
};
use floatpaste_core::services::time_format::format_relative_time_or_unused;

use crate::app::App;
use crate::overlay::{self, ForegroundPolicy};
use crate::thumbnails;
use crate::win32_ext;
use crate::{TooltipLine, TooltipMetaBadge, TooltipWindow};

const SHOW_DELAY_MS: u64 = 400;
/// 鼠标右下偏移（逻辑像素）
const OFFSET_X: f32 = 12.0;
const OFFSET_Y: f32 = 16.0;
/// 内容与窗口约束（对齐 tooltip.html；卡片 padding/边框读 slint 属性）
const MAX_WIDTH: f32 = 600.0;
const MIN_WIDTH: f32 = 120.0;
const IMAGE_MAX_WIDTH: f32 = 560.0;
const IMAGE_MAX_HEIGHT: f32 = 420.0;
/// 小图的最长边放大到可辨认的预览尺寸，元信息保留原始像素尺寸。
const IMAGE_MIN_LONG_EDGE: f32 = 160.0;
/// 高度安全余量：逐行 ceil 后度量误差极小，1px 保险即可（由 slint 底部
/// 弹性占位吸收，下边距与四周一致）
const HEIGHT_SAFETY: f32 = 1.0;
/// 静态提示为单行短文案，余量收小避免卡片下方留白
const HEIGHT_SAFETY_STATIC: f32 = 4.0;
/// 静态提示的宽度下限：单行短文案不需要长文预览的阅读下限
const MIN_WIDTH_STATIC: f32 = 40.0;

thread_local! {
    static HOVER: std::cell::RefCell<HoverState> = std::cell::RefCell::new(HoverState::default());
}

#[derive(Default)]
struct HoverState {
    token: u64,
    request: Option<HoverRequest>,
    loading: bool,
    queued: Option<PreviewRequest>,
}

struct HoverRequest {
    host: HoverHost,
    target: HoverTarget,
    anchor: (f32, f32),
}

#[derive(PartialEq)]
enum HoverTarget {
    Item(String),
    Static(String, u32, u32),
}

impl HoverState {
    fn start(&mut self, host: HoverHost, target: HoverTarget, anchor: (f32, f32)) -> Option<u64> {
        if let Some(request) = &mut self.request {
            if request.host.hwnd == host.hwnd && request.target == target {
                request.anchor = anchor;
                return None;
            }
        }
        self.token = self.token.wrapping_add(1);
        self.queued = None;
        self.request = Some(HoverRequest {
            host,
            target,
            anchor,
        });
        Some(self.token)
    }

    fn cancel(&mut self) {
        self.token = self.token.wrapping_add(1);
        self.request = None;
        self.queued = None;
    }
}

fn is_current(app: &App, token: u64) -> bool {
    let host = HOVER.with(|state| {
        let state = state.borrow();
        state
            .request
            .as_ref()
            .filter(|_| state.token == token)
            .map(|r| r.host)
    });
    host.is_some_and(|host| (host.is_active)(app))
}

fn current_anchor() -> (f32, f32) {
    HOVER.with(|state| {
        state
            .borrow()
            .request
            .as_ref()
            .map_or((0.0, 0.0), |r| r.anchor)
    })
}

fn park(app: &App) {
    let hwnd = app.state.tooltip_hwnd.load(Ordering::SeqCst);
    if hwnd != 0 {
        window_control::set_window_position_no_activate(hwnd, PARKED_POS.0, PARKED_POS.1);
    }
}

enum Payload {
    Text(String),
    Files(Vec<String>),
    /// None = 图片解码失败，清空旧图并显示失败文案
    Image(Option<slint::Image>),
}

/// tooltip 宿主上下文：定位基准窗口与会话活跃判定
/// （速贴与搜索窗口共用同一个 tooltip 窗口）
#[derive(Clone, Copy)]
pub struct HoverHost {
    /// 宿主窗口句柄（tooltip 以其原点 + 条目内鼠标坐标定位；缩放由
    /// render 按句柄实时取 DPI）
    pub hwnd: isize,
    /// 到点显示前复查宿主会话是否仍活跃（会话结束则放弃显示）
    pub is_active: fn(&App) -> bool,
}

/// 停屏坐标（Windows 坐标下限）：保持 Win32 可见，隐藏期重绘照常
const PARKED_POS: (i32, i32) = (-32000, -32000);

fn picker_is_active(app: &App) -> bool {
    app.state.is_picker_active()
}

/// 速贴面板悬停调度（条目索引取自速贴列表缓存）
pub fn schedule(app: &App, index: usize, mouse_x: f32, mouse_y: f32) {
    let Some(item) = app.state.item_at(index) else {
        return;
    };
    let host = HoverHost {
        hwnd: app.state.picker_hwnd.load(Ordering::SeqCst),
        is_active: picker_is_active,
    };
    schedule_with(app, host, item, mouse_x, mouse_y);
}

/// 同一条目只安排一次计时，等待与加载期间更新锚点，显示后不重复排版。
pub fn schedule_with(
    app: &App,
    host: HoverHost,
    item: ClipItemSummary,
    mouse_x: f32,
    mouse_y: f32,
) {
    if !(host.is_active)(app) {
        return;
    }
    let Some(token) = HOVER.with(|state| {
        state
            .borrow_mut()
            .start(host, HoverTarget::Item(item.id.clone()), (mouse_x, mouse_y))
    }) else {
        return;
    };
    park(app);
    let host_hwnd = host.hwnd;
    let app = app.clone();

    slint::Timer::single_shot(std::time::Duration::from_millis(SHOW_DELAY_MS), move || {
        if !is_current(&app, token) {
            return;
        }

        let request = PreviewRequest {
            token,
            host_hwnd,
            item,
        };
        let ready = HOVER.with(|state| {
            let mut state = state.borrow_mut();
            if state.loading {
                state.queued = Some(request);
                None
            } else {
                state.loading = true;
                Some(request)
            }
        });
        if let Some(request) = ready {
            load_preview(app, request);
        }
    });
}

struct PreviewRequest {
    token: u64,
    host_hwnd: isize,
    item: ClipItemSummary,
}

// Slint 图像只在事件循环中构造。所有宿主共用一个在途预览和最新一个等待项。
enum PreviewData {
    Text(String),
    Files(Vec<String>),
    Image(Option<thumbnails::RawImage>),
}

fn load_preview(app: App, request: PreviewRequest) {
    let PreviewRequest {
        token,
        host_hwnd,
        item,
    } = request;
    let dpi = if item.r#type == "image" && host_hwnd > 0 {
        win32_ext::window_dpi(host_hwnd) as f32 / 96.0
    } else {
        1.0
    };
    std::thread::spawn(move || {
        let data = if item.r#type == "image" {
            let raw = item.image_path.as_deref().and_then(|path| {
                thumbnails::load_preview_image_raw(
                    app.core(),
                    path,
                    (IMAGE_MAX_WIDTH * dpi).ceil().max(1.0) as u32,
                    (IMAGE_MAX_HEIGHT * dpi).ceil().max(1.0) as u32,
                )
            });
            PreviewData::Image(raw)
        } else {
            match app.core().repository.get_item_detail(&item.id) {
                Ok(detail) if item.r#type == "file" && !detail.file_paths.is_empty() => {
                    PreviewData::Files(detail.file_paths)
                }
                Ok(detail) if !detail.full_text.trim().is_empty() => {
                    let mut text = detail.full_text;
                    text.truncate(text.trim_end().len());
                    PreviewData::Text(text)
                }
                result => {
                    if let Err(error) = result {
                        tracing::warn!("悬停详情读取失败，回退到摘要: {error}");
                    }
                    PreviewData::Text(item.content_preview.trim_end().to_owned())
                }
            }
        };
        let _ = slint::invoke_from_event_loop(move || {
            let next = HOVER.with(|state| {
                let mut state = state.borrow_mut();
                state.loading = false;
                state.queued.take()
            });
            if let Some(next) = next.filter(|next| is_current(&app, next.token)) {
                HOVER.with(|state| state.borrow_mut().loading = true);
                load_preview(app, next);
            } else if is_current(&app, token) {
                let payload = match data {
                    PreviewData::Text(text) => Payload::Text(text),
                    PreviewData::Files(files) => Payload::Files(files),
                    PreviewData::Image(raw) => Payload::Image(raw.map(thumbnails::image_from_rgba)),
                };
                let (mouse_x, mouse_y) = current_anchor();
                render(&app, host_hwnd, &item, mouse_x, mouse_y, payload, token);
            }
        });
    });
}

/// 静态文案提示（工具栏按钮等固定文案）：文案与锚点由调用方给定，
/// anchor 为宿主窗口坐标（通常取按钮下方）。400ms 延迟与请求失效令牌
/// 与条目预览共用，悬停目标切换时互相打断
pub fn schedule_static(app: &App, host: HoverHost, text: String, anchor_x: f32, anchor_y: f32) {
    if !(host.is_active)(app) {
        return;
    }
    let Some(token) = HOVER.with(|state| {
        state.borrow_mut().start(
            host,
            HoverTarget::Static(text.clone(), anchor_x.to_bits(), anchor_y.to_bits()),
            (anchor_x, anchor_y),
        )
    }) else {
        return;
    };
    park(app);
    let host_hwnd = host.hwnd;
    let app = app.clone();

    slint::Timer::single_shot(std::time::Duration::from_millis(SHOW_DELAY_MS), move || {
        if !is_current(&app, token) {
            return;
        }
        render_static(&app, host_hwnd, &text, anchor_x, anchor_y, token);
    });
}

/// 取消挂起的显示并隐藏当前 tooltip（离开条目/会话结束/粘贴前调用）
pub fn cancel(app: &App) {
    HOVER.with(|state| state.borrow_mut().cancel());
    // 收起 = 停屏（对齐速贴/搜索）：SW_HIDE 隐藏期 winit 抑制重绘，会让
    // 下一次显示（尺寸往往不同）首帧残缺闪烁；停屏保持表面可正常
    // resize/重绘，移上屏即完整内容。几何走裸 SetWindowPos（绝不激活）
    park(app);
}

pub(crate) fn discard_history_view(app: &App) {
    cancel(app);
    if let Some(win) = app.tooltip.upgrade() {
        win.set_content_text("".into());
        win.set_source_app("".into());
        win.set_time_text("".into());
        win.set_image(slint::Image::default());
    }
}

fn render(
    app: &App,
    host_hwnd: isize,
    item: &ClipItemSummary,
    mouse_x: f32,
    mouse_y: f32,
    payload: Payload,
    token: u64,
) {
    if !is_current(app, token) {
        return;
    }
    let Some(win) = app.tooltip.upgrade() else {
        return;
    };
    // 共享窗口不能把上一张图当成当前解码失败的占位。
    win.set_image(slint::Image::default());
    let payload = match payload {
        Payload::Image(None) => Payload::Text("图片预览加载失败".into()),
        payload => payload,
    };
    // 条目预览总是带元信息行（静态提示可能刚用过 simple-mode）
    win.set_simple_mode(false);
    // 字体在度量前切换；正文与两个标尺共用此属性，避免窗口尺寸失配。
    win.set_content_font_family(
        if item.r#type == "text" && item.text_kind == TextKind::Code {
            "Consolas".into()
        } else {
            SharedString::default()
        },
    );

    let dpi = if host_hwnd > 0 {
        win32_ext::window_dpi(host_hwnd) as f32 / 96.0
    } else {
        win.window().scale_factor()
    };

    let (max_width, max_height) = card_limits(&win, host_hwnd, dpi, (mouse_x, mouse_y));
    let inset_h = win.get_card_inset_h();
    let chrome_v = win.get_card_chrome_v();
    // ── 元信息 ──
    let badges = build_badges(item);
    win.set_badges(ModelRc::new(Rc::new(VecModel::from(badges.clone()))));
    win.set_source_app(item.source_app.as_deref().unwrap_or_default().into());
    win.set_time_text(
        format!(
            "最近活动 · {}",
            format_relative_time_or_unused(
                item.last_used_at
                    .as_deref()
                    .or(Some(item.created_at.as_str())),
            )
        )
        .into(),
    );

    // 卡片宽不得小于元信息行的自然需求（徽章组 + 来源 + 时间 + 行内
    // 间距 6px，与 tooltip.slint 元信息行布局对齐）：正文短于元信息
    // 时只按正文定宽会把行尾时间裁掉
    let content_font = win.get_content_font_family();
    win.set_content_font_family(SharedString::default());
    let meta_content_width = {
        let badge_w: f32 = badges
            .iter()
            .map(|b| {
                win.invoke_measure_natural_width(b.text.clone())
                    + if b.kind == 0 { 10.0 } else { 0.0 }
            })
            .sum::<f32>()
            + 6.0 * badges.len().saturating_sub(1) as f32;
        let source_w = win.invoke_measure_natural_width(win.get_source_app());
        let time_w = win.invoke_measure_natural_width(win.get_time_text());
        badge_w + 6.0 + source_w + 6.0 + time_w
    };
    win.set_content_font_family(content_font);
    let min_content_width =
        (meta_content_width + inset_h).clamp(MIN_WIDTH.min(max_width), max_width) - inset_h;
    let content_budget =
        (max_height - chrome_v - HEIGHT_SAFETY - win.get_content_bottom_gap()).max(0.0);
    win.set_preview_truncated(false);
    let (content_width, content_height) = match &payload {
        Payload::Text(text) => {
            win.set_has_image(false);
            layout_text(
                &win,
                text,
                min_content_width,
                max_width - inset_h,
                content_budget,
            )
        }
        Payload::Files(paths) => {
            win.set_has_image(false);
            layout_lines(
                &win,
                paths.iter().map(String::as_str),
                true,
                min_content_width,
                max_width - inset_h,
                content_budget,
            )
        }
        Payload::Image(image) => {
            let image = image.as_ref().expect("失败图片在排版前转换为文案");
            let w = item
                .image_width
                .filter(|v| *v > 0)
                .map_or(image.size().width as f32 / dpi, |v| v as f32);
            let h = item
                .image_height
                .filter(|v| *v > 0)
                .map_or(image.size().height as f32 / dpi, |v| v as f32);
            let ratio = ((max_width - inset_h).min(IMAGE_MAX_WIDTH) / w)
                .min(content_budget.min(IMAGE_MAX_HEIGHT) / h)
                .min((IMAGE_MIN_LONG_EDGE / w.max(h)).max(1.0));
            let display_w = (w * ratio).floor().max(1.0);
            let display_h = (h * ratio).floor().max(1.0);
            win.set_image(image.clone());
            win.set_has_image(true);
            win.set_image_width(display_w);
            win.set_image_height(display_h);
            (display_w.max(min_content_width), display_h)
        }
    };
    let width = content_width + inset_h;
    let height = content_height + win.get_content_bottom_gap() + chrome_v + HEIGHT_SAFETY;
    present(
        app,
        &win,
        host_hwnd,
        dpi,
        width,
        height,
        (mouse_x + OFFSET_X, mouse_y + OFFSET_Y),
        token,
    );
}

/// 只为有限前缀排版；超出高度时截到完整字符，保留元信息与截断提示的位置。
fn layout_text(
    win: &TooltipWindow,
    text: &str,
    min_width: f32,
    max_width: f32,
    max_height: f32,
) -> (f32, f32) {
    layout_lines(
        win,
        text.split('\n'),
        false,
        min_width,
        max_width,
        max_height,
    )
}

fn layout_lines<'a>(
    win: &TooltipWindow,
    mut source: impl Iterator<Item = &'a str>,
    wrap_paths: bool,
    min_width: f32,
    max_width: f32,
    max_height: f32,
) -> (f32, f32) {
    const MAX_CHARS: usize = 4096;
    const MAX_SOURCE_LINES: usize = 32;
    win.set_wrap_paths(wrap_paths);
    let mut remaining = MAX_CHARS;
    let mut raw_lines = Vec::new();
    let mut source_truncated = false;
    for line in source.by_ref().take(MAX_SOURCE_LINES) {
        let end = line
            .char_indices()
            .nth(remaining)
            .map_or(line.len(), |(i, _)| i);
        let prefix = &line[..end];
        remaining = remaining.saturating_sub(prefix.chars().count() + 1);
        let text = if wrap_paths {
            prefix
        } else {
            prefix.trim_end()
        };
        raw_lines.push(TooltipLine {
            text: if text.is_empty() {
                " ".into()
            } else {
                text.into()
            },
            height: 0.0,
        });
        if end < line.len() {
            source_truncated = true;
            break;
        }
    }
    source_truncated |= source.next().is_some();
    let natural = raw_lines
        .iter()
        .map(|line| win.invoke_measure_natural_width(line.text.clone()))
        .fold(min_width, f32::max);
    let mut width = natural.clamp(min_width, max_width);
    let spacing = win.get_content_line_spacing();
    let measure = |width| {
        raw_lines
            .iter()
            .map(|line| TooltipLine {
                height: win.invoke_measure_text(line.text.clone(), width).ceil(),
                ..line.clone()
            })
            .collect::<Vec<_>>()
    };
    let total_height = |lines: &[TooltipLine]| {
        lines.iter().map(|l| l.height).sum::<f32>() + spacing * lines.len().saturating_sub(1) as f32
    };
    let mut measured = measure(width);
    if source_truncated || total_height(&measured) > max_height {
        let notice_width = win
            .invoke_measure_simple_width(win.get_truncation_notice())
            .ceil()
            + 2.0;
        let wider = width.max(notice_width).min(max_width);
        if wider > width {
            width = wider;
            measured = measure(width);
        }
    }
    let truncated = source_truncated || total_height(&measured) > max_height;
    let budget = if truncated {
        (max_height - win.get_notice_height() - spacing).max(0.0)
    } else {
        max_height
    };
    let mut lines = Vec::new();
    let mut height = 0.0;
    for line in measured {
        let gap = if lines.is_empty() { 0.0 } else { spacing };
        let remaining = budget - height - gap;
        if line.height <= remaining {
            height += gap + line.height;
            lines.push(line);
        } else {
            // 长单行也只度量有界前缀；二分字符边界使中文和 emoji 保持完整 UTF-8。
            let ends: Vec<usize> = line
                .text
                .char_indices()
                .map(|(i, _)| i)
                .chain(std::iter::once(line.text.len()))
                .collect();
            let (mut lo, mut hi) = (0, ends.len());
            while lo + 1 < hi {
                let mid = (lo + hi) / 2;
                let candidate: SharedString = format!("{}…", &line.text[..ends[mid]]).into();
                if win.invoke_measure_text(candidate, width).ceil() <= remaining {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            let text: SharedString = format!("{}…", &line.text[..ends[lo]]).into();
            let clipped_height = win.invoke_measure_text(text.clone(), width).ceil();
            if clipped_height <= remaining {
                height += gap + clipped_height;
                lines.push(TooltipLine {
                    text,
                    height: clipped_height,
                });
            }
            break;
        }
    }
    if truncated {
        height += win.get_notice_height() + if lines.is_empty() { 0.0 } else { spacing };
    }
    win.set_preview_truncated(truncated);
    win.set_content_lines(ModelRc::new(Rc::new(VecModel::from(lines))));
    (width, height)
}

fn screen_anchor(host_hwnd: isize, anchor: (f32, f32), dpi: f32) -> ScreenPoint {
    let (x, y) = win32_ext::client_origin(host_hwnd).unwrap_or_default();
    ScreenPoint {
        x: x + (anchor.0 * dpi).round() as i32,
        y: y + (anchor.1 * dpi).round() as i32,
    }
}

fn work_area(point: ScreenPoint) -> Option<ScreenRect> {
    work_area_from_point(point)
        .or_else(|_| primary_monitor_work_area())
        .ok()
}

fn card_limits(win: &TooltipWindow, host_hwnd: isize, dpi: f32, anchor: (f32, f32)) -> (f32, f32) {
    let margin = 2.0 * win.get_shadow_margin();
    let area = work_area(screen_anchor(host_hwnd, anchor, dpi));
    let width = area.map_or(MAX_WIDTH, |r| r.width() as f32 / dpi - margin - 8.0);
    let height = area.map_or(480.0, |r| r.height() as f32 / dpi - margin - 8.0);
    (width.min(MAX_WIDTH).max(40.0), height.min(480.0).max(80.0))
}

/// 静态提示渲染：单行短文案（text-xs/medium），无元信息行，锚点取按钮下方
fn render_static(
    app: &App,
    host_hwnd: isize,
    text: &str,
    anchor_x: f32,
    anchor_y: f32,
    token: u64,
) {
    if !is_current(app, token) {
        return;
    }
    let Some(win) = app.tooltip.upgrade() else {
        return;
    };
    let dpi = if host_hwnd > 0 {
        win32_ext::window_dpi(host_hwnd) as f32 / 96.0
    } else {
        win.window().scale_factor()
    };

    let (max_width, _) = card_limits(&win, host_hwnd, dpi, (anchor_x, anchor_y));
    let natural_width = win.invoke_measure_simple_width(text.into());
    let width = (natural_width + win.get_card_inset_h()).clamp(MIN_WIDTH_STATIC, max_width);
    let height =
        win.get_simple_line_height() + win.get_card_chrome_v_simple() + HEIGHT_SAFETY_STATIC;

    win.set_simple_mode(true);
    win.set_has_image(false);
    win.set_content_text(text.into());
    win.set_badges(ModelRc::new(Rc::new(VecModel::from(Vec::new()))));
    // 气泡水平居中于锚点（锚点=按钮中心，比「左缘对齐」观感正；
    // 越界翻转仍在 resolve_position 兜底）
    present(
        app,
        &win,
        host_hwnd,
        dpi,
        width,
        height,
        (anchor_x - width / 2.0, anchor_y),
        token,
    );
}

/// 定尺寸、定位并显示：条目预览与静态提示共用的收尾（anchor 已含偏移）
#[allow(clippy::too_many_arguments)]
fn present(
    app: &App,
    win: &TooltipWindow,
    host_hwnd: isize,
    dpi: f32,
    width: f32,
    height: f32,
    anchor: (f32, f32),
    token: u64,
) {
    if !is_current(app, token) {
        return;
    }
    // 柔影留边（单一来源 tooltip.slint shadow-margin，此处读同源值）：
    // 窗口比卡片大四周 margin——柔影画在卡外圈，贴内容尺寸的窗口没有
    // 落影面；锚点反补 margin 让卡片仍落在原锚点，越界翻转按窗口全尺寸
    let margin = win.get_shadow_margin();
    let physical_w = ((width + 2.0 * margin) * dpi).round().max(1.0) as u32;
    let physical_h = ((height + 2.0 * margin) * dpi).round().max(1.0) as u32;
    let tooltip_hwnd = app.state.tooltip_hwnd.load(Ordering::SeqCst);
    let prev_foreground = ActiveAppResolver::current_foreground_hwnd();
    if tooltip_hwnd == 0 {
        // 装配失败降级：裸 Slint show，可接受激活副作用
        let _ = win.window().show();
        return;
    }
    // 出现动画从透明起步：重绘落盘期间不可见，上屏后置 true 渐显
    win.set_appear(false);
    // 尺寸在停屏态落定：停屏窗口对 winit 保持「已显示」，resize 的重绘
    // 在屏外完成、无观感（SW_HIDE 隐藏期重绘被抑制是先前显示闪烁的根源）。
    // 几何一律走裸 SetWindowPos：只动几何、绝不激活（为何严格：
    // 见 docs/no-focus-picker.md 坑九）
    window_control::set_window_bounds(
        tooltip_hwnd,
        PARKED_POS.0,
        PARKED_POS.1,
        physical_w as i32,
        physical_h as i32,
    );

    win32_ext::apply_overlay_style(tooltip_hwnd, true);
    let _ = window_control::remove_window_system_menu(tooltip_hwnd);

    // 移上屏前等重绘落盘（debug 构建整帧渲染可达百余 ms；release 快，
    // 一拍即成）。到点先暖表面（把最终帧同步泵进表面）再平移上屏——
    // 移动不触发重绘，首帧即完整内容；上屏后 16ms 补泵兜底
    let reveal_delay_ms = if cfg!(debug_assertions) { 200 } else { 16 };
    // 以悬停目标选屏，避免居中后的左上角落到相邻屏幕。
    let reference = screen_anchor(host_hwnd, current_anchor(), dpi);
    let win_cb = win.as_weak();
    let app = app.clone();
    slint::Timer::single_shot(
        std::time::Duration::from_millis(reveal_delay_ms),
        move || {
            // 窗口已销毁则放弃（仅作生命周期检查，几何走裸 Win32）
            if win_cb.upgrade().is_none() {
                return;
            }
            // 期间有新的悬停请求或取消（令牌递增）则放弃本次显示
            if !is_current(&app, token) {
                return;
            }
            win32_ext::warm_surface(tooltip_hwnd);
            // ── 定位：宿主窗口原点 + 锚点×scale，越界按光标翻转 ──
            let position = resolve_position(
                host_hwnd,
                anchor.0 - margin,
                anchor.1 - margin,
                dpi,
                physical_w,
                physical_h,
                reference,
            );
            window_control::set_window_bounds(
                tooltip_hwnd,
                position.0,
                position.1,
                physical_w as i32,
                physical_h as i32,
            );
            // 置顶不激活、前台若被抢则归还（RestoreIfStolen 双保险：归还后
            // 须把 tooltip 抬回置顶带顶部，宿主同为置顶会盖住它）
            let restore =
                prev_foreground.map_or(ForegroundPolicy::Keep, ForegroundPolicy::RestoreIfStolen);
            let app_for_overlay = app.clone();
            overlay::after_show(
                tooltip_hwnd,
                true,
                restore,
                ForegroundPolicy::Keep,
                move || is_current(&app_for_overlay, token),
            );
            let app_for_appear = app.clone();
            slint::Timer::single_shot(std::time::Duration::from_millis(16), move || {
                if !is_current(&app_for_appear, token) {
                    return;
                }
                if let Some(win) = win_cb.upgrade() {
                    win.set_appear(true);
                }
                win32_ext::warm_surface(tooltip_hwnd);
            });
            slint::Timer::single_shot(std::time::Duration::from_millis(60), move || {
                if !is_current(&app, token) {
                    return;
                }
                if ActiveAppResolver::current_foreground_hwnd() == Some(tooltip_hwnd)
                    && ActiveAppResolver::restore_foreground_window(host_hwnd)
                {
                    window_control::set_window_topmost_no_activate(tooltip_hwnd);
                }
            });
        },
    );
}

/// 定位与翻转（对齐 TooltipWindow::resolve_clamped_position：
/// anchor 为相对宿主**客户区**原点的逻辑锚点（已含偏移），默认向右下
/// 展开，超出工作区时按锚点翻到对侧，再约束四条边）
fn resolve_position(
    picker_hwnd: isize,
    anchor_x: f32,
    anchor_y: f32,
    scale: f32,
    width: u32,
    height: u32,
    reference: ScreenPoint,
) -> (i32, i32) {
    // 基准 = 客户区原点（ClientToScreen 0,0）：Slint 的 absolute-position
    // 相对客户区，而带框窗口（编辑/设置）的 GetWindowRect 含标题栏与边框，
    // 以窗口 rect 为基准会让 tooltip 偏移一个非客户区高度；无框窗口两者重合
    let point = screen_anchor(picker_hwnd, (anchor_x, anchor_y), scale);
    work_area(reference).map_or((point.x, point.y), |area| {
        fit_position(point, (width, height), area, (4.0 * scale).round() as i32)
    })
}

fn fit_position(point: ScreenPoint, size: (u32, u32), area: ScreenRect, gap: i32) -> (i32, i32) {
    let (w, h) = (size.0 as i32, size.1 as i32);
    let x = if point.x + w > area.right {
        point.x - w - gap
    } else {
        point.x
    };
    let y = if point.y + h > area.bottom {
        point.y - h - gap
    } else {
        point.y
    };
    (
        x.clamp(area.left, (area.right - w).max(area.left)),
        y.clamp(area.top, (area.bottom - h).max(area.top)),
    )
}

/// 构建类型与内容属性；宽度计算复用同一数据。
fn build_badges(item: &ClipItemSummary) -> Vec<TooltipMetaBadge> {
    let mut badges: Vec<TooltipMetaBadge> = Vec::new();
    badges.push(TooltipMetaBadge {
        kind: 0,
        text: clip_type_label(item).into(),
    });
    if item.r#type == "image" {
        if let (Some(width), Some(height)) = (item.image_width, item.image_height) {
            badges.push(TooltipMetaBadge {
                kind: 1,
                text: SharedString::from(format!("{width} × {height}")),
            });
        }
        if let Some(format) = &item.image_format {
            badges.push(TooltipMetaBadge {
                kind: 2,
                text: SharedString::from(format.to_uppercase()),
            });
        }
        if let Some(size) = format_file_size(item.file_size) {
            badges.push(TooltipMetaBadge {
                kind: 1,
                text: size.into(),
            });
        }
    } else if item.r#type == "file" {
        if let Some(counts) = file_count_label(item) {
            badges.push(TooltipMetaBadge {
                kind: 1,
                text: counts.into(),
            });
        }
    }
    badges
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_keeps_deadline_and_invalidates_previous_target() {
        let host = HoverHost {
            hwnd: 1,
            is_active: |_| true,
        };
        let mut state = HoverState::default();
        let first = state
            .start(host, HoverTarget::Item("a".into()), (1.0, 2.0))
            .unwrap();
        assert_eq!(
            state.start(host, HoverTarget::Item("a".into()), (3.0, 4.0)),
            None
        );
        assert_eq!(state.token, first, "同一条目移动不能重置期限");
        assert_eq!(state.request.as_ref().unwrap().anchor, (3.0, 4.0));
        let second = state
            .start(host, HoverTarget::Item("b".into()), (3.0, 4.0))
            .unwrap();
        assert_ne!(second, first);
        state.cancel();
        assert!(state.request.is_none());
        assert_ne!(state.token, second, "取消使所有旧回调失效");
        let other_host = HoverHost { hwnd: 2, ..host };
        let third = state
            .start(host, HoverTarget::Item("b".into()), (0.0, 0.0))
            .unwrap();
        assert_ne!(
            state.start(other_host, HoverTarget::Item("b".into()), (0.0, 0.0)),
            Some(third)
        );
    }

    #[test]
    fn position_flips_and_clamps_on_negative_monitor() {
        let area = ScreenRect {
            left: -800,
            top: -600,
            right: 0,
            bottom: 0,
        };
        for point in [
            (-799, -599),
            (-10, -599),
            (-799, -10),
            (-10, -10),
            (-900, -700),
        ] {
            let (x, y) = fit_position(
                ScreenPoint {
                    x: point.0,
                    y: point.1,
                },
                (600, 480),
                area,
                4,
            );
            assert!(x >= area.left && x + 600 <= area.right);
            assert!(y >= area.top && y + 480 <= area.bottom);
        }
        assert_eq!(
            fit_position(ScreenPoint { x: -10, y: -10 }, (200, 100), area, 4),
            (-214, -114)
        );
    }
}

#[cfg(test)]
pub(crate) mod headless_contract_tests {
    use super::*;
    use crate::app_state::SharedState;
    use floatpaste_core::{
        domain::clip_item::{NewClipFileItem, NormalizedClipFile},
        domain::settings::UserSetting,
        repository::sqlite_repository::SqliteRepository,
        services::{image_storage::ImageStorage, normalize_service::NormalizeService},
        state::CoreState,
    };
    use std::{
        path::Path,
        sync::Arc,
        time::{Duration, Instant},
    };

    fn pump(ms: u64) {
        slint::Timer::single_shot(Duration::from_millis(ms), || {
            slint::quit_event_loop().unwrap()
        });
        slint::run_event_loop_until_quit().unwrap();
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !condition() {
            assert!(Instant::now() < deadline, "等待悬浮气泡状态超时");
            pump(8);
        }
    }

    pub(crate) fn run() {
        use slint::Model;
        let dir = std::env::temp_dir().join(format!("floatpaste-tooltip-{}", std::process::id()));
        let repository = SqliteRepository::new(Path::new(":memory:")).unwrap();
        let item = repository
            .save_text_item(
                &NormalizeService::normalize_text("中文与 emoji 🦀 的预览", None).unwrap(),
            )
            .unwrap()
            .to_summary();
        let core = CoreState::new(
            repository,
            ImageStorage::new(dir.clone()).unwrap(),
            UserSetting::default(),
        );
        let win = TooltipWindow::new().unwrap();
        // winit 延迟创建 HWND，先在屏外完成首次 show 和消息泵。
        win.window()
            .set_position(slint::PhysicalPosition::new(PARKED_POS.0, PARKED_POS.1));
        win.show().unwrap();
        pump(100);
        let app = App {
            state: Arc::new(SharedState::new(core)),
            tooltip: win.as_weak(),
            picker: Default::default(),
            tray_menu: Default::default(),
            search: Default::default(),
            editor: Default::default(),
            settings: Default::default(),
        };
        let hwnd = overlay::silent_assemble_parked(&win).unwrap();
        app.state.tooltip_hwnd.store(hwnd, Ordering::SeqCst);
        app.state.begin_picker_activation();
        let host = HoverHost {
            hwnd: 0,
            is_active: picker_is_active,
        };
        cancel(&app);

        // 移动不重置 400ms；显示后也不能重新停屏、改锚点或淡入。
        schedule_with(&app, host, item.clone(), 100.0, 100.0);
        pump(220);
        assert_eq!(win.get_content_lines().row_count(), 0);
        schedule_with(&app, host, item.clone(), 120.0, 120.0);
        pump(230);
        assert!(
            win.get_content_lines().row_count() > 0,
            "首次进入后的期限不能被移动延后"
        );
        wait_until(|| {
            win.get_appear() && win32_ext::physical_rect(hwnd).unwrap().left != PARKED_POS.0
        });
        assert!(win.get_time_text().starts_with("最近活动 · "));
        assert!(win.get_source_app().is_empty(), "缺失来源不占用文案空间");
        let rect = win32_ext::physical_rect(hwnd).unwrap();
        schedule_with(&app, host, item.clone(), 240.0, 240.0);
        pump(80);
        assert_eq!(win32_ext::physical_rect(hwnd).unwrap(), rect);
        assert!(win.get_appear());

        // 按钮与条目共享窗口，切换立即收起；取消阻止旧请求复活。
        schedule_static(&app, host, "保存（Ctrl+S）".into(), 300.0, 200.0);
        assert_eq!(win32_ext::physical_rect(hwnd).unwrap().left, PARKED_POS.0);
        cancel(&app);
        win.set_appear(false);
        pump(700);
        assert!(!win.get_appear());
        assert_eq!(win32_ext::physical_rect(hwnd).unwrap().left, PARKED_POS.0);

        // 显屏后的延迟渐显不得越过取消。
        schedule_static(&app, host, "关闭".into(), 300.0, 200.0);
        wait_until(|| win32_ext::physical_rect(hwnd).unwrap().left != PARKED_POS.0);
        cancel(&app);
        win.set_appear(false);
        pump(100);
        assert!(!win.get_appear());

        // 进入预热后结束宿主会话，显屏回调仍须重新检查活跃状态。结束排在
        // 悬停延迟到点的下一拍：此时渲染已同步排定显屏。预热期在 release
        // 构建里只有 16ms，按固定时长泵帧卡不进「已排定、未上屏」的窗口。
        schedule_static(&app, host, "失效会话".into(), 300.0, 200.0);
        let app_for_end = app.clone();
        slint::Timer::single_shot(Duration::from_millis(SHOW_DELAY_MS + 1), move || {
            app_for_end.state.end_picker_activation();
        });
        pump(750);
        assert_eq!(win32_ext::physical_rect(hwnd).unwrap().left, PARKED_POS.0);
        app.state.begin_picker_activation();

        let paths: Vec<String> = [
            r"D:\项目资料\发布准备\产品使用说明🦀.pdf",
            r"C:\备份\产品使用说明🦀.pdf",
            r"\\server\share\设计资源\",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let file_item = app
            .core()
            .repository
            .save_file_item(&NewClipFileItem {
                normalized: NormalizedClipFile {
                    preview_text: "2 个文件，1 个文件夹".into(),
                    search_text: "产品资料".into(),
                    hash: "tooltip-file-preview".into(),
                    file_count: 3,
                    directory_count: 1,
                    total_size: None,
                    file_paths: paths.clone(),
                },
                source_app: Some("资源管理器".into()),
            })
            .unwrap()
            .to_summary();
        schedule_with(&app, host, file_item.clone(), 100.0, 100.0);
        wait_until(|| win.get_appear() && win.get_content_lines().row_count() == paths.len());
        for (line, path) in win.get_content_lines().iter().zip(&paths) {
            assert_eq!(line.text.as_str(), path);
        }
        assert_eq!(
            win.get_badges().row_data(1).unwrap().text,
            "2 个文件 · 1 个文件夹"
        );
        cancel(&app);

        let long_path = format!(r"D:\{}说明.txt", "longdirectory\\".repeat(10));
        let (_, height) = layout_lines(
            &win,
            [long_path.as_str()].into_iter(),
            true,
            120.0,
            220.0,
            180.0,
        );
        assert!(height > win.invoke_measure_text("说明.txt".into(), 220.0));
        assert!(!win.get_preview_truncated());
        assert_eq!(
            win.get_content_lines().row_data(0).unwrap().text.as_str(),
            long_path
        );

        let over_budget = long_path.repeat(1000);
        let (_, height) = layout_lines(
            &win,
            [over_budget.as_str()].into_iter(),
            true,
            120.0,
            360.0,
            180.0,
        );
        assert!(height <= 180.0);
        assert!(win.get_preview_truncated());
        assert_eq!(
            win.get_truncation_notice(),
            "路径未完整展示，可进入编辑查看"
        );

        for text in [
            "短文本 🦀".to_string(),
            "    中文与 emoji 🦀\n".repeat(200),
            "中文🦀".repeat(5000),
        ] {
            let (width, height) = layout_text(&win, &text, 120.0, 360.0, 180.0);
            assert!(width <= 360.0 && height <= 180.0);
            assert_eq!(win.get_preview_truncated(), text.chars().count() > 20);
            if win.get_preview_truncated() {
                assert!(
                    width
                        >= win
                            .invoke_measure_simple_width(win.get_truncation_notice())
                            .ceil(),
                    "截断提示须完整可读"
                );
            }
            assert!(win.get_content_lines().iter().all(|line| line.height > 0.0));
        }

        // 成功图片之后的失败必须清空图像并切换为明确文案。
        let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(560, 280);
        for (i, pixel) in buffer.make_mut_slice().iter_mut().enumerate() {
            *pixel = slint::Rgba8Pixel {
                r: (i % 560 * 255 / 559) as u8,
                g: (i / 560 * 255 / 279) as u8,
                b: 160,
                a: 255,
            };
        }
        let image = slint::Image::from_rgba8(buffer);
        let mut image_item = item.clone();
        image_item.r#type = "image".into();
        image_item.image_width = Some(1920);
        image_item.image_height = Some(960);
        image_item.image_format = Some("png".into());
        image_item.file_size = Some(327_680);
        cancel(&app);
        let token = HOVER
            .with(|s| {
                s.borrow_mut()
                    .start(host, HoverTarget::Item(item.id.clone()), (100.0, 100.0))
            })
            .unwrap();
        render(
            &app,
            0,
            &image_item,
            100.0,
            100.0,
            Payload::Image(Some(image.clone())),
            token,
        );
        assert!(win.get_has_image());
        assert!(
            win.get_image_width() <= IMAGE_MAX_WIDTH && win.get_image_height() <= IMAGE_MAX_HEIGHT
        );
        assert_eq!(win.get_image_width(), 2.0 * win.get_image_height());
        assert_eq!(win.get_badges().row_data(2).unwrap().text, "PNG");
        assert_eq!(win.get_badges().row_data(3).unwrap().text, "320 KB");
        for (w, h, expected) in [
            (8, 8, Some((160.0, 160.0))),
            (32, 16, Some((160.0, 80.0))),
            (320, 200, Some((320.0, 200.0))),
            (1, 100_000, None),
            (100_000, 1, None),
        ] {
            let mut sample = image_item.clone();
            sample.image_width = Some(w);
            sample.image_height = Some(h);
            render(
                &app,
                0,
                &sample,
                100.0,
                100.0,
                Payload::Image(Some(image.clone())),
                token,
            );
            let size = (win.get_image_width(), win.get_image_height());
            assert!(
                size.0 >= 1.0 && size.1 >= 1.0,
                "极细边不能取整到零：{w}×{h}"
            );
            assert!(size.0 <= IMAGE_MAX_WIDTH && size.1 <= IMAGE_MAX_HEIGHT);
            if let Some(expected) = expected {
                assert_eq!(size, expected, "小图放大与普通图原尺寸：{w}×{h}");
            }
        }
        let mut small_buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(8, 8);
        small_buffer.make_mut_slice().fill(slint::Rgba8Pixel {
            r: 255,
            g: 0,
            b: 0,
            a: 255,
        });
        let small_image = slint::Image::from_rgba8(small_buffer);
        let mut small_item = image_item.clone();
        small_item.image_width = Some(8);
        small_item.image_height = Some(8);
        small_item.image_format = Some("png".into());
        small_item.source_app = Some("chrome.exe".into());
        render(
            &app,
            0,
            &small_item,
            100.0,
            100.0,
            Payload::Image(Some(small_image.clone())),
            token,
        );
        assert_eq!(win.get_badges().row_data(1).unwrap().text, "8 × 8");
        render(
            &app,
            0,
            &image_item,
            100.0,
            100.0,
            Payload::Image(None),
            token,
        );
        assert!(!win.get_has_image());
        assert_eq!(win.get_image().size().width, 0);
        assert_eq!(
            win.get_content_lines().row_data(0).unwrap().text,
            "图片预览加载失败"
        );
        cancel(&app);

        if std::env::var_os("FLOATPASTE_UI_SNAPSHOTS").is_some() {
            for (name, theme) in [
                ("light", floatpaste_core::theme::ResolvedTheme::Light),
                ("dark", floatpaste_core::theme::ResolvedTheme::Dark),
            ] {
                let tokens = floatpaste_core::theme::derive_tokens("default", "", theme);
                crate::theme_bridge::reapply_theme(&app, &tokens);
                for (case, sample_paths) in [
                    ("files", paths.clone()),
                    (
                        "many-files",
                        paths.iter().cycle().take(60).cloned().collect(),
                    ),
                    (
                        "long-path",
                        vec![format!(r"D:\{}\说明🦀.txt", "很长的目录\\".repeat(2000))],
                    ),
                ] {
                    cancel(&app);
                    let token = HOVER
                        .with(|s| {
                            s.borrow_mut().start(
                                host,
                                HoverTarget::Item(file_item.id.clone()),
                                (100.0, 100.0),
                            )
                        })
                        .unwrap();
                    let mut sample = file_item.clone();
                    sample.file_count = sample_paths.len() as i32;
                    sample.directory_count = match case {
                        "files" => 1,
                        "many-files" => 20,
                        _ => 0,
                    };
                    render(
                        &app,
                        0,
                        &sample,
                        100.0,
                        100.0,
                        Payload::Files(sample_paths),
                        token,
                    );
                    assert_eq!(win.get_preview_truncated(), case != "files");
                    snapshot(&win, case, name);
                }
                cancel(&app);
                let token = HOVER
                    .with(|s| {
                        s.borrow_mut().start(
                            host,
                            HoverTarget::Item(image_item.id.clone()),
                            (100.0, 100.0),
                        )
                    })
                    .unwrap();
                render(
                    &app,
                    0,
                    &image_item,
                    100.0,
                    100.0,
                    Payload::Image(Some(image.clone())),
                    token,
                );
                snapshot(&win, "image", name);
                let mut long_source = image_item.clone();
                long_source.source_app = Some(
                    "来源应用的名称非常长，用于检查元信息行是否会挤掉尺寸、大小和最近活动时间"
                        .repeat(4),
                );
                long_source.last_used_at = Some("2020-01-01T12:00:00+08:00".into());
                render(
                    &app,
                    0,
                    &long_source,
                    100.0,
                    100.0,
                    Payload::Image(Some(image.clone())),
                    token,
                );
                snapshot(&win, "long-source", name);
                cancel(&app);
                let token = HOVER
                    .with(|s| {
                        s.borrow_mut().start(
                            host,
                            HoverTarget::Item(small_item.id.clone()),
                            (100.0, 100.0),
                        )
                    })
                    .unwrap();
                render(
                    &app,
                    0,
                    &small_item,
                    100.0,
                    100.0,
                    Payload::Image(Some(small_image.clone())),
                    token,
                );
                snapshot(&win, "small-image", name);
                for (case, text) in [
                    ("short", "短文本与 emoji 🦀".to_string()),
                    ("code", "    let 内容 = \"中文🦀\";\n".repeat(200)),
                    ("long-line", "中文🦀".repeat(5000)),
                    ("image-error", "图片预览加载失败".to_string()),
                ] {
                    let mut item = item.clone();
                    item.text_kind = if case == "code" {
                        TextKind::Code
                    } else {
                        TextKind::Plain
                    };
                    cancel(&app);
                    let token = HOVER
                        .with(|s| {
                            s.borrow_mut().start(
                                host,
                                HoverTarget::Item(item.id.clone()),
                                (100.0, 100.0),
                            )
                        })
                        .unwrap();
                    render(&app, 0, &item, 100.0, 100.0, Payload::Text(text), token);
                    snapshot(&win, case, name);
                }
                cancel(&app);
                let token = HOVER
                    .with(|s| {
                        s.borrow_mut().start(
                            host,
                            HoverTarget::Static("保存".into(), 0, 0),
                            (100.0, 100.0),
                        )
                    })
                    .unwrap();
                render_static(&app, 0, "保存（Ctrl+S）", 100.0, 100.0, token);
                snapshot(&win, "button", name);
            }
        }
        cancel(&app);
        drop(app);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn snapshot(win: &TooltipWindow, case: &str, theme: &str) {
        if let Ok(requested) = std::env::var("SLINT_SCALE_FACTOR") {
            assert!((win.window().scale_factor() - requested.parse::<f32>().unwrap()).abs() < 0.01);
        }
        win.set_appear(true);
        pump(160);
        let pixels = win.window().take_snapshot().unwrap();
        let scale = win.window().scale_factor();
        assert!(pixels.width() as f32 <= (MAX_WIDTH + 2.0 * win.get_shadow_margin()) * scale + 2.0);
        assert!(pixels.height() as f32 <= (480.0 + 2.0 * win.get_shadow_margin()) * scale + 2.0);
        if win.get_has_image() {
            let expected_height = (win.get_image_height()
                + win.get_content_bottom_gap()
                + win.get_card_chrome_v()
                + HEIGHT_SAFETY
                + 2.0 * win.get_shadow_margin())
                * win.window().scale_factor();
            assert!(
                (pixels.height() as f32 - expected_height).abs() <= 2.0,
                "图片气泡高度须匹配当前图片，不能残留上一张的空白"
            );
        }
        let dir = crate::ui_snapshot_dir();
        std::fs::create_dir_all(&dir).unwrap();
        image::save_buffer(
            dir.join(format!(
                "tooltip-{case}-{theme}-{}.png",
                (win.window().scale_factor() * 100.0).round() as u32
            )),
            pixels.as_bytes(),
            pixels.width(),
            pixels.height(),
            image::ColorType::Rgba8,
        )
        .unwrap();
    }
}
