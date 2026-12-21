//! 固定显示与会话键分离。只在停靠时检查指针，裁剪 HWND 而非移动到相邻屏幕。
use crate::{app::App, picker, win32_ext};
use floatpaste_core::{
    platform::windows::{
        picker_position::{current_cursor_point, work_area_from_point, ScreenPoint, ScreenRect},
        window_control,
    },
    repository::{DockEdge, FixedPicker},
};
use std::{
    cell::{Cell, RefCell},
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

thread_local! {
    static POSITION:Cell<Option<FixedPicker>>=const{Cell::new(None)};
    static TIMER:RefCell<Option<slint::Timer>>=const{RefCell::new(None)};
    static HOVER:Cell<Option<Instant>>=const{Cell::new(None)};
    static DRAG:Cell<bool>=const{Cell::new(false)};
    static KEYS:Cell<bool>=const{Cell::new(false)};
}
pub fn enabled() -> bool {
    POSITION.get().is_some()
}
pub fn interactive() -> bool {
    !enabled() || KEYS.get()
}
pub fn set_keys(value: bool) {
    KEYS.set(value);
}
pub fn dragging() {
    DRAG.set(true);
}
fn hwnd(app: &App) -> isize {
    app.state.picker_hwnd.load(Ordering::SeqCst)
}

pub fn restore(app: &App) {
    match app.core().repository.fixed_picker() {
        Ok(value) => {
            POSITION.set(value);
            resume(app);
        }
        Err(e) => {
            crate::tray::notify_failure(&format!("读取固定显示失败：{e}"));
        }
    }
}

pub fn resume(app: &App) {
    if enabled()
        && !app.state.is_picker_active()
        && !app.state.is_search_active()
        && !app.core().session_locked()
        && !app.core().is_quitting()
    {
        KEYS.set(false);
        picker::activate(app);
    }
}

fn save(app: &App, value: Option<FixedPicker>) -> bool {
    if let Err(e) = app.core().repository.save_fixed_picker(value) {
        crate::tray::notify_failure(&format!("保存固定显示失败：{e}"));
        return false;
    }
    POSITION.set(value);
    true
}

pub fn toggle(app: &App) {
    if enabled() {
        if save(app, None) {
            picker::hide(app, false);
        }
    } else if let Ok(cursor) = current_cursor_point() {
        if save(
            app,
            Some(FixedPicker {
                x: cursor.x,
                y: cursor.y,
                edge: None,
            }),
        ) {
            if app.state.is_picker_active() {
                picker::hide(app, false);
            }
            resume(app);
        }
    }
}

fn place(p: FixedPicker, a: ScreenRect, w: i32, h: i32) -> ScreenPoint {
    use DockEdge::*;
    let right = (a.right - w).max(a.left);
    let bottom = (a.bottom - h).max(a.top);
    ScreenPoint {
        x: match p.edge {
            Some(Left) => a.left,
            Some(Right) => right,
            _ => p.x.clamp(a.left, right),
        },
        y: match p.edge {
            Some(Top) => a.top,
            Some(Bottom) => bottom,
            _ => p.y.clamp(a.top, bottom),
        },
    }
}

pub fn point(size: slint::PhysicalSize) -> Option<ScreenPoint> {
    let p = POSITION.get()?;
    let area = work_area_from_point(ScreenPoint { x: p.x, y: p.y }).ok()?;
    Some(place(p, area, size.width as i32, size.height as i32))
}

fn snap(r: ScreenRect, a: ScreenRect, threshold: i32) -> Option<DockEdge> {
    use DockEdge::*;
    [
        (r.left - a.left, Left),
        (a.right - r.right, Right),
        (r.top - a.top, Top),
        (a.bottom - r.bottom, Bottom),
    ]
    .into_iter()
    .min_by_key(|v| v.0)
    .filter(|v| v.0 <= threshold)
    .map(|v| v.1)
}

pub fn moved(app: &App) {
    DRAG.set(false);
    if !enabled() {
        return;
    }
    let hwnd = hwnd(app);
    let Some(r) = win32_ext::physical_rect(hwnd) else {
        return;
    };
    let r = ScreenRect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    };
    let Ok(a) = work_area_from_point(ScreenPoint {
        x: r.left + r.width() / 2,
        y: r.top + r.height() / 2,
    }) else {
        return;
    };
    let edge = snap(r, a, (20 * win32_ext::window_dpi(hwnd) / 96) as i32);
    let mut p = FixedPicker {
        x: r.left,
        y: r.top,
        edge,
    };
    let pos = place(p, a, r.width(), r.height());
    p.x = pos.x;
    p.y = pos.y;
    if save(app, Some(p)) {
        window_control::set_window_position_no_activate(hwnd, p.x, p.y);
        watch(app);
    }
}

pub fn expand(app: &App) {
    HOVER.set(None);
    app.with_picker(|win| {
        if win.get_collapsed() && win32_ext::clip_window(hwnd(app), None) {
            win.set_collapsed(false);
            win32_ext::force_full_repaint(win);
        }
    });
}
pub fn stop(app: &App) {
    TIMER.with(|s| *s.borrow_mut() = None);
    DRAG.set(false);
    KEYS.set(false);
    expand(app);
}

pub fn watch(app: &App) {
    TIMER.with(|s| *s.borrow_mut() = None);
    let Some(edge) = POSITION.get().and_then(|v| v.edge) else {
        return;
    };
    let timer = slint::Timer::default();
    let app = app.clone();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(75),
        move || {
            if let Ok(c) = current_cursor_point() {
                pointer(&app, edge, c, Instant::now());
            }
        },
    );
    TIMER.with(|s| *s.borrow_mut() = Some(timer));
}

fn pointer(app: &App, edge: DockEdge, c: ScreenPoint, now: Instant) {
    if DRAG.get() || interactive() || !app.state.is_picker_active() {
        return;
    }
    let Some(win) = app.picker.upgrade() else {
        return;
    };
    let hwnd = hwnd(app);
    let Some(r) = win32_ext::physical_rect(hwnd) else {
        return;
    };
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    let t = (8 * win32_ext::window_dpi(hwnd) / 96) as i32;
    let strip = match edge {
        DockEdge::Left => (0, 0, t, h),
        DockEdge::Right => (w - t, 0, w, h),
        DockEdge::Top => (0, 0, w, t),
        DockEdge::Bottom => (0, h - t, w, h),
    };
    let bounds = if win.get_collapsed() {
        strip
    } else {
        (0, 0, w, h)
    };
    let inside = (bounds.0..bounds.2).contains(&(c.x - r.left))
        && (bounds.1..bounds.3).contains(&(c.y - r.top));
    if win.get_collapsed() && inside {
        let start = HOVER.get().unwrap_or(now);
        HOVER.set(Some(start));
        if now.duration_since(start) >= Duration::from_millis(300) {
            expand(app);
        }
    } else {
        HOVER.set(None);
        if !inside && !win.get_collapsed() && win32_ext::clip_window(hwnd, Some(strip)) {
            crate::tooltip::cancel(app);
            win.set_actions_row(-1);
            win.set_collapsed(true);
        }
    }
}

#[cfg(test)]
pub fn verify_collapse(app: &App) {
    let win = app.picker.upgrade().unwrap();
    let r = win32_ext::physical_rect(hwnd(app)).unwrap();
    let edge = DockEdge::Left;
    POSITION.set(Some(FixedPicker {
        x: r.left,
        y: r.top,
        edge: Some(edge),
    }));
    KEYS.set(true);
    picker::release_fixed_input(app);
    let inside = ScreenPoint {
        x: r.left + 2,
        y: r.top + 30,
    };
    let outside = ScreenPoint {
        x: r.right + 10,
        y: r.top + 30,
    };
    let now = Instant::now();
    pointer(app, edge, outside, now);
    assert!(win.get_collapsed());
    pointer(app, edge, inside, now);
    assert!(win.get_collapsed());
    pointer(app, edge, inside, now + Duration::from_millis(301));
    assert!(!win.get_collapsed());
    pointer(app, edge, outside, now);
    picker::open_keyboard(app);
    assert!(interactive() && !win.get_collapsed());
    picker::dismiss(app, false);
    assert!(!interactive() && app.state.is_picker_active());
    POSITION.set(None);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_edges_on_left_monitor_and_disconnected_monitor() {
        use DockEdge::*;
        let a = ScreenRect {
            left: -1200,
            right: 0,
            top: 0,
            bottom: 800,
        };
        for (x, y, edge, expected) in [
            (-1190, 90, Left, (-1200, 90)),
            (-310, 90, Right, (-300, 90)),
            (-800, -20, Top, (-800, 0)),
            (-800, 395, Bottom, (-800, 400)),
        ] {
            let r = ScreenRect {
                left: x,
                right: x + 300,
                top: y,
                bottom: y + 400,
            };
            assert_eq!(snap(r, a, 20), Some(edge));
            let pos = place(
                FixedPicker {
                    x,
                    y,
                    edge: Some(edge),
                },
                a,
                300,
                400,
            );
            assert_eq!((pos.x, pos.y), expected);
        }
        assert_eq!(
            snap(
                ScreenRect {
                    left: -800,
                    right: -500,
                    top: 150,
                    bottom: 550
                },
                a,
                20
            ),
            None
        );
        assert_eq!(
            place(
                FixedPicker {
                    x: 100,
                    y: 2000,
                    edge: None
                },
                a,
                300,
                400
            ),
            ScreenPoint { x: -300, y: 400 }
        );
    }
}
