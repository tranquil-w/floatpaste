//! 让隐藏式停屏的内容窗完成待处理的重绘，停止 Slint 的节流定时器。

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::winit::{
    event::{StartCause, WindowEvent},
    event_loop::ActiveEventLoop,
    window::{Window, WindowId},
};
use slint::winit_030::{CustomApplicationHandler, EventResult};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{IsWindowVisible, PostMessageW, WM_PAINT};

use crate::app::App;

const QUIET: Duration = Duration::from_millis(100);
const MIN_TICKS: usize = 3;
const MAX_INJECTIONS: usize = 16;

#[derive(Default)]
struct DrainGate {
    last_activity: Option<Instant>,
    ticks: VecDeque<Instant>,
    injections: usize,
    pending_by_window: HashMap<isize, usize>,
}

impl DrainGate {
    fn reset_round(&mut self) {
        self.ticks.clear();
        self.injections = 0;
    }

    fn activity(&mut self, now: Instant) {
        self.last_activity = Some(now);
        self.reset_round();
    }

    fn window_redrew(&mut self, now: Instant) {
        self.activity(now);
    }

    fn timer_tick(&mut self, now: Instant, picker_active: bool) -> bool {
        if picker_active
            || self
                .last_activity
                .is_some_and(|time| now.duration_since(time) < QUIET)
        {
            self.reset_round();
            return false;
        }

        self.ticks.push_back(now);
        while self
            .ticks
            .front()
            .is_some_and(|time| now.duration_since(*time) > QUIET)
        {
            self.ticks.pop_front();
        }
        self.ticks.len() >= MIN_TICKS && self.has_budget()
    }

    fn has_budget(&self) -> bool {
        self.injections < MAX_INJECTIONS
    }

    fn paint_posted(&mut self, window: isize) {
        self.injections += 1;
        *self.pending_by_window.entry(window).or_default() += 1;
    }

    fn redraw_requested(&mut self, window: Option<isize>, now: Instant) {
        // 回合重置时仍可能有已投递的消息在队列里，留给对应窗口核销。
        if let Some(pending) = window.and_then(|window| self.pending_by_window.get_mut(&window)) {
            if *pending > 0 {
                *pending -= 1;
                return;
            }
        }
        self.window_redrew(now);
    }
}

pub(crate) struct RedrawDrain {
    app: Rc<RefCell<Option<App>>>,
    gate: DrainGate,
}

impl RedrawDrain {
    pub(crate) fn new(app: Rc<RefCell<Option<App>>>) -> Self {
        Self {
            app,
            gate: DrainGate::default(),
        }
    }

    fn on_timer(&mut self, now: Instant) {
        let app = self.app.borrow();
        let Some(app) = app.as_ref() else {
            return;
        };
        let state = &app.state;
        // 固定面板被动显示时仍允许排空编辑、设置窗的隐藏重绘。
        if !self
            .gate
            .timer_tick(now, state.is_picker_active() && crate::dock::interactive())
        {
            return;
        }

        for hwnd in [
            state.editor_hwnd.load(Ordering::SeqCst),
            state.settings_hwnd.load(Ordering::SeqCst),
        ] {
            if !self.gate.has_budget() {
                break;
            }
            if hwnd == 0 {
                continue;
            }
            let window = HWND(hwnd as *mut _);
            if unsafe { IsWindowVisible(window) }.as_bool() {
                continue;
            }

            match unsafe { PostMessageW(Some(window), WM_PAINT, WPARAM(0), LPARAM(0)) } {
                Ok(()) => {
                    self.gate.paint_posted(hwnd);
                    tracing::debug!(hwnd, "已向隐藏式停屏的内容窗投递 WM_PAINT");
                }
                Err(error) => {
                    tracing::debug!(hwnd, %error, "向隐藏式停屏的内容窗投递 WM_PAINT 失败");
                }
            }
        }
    }
}

impl CustomApplicationHandler for RedrawDrain {
    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) -> EventResult {
        let now = Instant::now();
        match cause {
            StartCause::ResumeTimeReached { .. } => self.on_timer(now),
            _ => self.gate.activity(now),
        }
        EventResult::Propagate
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        winit_window: Option<&Window>,
        _slint_window: Option<&slint::Window>,
        event: &WindowEvent,
    ) -> EventResult {
        if matches!(event, WindowEvent::RedrawRequested) {
            let window =
                winit_window.and_then(|window| match window.window_handle().ok()?.as_raw() {
                    RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
                    _ => None,
                });
            self.gate.redraw_requested(window, Instant::now());
        }
        EventResult::Propagate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_three_ticks_in_the_last_quiet_window() {
        let start = Instant::now();
        let mut gate = DrainGate::default();

        assert!(!gate.timer_tick(start, false));
        assert!(!gate.timer_tick(start + Duration::from_millis(50), false));
        assert!(!gate.timer_tick(start + Duration::from_millis(101), false));
        assert!(gate.timer_tick(start + Duration::from_millis(150), false));
    }

    #[test]
    fn passive_redraw_resets_ticks_and_starts_a_quiet_period() {
        let start = Instant::now();
        let mut gate = DrainGate::default();
        assert!(!gate.timer_tick(start, false));
        assert!(!gate.timer_tick(start + Duration::from_millis(10), false));

        let redraw = start + Duration::from_millis(20);
        gate.window_redrew(redraw);
        for ms in [10, 50, 99] {
            assert!(!gate.timer_tick(redraw + Duration::from_millis(ms), false));
        }

        let quiet = redraw + QUIET;
        assert!(!gate.timer_tick(quiet, false));
        assert!(!gate.timer_tick(quiet + Duration::from_millis(10), false));
        assert!(gate.timer_tick(quiet + Duration::from_millis(20), false));
    }

    #[test]
    fn picker_session_resets_ticks_and_blocks_injections() {
        let start = Instant::now();
        let mut gate = DrainGate::default();
        assert!(!gate.timer_tick(start, false));
        assert!(!gate.timer_tick(start + Duration::from_millis(10), false));

        for ms in [20, 30, 40] {
            assert!(!gate.timer_tick(start + Duration::from_millis(ms), true));
        }
        assert!(!gate.timer_tick(start + Duration::from_millis(50), false));
        assert!(!gate.timer_tick(start + Duration::from_millis(60), false));
        assert!(gate.timer_tick(start + Duration::from_millis(70), false));
    }

    #[test]
    fn injection_budget_returns_after_activity() {
        let start = Instant::now();
        let mut gate = DrainGate::default();
        let step = Duration::from_millis(10);
        let mut now = start;
        assert!(!gate.timer_tick(now, false));
        now += step;
        assert!(!gate.timer_tick(now, false));

        for _ in 0..MAX_INJECTIONS {
            now += step;
            assert!(gate.timer_tick(now, false));
            gate.paint_posted(1);
            gate.redraw_requested(Some(1), now);
        }
        assert!(!gate.has_budget());
        now += step;
        assert!(!gate.timer_tick(now, false));

        gate.activity(now);
        now += step;
        assert!(!gate.timer_tick(now, false));
        now += QUIET;
        assert!(!gate.timer_tick(now, false));
        now += step;
        assert!(!gate.timer_tick(now, false));
        now += step;
        assert!(gate.timer_tick(now, false));
    }

    #[test]
    fn posted_paint_only_consumes_a_redraw_from_the_same_window() {
        let start = Instant::now();
        let mut gate = DrainGate::default();
        assert!(!gate.timer_tick(start, false));
        assert!(!gate.timer_tick(start + Duration::from_millis(10), false));
        assert!(gate.timer_tick(start + Duration::from_millis(20), false));
        gate.paint_posted(1);
        gate.redraw_requested(Some(1), start + Duration::from_millis(21));
        assert!(gate.timer_tick(start + Duration::from_millis(30), false));

        gate.paint_posted(1);
        gate.redraw_requested(Some(2), start + Duration::from_millis(31));
        assert!(!gate.timer_tick(start + Duration::from_millis(40), false));

        gate.redraw_requested(Some(1), start + Duration::from_millis(50));
        let quiet = start + Duration::from_millis(31) + QUIET;
        assert!(!gate.timer_tick(quiet, false));
        assert!(!gate.timer_tick(quiet + Duration::from_millis(5), false));
        assert!(gate.timer_tick(quiet + Duration::from_millis(10), false));
    }
}
