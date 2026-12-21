//! 按需运行的桌面延迟测量，与冒烟测试共用输入和隔离守卫。

use std::{
    cell::RefCell,
    hash::{DefaultHasher, Hasher},
    mem::size_of,
};

use windows::Win32::{
    Foundation::POINT,
    Graphics::Gdi::{
        BitBlt, ClientToScreen, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject,
        GdiFlush, GetDC, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT,
        DIB_RGB_COLORS, HDC, HGDIOBJ, SRCCOPY,
    },
    UI::{
        HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2},
        Input::KeyboardAndMouse::{
            KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE, MOUSEEVENTF_WHEEL, VK_ESCAPE,
        },
        WindowsAndMessaging::{
            GetClientRect, GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId, SM_CXSCREEN,
            SM_CYSCREEN,
        },
    },
};

use super::*;

const LATENCY_STAGE: &str = "L3 interaction_latency_benchmark";
const SAMPLES: usize = 12;
const TIMEOUT: Duration = Duration::from_secs(10);
/// 实例启动到全局快捷键注册不是被测样本，留给调试构建足够的启动时间。
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(1);
/// 逐毫秒整读实例日志会与被测实例争用处理器，按固定间隔读取。
const LOG_POLL: Duration = Duration::from_millis(25);
/// 对应 `search/query.rs::apply_page` 的落地记录，改一处须同步另一处。
const LANDING_MARK: &str = "追加落地";
/// 两帧发起时刻之间的最小间隔，实际间隔不小于一帧的屏幕读取耗时。
const FRAME_POLL: Duration = Duration::from_millis(9);
const STILL: Duration = Duration::from_millis(200);
const END_OF_LIST: Duration = Duration::from_secs(1);
/// 每轮一条跨过一页的滚轮，滚到已加载内容末尾触发预载。250 格仍在
/// WM_MOUSEWHEEL 的有符号 16 位范围内。
const PAGE_NOTCHES: i32 = 250;
/// 探测用的小幅滚轮。
const PROBE_NOTCHES: i32 = 3;
/// 一轮滚轮无效时重新定位再发的次数上限。
const RESEND_LIMIT: u32 = 3;
/// 探测滚轮发出后等画面变化的时间。探测滚 3 格（180px），滚动动画第一帧的位移
/// 就能看出来。等不到位移说明下方没有新追加的行。
const PROBE_WAIT: Duration = Duration::from_millis(150);
/// 深分页到底后先让输入队列与界面停下来再关闭的等待，用来区分关闭本身慢
/// 与关闭排在未消化的滚轮消息后面。
const IDLE_BEFORE_CLOSE: Duration = Duration::from_secs(3);
const DATA_ROWS: u32 = 10_000;
const PROJECT_ROWS: u32 = 8_000;
// 与搜索窗口的 PAGE_SIZE 保持一致。
const PAGE_SIZE: u32 = 50;

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(period: u32) -> u32;
    fn timeEndPeriod(period: u32) -> u32;
}

struct TimerPeriod;

impl TimerPeriod {
    fn begin() -> Self {
        assert_eq!(unsafe { timeBeginPeriod(1) }, 0, "设置测试定时器精度");
        Self
    }
}

impl Drop for TimerPeriod {
    fn drop(&mut self) {
        unsafe { timeEndPeriod(1) };
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

fn window_title(hwnd: isize) -> String {
    let mut buffer = [0; 128];
    let len = unsafe { GetWindowTextW(HWND(hwnd as *mut _), &mut buffer) };
    String::from_utf16_lossy(&buffer[..len as usize])
}

fn window_process_id(hwnd: isize) -> u32 {
    let mut process_id = 0;
    unsafe {
        GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut process_id));
    }
    process_id
}

fn percentiles(samples: &[Duration]) -> (Duration, Duration, Duration) {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let p95 = (sorted.len() * 95).div_ceil(100) - 1;
    (
        sorted[sorted.len() / 2],
        sorted[p95],
        sorted[sorted.len() - 1],
    )
}

fn report(scenario: &str, samples: &[Duration]) {
    let (p50, p95, max) = percentiles(samples);
    println!(
        "latency_benchmark scenario={scenario} n={} first_ms={:.2} p50_ms={:.2} p95_ms={:.2} max_ms={:.2}",
        samples.len(),
        ms(samples[0]),
        ms(p50),
        ms(p95),
        ms(max)
    );
}

fn samples(scenario: &str, mut run: impl FnMut(usize) -> Duration) {
    let mut measured = Vec::with_capacity(SAMPLES);
    for index in 0..=SAMPLES {
        let elapsed = run(index);
        if index > 0 {
            println!(
                "latency_benchmark scenario={scenario} sample={index} ms={:.2}",
                ms(elapsed)
            );
            measured.push(elapsed);
        }
    }
    report(scenario, &measured);
}

#[derive(Clone, Copy)]
struct Driver<'a> {
    pid: u32,
    target: &'a FocusTargetGuard,
    app_dir: &'a Path,
}

impl Driver<'_> {
    fn target_text(self) -> String {
        let mut buffer = [0; 256];
        let len = unsafe { GetWindowTextW(HWND(self.target.hwnd as *mut _), &mut buffer) };
        String::from_utf16_lossy(&buffer[..len as usize])
    }

    fn wait<T>(
        self,
        step: &str,
        started: Instant,
        mut probe: impl FnMut() -> Option<T>,
    ) -> (Duration, T) {
        while started.elapsed() < TIMEOUT {
            let observed = probe();
            let elapsed = started.elapsed();
            if let Some(value) = observed {
                if elapsed <= TIMEOUT {
                    return (elapsed, value);
                }
            }
            thread::sleep(POLL);
        }
        self.timed_out(step);
    }

    /// 超时现场带上传导路径上每一步的名字与前台窗口归属，区分「窗口没拿到前台」和「画面没稳定」。
    fn timed_out(self, step: &str) -> ! {
        let foreground = unsafe { GetForegroundWindow() }.0 as isize;
        panic!(
            "{step} 超时，速贴屏内={}，搜索屏内={}，悬浮气泡屏内={}，目标持有前台={}，前台窗口={:?}（pid {}），目标文本={:?}，实例目录={}",
            picker_onscreen(self.pid),
            onscreen_search_window(self.pid).is_some(),
            onscreen_window(TOOLTIP_TITLE, self.pid).is_some(),
            self.target.has_foreground(),
            window_title(foreground),
            window_process_id(foreground),
            self.target_text(),
            self.app_dir.display()
        );
    }

    /// 等实例日志里某条记录的次数超过 previous；日志只在就绪时增长，按固定间隔读取。
    fn wait_log(self, step: &str, text: &str, previous: usize, timeout: Duration) {
        let started = Instant::now();
        while started.elapsed() < timeout {
            if self.target.has_foreground() && self.log_count(text) > previous {
                return;
            }
            thread::sleep(LOG_POLL);
        }
        self.timed_out(step);
    }

    /// 按固定间隔读实例日志，等落地记录不少于 `expected` 条，返回实际条数。
    fn wait_for_landings(self, step: &str, expected: usize, timeout: Duration) -> usize {
        let started = Instant::now();
        while started.elapsed() < timeout {
            let landed = self.log_count(LANDING_MARK);
            if landed >= expected {
                return landed;
            }
            thread::sleep(LOG_POLL);
        }
        self.timed_out(step);
    }

    fn log_count(self, text: &str) -> usize {
        fs::read_dir(self.app_dir.join("logs"))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| fs::read_to_string(entry.path()).ok())
            .map(|log| log.matches(text).count())
            .sum()
    }

    fn open(self, scenario: &str, title: &'static str) -> (Duration, (isize, RECT)) {
        self.wait(
            &format!("{scenario}：呼出前目标持有前台"),
            Instant::now(),
            || self.target.has_foreground().then_some(()),
        );
        let key = if title == PICKER_TITLE {
            VK_OEM_3
        } else {
            VK_Q
        };
        self.wait(
            &format!("{scenario}：移入屏内"),
            send_key_chord(&[VK_MENU, key]),
            || {
                self.target.has_foreground();
                onscreen_window(title, self.pid)
            },
        )
    }

    fn picker_ready(self, scenario: &str, previous: usize) {
        self.wait_log(
            &format!("{scenario}：会话快捷键就绪"),
            "会话快捷键已注册",
            previous,
            TIMEOUT,
        );
    }

    fn search_foreground(self, scenario: &str, hwnd: isize) {
        self.wait(
            &format!("{scenario}：取得前台"),
            Instant::now(),
            || {
                self.target.has_foreground();
                ((unsafe { GetForegroundWindow().0 as isize }) == hwnd).then_some(())
            },
        );
    }

    fn close(self, scenario: &str, title: &'static str) -> Duration {
        let (elapsed, ()) = self.wait(
            &format!("{scenario}：回到屏外"),
            send_key_chord(&[VK_ESCAPE]),
            || {
                self.target.has_foreground();
                onscreen_window(title, self.pid).is_none().then_some(())
            },
        );
        self.wait(
            &format!("{scenario}：前台还给目标"),
            Instant::now(),
            || self.target.has_foreground().then_some(()),
        );
        elapsed
    }

    fn first_row(self, scenario: &str, title: &'static str, hwnd: isize) -> (i32, i32) {
        let dpi = unsafe { GetDpiForWindow(HWND(hwnd as *mut _)) } as i32;
        let row_y = if title == PICKER_TITLE { 80 } else { 124 };
        let mut offset = 0;
        let mut next_move = Instant::now();
        // 与鼠标冒烟相同，用悬浮气泡确认异步加载的首行已能命中。
        let (_, (x, y)) = self.wait(
            &format!("{scenario}：首行可悬停"),
            Instant::now(),
            || {
                let (_, rect) = onscreen_window(title, self.pid)?;
                let x = rect.left + (rect.right - rect.left) / 2;
                let y = rect.top + row_y * dpi / 96;
                if onscreen_window(TOOLTIP_TITLE, self.pid).is_some() {
                    return Some((x, y));
                }
                if Instant::now() >= next_move {
                    unsafe { SetCursorPos(x + offset, y) }.unwrap();
                    offset ^= 1;
                    next_move = Instant::now() + Duration::from_millis(100);
                }
                None
            },
        );
        (x, y)
    }

    fn paste(self, scenario: &str, title: &'static str, expected: &str, double_click: bool) {
        let db = rusqlite::Connection::open_with_flags(
            self.app_dir.join("floatpaste.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        db.busy_timeout(POLL).unwrap();
        let mut used = db
            .prepare("SELECT last_used_at FROM clip_items WHERE full_text = ?1")
            .unwrap();
        let mut previous_use: Option<i64> = used.query_row([expected], |row| row.get(0)).unwrap();
        let mut next_click = Instant::now();
        let click_gap =
            Duration::from_millis(u64::from(unsafe { GetDoubleClickTime() }.max(500)) + 50);
        samples(scenario, |_| {
            let registrations = self.log_count("会话快捷键已注册");
            let (_, (hwnd, rect)) = self.open(scenario, title);
            if title == PICKER_TITLE {
                self.picker_ready(scenario, registrations);
            } else {
                self.search_foreground(scenario, hwnd);
            }
            if double_click || title == SEARCH_TITLE {
                let (x, y) = self.first_row(scenario, title, hwnd);
                if double_click {
                    unsafe { SetCursorPos(x, y) }.unwrap();
                    thread::sleep(next_click.saturating_duration_since(Instant::now()));
                } else {
                    // 保留首行就绪的证据，移走指针后再测主上屏。
                    unsafe { SetCursorPos(rect.left - 4, y) }.unwrap();
                    self.wait(
                        &format!("{scenario}：悬浮气泡收起"),
                        Instant::now(),
                        || {
                            onscreen_window(TOOLTIP_TITLE, self.pid)
                                .is_none()
                                .then_some(())
                        },
                    );
                }
            }
            let started = if double_click {
                let started = send_left_click();
                thread::sleep(Duration::from_millis(80));
                next_click = send_left_click() + click_gap;
                started
            } else {
                send_key_chord(&[VK_RETURN])
            };
            let (elapsed, ()) =
                self.wait(&format!("{scenario}：目标收到文本"), started, || {
                    (self.target.has_foreground() && self.target_text() == expected).then_some(())
                });
            unsafe { SetWindowTextW(HWND(self.target.hwnd as *mut _), w!("")) }.unwrap();
            // 每次都要观察到新的活动时间，上一样本的非空值不足以确认收尾。
            let (_, latest) =
                self.wait(&format!("{scenario}：活动时间写回"), started, || {
                    let current: Option<i64> = match used.query_row([expected], |row| row.get(0)) {
                        Ok(value) => value,
                        Err(rusqlite::Error::SqliteFailure(error, _))
                            if matches!(
                                error.code,
                                rusqlite::ErrorCode::DatabaseBusy
                                    | rusqlite::ErrorCode::DatabaseLocked
                            ) =>
                        {
                            return None
                        }
                        Err(error) => panic!("{scenario} 读取活动时间失败: {error}"),
                    };
                    (current > previous_use && onscreen_window(title, self.pid).is_none())
                        .then_some(current)
                });
            previous_use = latest;
            elapsed
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Frame {
    list: u64,
    count: u64,
}

#[derive(Clone, Copy)]
struct Stability {
    latest: Frame,
    since: Duration,
    changed: bool,
}

impl Stability {
    fn observe(&mut self, frame: Frame, at: Duration) -> bool {
        if frame != self.latest {
            self.latest = frame;
            self.since = at;
            self.changed = true;
        }
        at - self.since >= STILL
    }
}

struct SearchPixels {
    hwnd: HWND,
    screen: HDC,
    memory: HDC,
    old_bitmap: HGDIOBJ,
    bitmap: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    /// 采样区顶边在客户区中的纵坐标，位图第 0 行对应这一行。
    top: i32,
    origin: POINT,
    header: Vec<i32>,
    list: Vec<i32>,
}

thread_local! {
    /// 每帧读取屏幕的耗时决定采样间隔，汇总后随测量输出。
    static FRAME_READS: RefCell<Vec<Duration>> = const { RefCell::new(Vec::new()) };
}

impl SearchPixels {
    fn new(hwnd: HWND) -> Self {
        let mut origin = POINT::default();
        let mut rect = RECT::default();
        unsafe {
            GetClientRect(hwnd, &mut rect).unwrap();
            assert!(ClientToScreen(hwnd, &mut origin).as_bool());
        }
        let dpi = unsafe { GetDpiForWindow(hwnd) } as i32;
        let px = |logical: i32| logical * dpi / 96;
        // 基础筛选折叠时头部 56px、筛选 36px。避开窗边，列表从首行内侧开始抽样。
        let header: Vec<_> = (20..=36).step_by(2).map(px).collect();
        let list: Vec<_> = (px(104)..rect.bottom - px(4))
            .step_by(px(23) as usize)
            .collect();
        assert!(!list.is_empty(), "搜索窗口客户区应容纳列表");
        // 整个采样区一次读完再在内存里取行：逐行调用位块传送时每次都要等一次
        // 桌面合成，沙盒里约 30ms，一帧要一秒。
        let top = header[0];
        let height = list[list.len() - 1] - top + 1;
        let mut pixels = Self {
            hwnd,
            screen: HDC::default(),
            memory: HDC::default(),
            old_bitmap: HGDIOBJ::default(),
            bitmap: HGDIOBJ::default(),
            bits: std::ptr::null_mut(),
            width: rect.right - px(4),
            top,
            origin: POINT {
                x: origin.x + px(2),
                y: origin.y,
            },
            header,
            list,
        };
        unsafe {
            pixels.screen = GetDC(None);
            assert!(!pixels.screen.is_invalid(), "屏幕 DC 不可用");
            pixels.memory = CreateCompatibleDC(Some(pixels.screen));
            assert!(!pixels.memory.is_invalid(), "创建抓屏内存 DC 失败");
            pixels.bitmap = CreateDIBSection(
                Some(pixels.memory),
                &BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: pixels.width,
                        biHeight: -height,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                DIB_RGB_COLORS,
                (&mut pixels.bits as *mut *mut u8).cast(),
                None,
                0,
            )
            .expect("创建采样位图")
            .into();
            pixels.old_bitmap = SelectObject(pixels.memory, pixels.bitmap);
            assert!(
                !pixels.old_bitmap.is_invalid() && !pixels.bits.is_null(),
                "选入采样位图失败"
            );
        }
        pixels
    }

    fn frame(&self) -> Frame {
        let started = Instant::now();
        unsafe {
            BitBlt(
                self.memory,
                0,
                0,
                self.width,
                self.list[self.list.len() - 1] - self.top + 1,
                Some(self.screen),
                self.origin.x,
                self.origin.y + self.top,
                SRCCOPY | CAPTUREBLT,
            )
            .expect("读取搜索窗口屏幕采样区");
            assert!(GdiFlush().as_bool(), "刷新采样位图失败");
            FRAME_READS.with(|reads| reads.borrow_mut().push(started.elapsed()));
            let stride = self.width as usize * 4;
            let mut count = DefaultHasher::new();
            let mut list = DefaultHasher::new();
            for (lines, hash, from) in [
                // 计数在头部右侧，避开左侧输入框的光标闪烁。
                (&self.header, &mut count, self.width as usize / 2),
                (&self.list, &mut list, 0),
            ] {
                for &y in lines {
                    let row = std::slice::from_raw_parts_mut(
                        self.bits.add((y - self.top) as usize * stride),
                        stride,
                    );
                    for pixel in row[from * 4..].chunks_exact_mut(4) {
                        pixel[3] = 0;
                    }
                    hash.write(&row[from * 4..]);
                }
            }
            Frame {
                list: list.finish(),
                count: count.finish(),
            }
        }
    }
}

impl Drop for SearchPixels {
    fn drop(&mut self) {
        unsafe {
            if !self.old_bitmap.is_invalid() {
                SelectObject(self.memory, self.old_bitmap);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap);
            }
            if !self.memory.is_invalid() {
                let _ = DeleteDC(self.memory);
            }
            if !self.screen.is_invalid() {
                ReleaseDC(None, self.screen);
            }
        }
    }
}

fn report_frame_reads() {
    let (count, p50, p95, max) = FRAME_READS.with(|reads| {
        let reads = reads.borrow();
        let (p50, p95, max) = percentiles(&reads);
        (reads.len(), p50, p95, max)
    });
    println!(
        "latency_benchmark scenario=frame-read n={count} p50_ms={:.2} p95_ms={:.2} max_ms={:.2}",
        ms(p50),
        ms(p95),
        ms(max)
    );
}

fn wait_for_frame(
    driver: Driver<'_>,
    scenario: &str,
    pixels: &SearchPixels,
    started: Instant,
    baseline: Frame,
    mut ready: impl FnMut(&Stability, Duration, bool) -> bool,
) -> (Duration, Stability) {
    let mut state = Stability {
        latest: baseline,
        since: Duration::ZERO,
        changed: false,
    };
    let mut next_frame = Instant::now();
    let step = format!("{scenario}：画面稳定");
    driver.wait(&step, started, || {
        let now = Instant::now();
        if now < next_frame || unsafe { GetForegroundWindow() } != pixels.hwnd {
            return None;
        }
        // 间隔从发起读取时算起，读取慢时下一帧紧接着开始。
        next_frame = now + FRAME_POLL;
        let frame = pixels.frame();
        let at = started.elapsed();
        let stable = state.observe(frame, at);
        ready(&state, at, stable).then_some(state)
    })
}

/// 以 Unicode 字符输入筛选词，返回发出时刻。虚拟键码敲出的字母会先进入
/// 输入法组字，筛选词要等提交才写入；字符输入不经过输入法。
fn send_text(text: &str) -> Instant {
    desktop_test_guard::assert_allowed(LATENCY_STAGE);
    let inputs: Vec<_> = text
        .encode_utf16()
        .flat_map(|unit| {
            [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP].map(|flags| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: unit,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            })
        })
        .collect();
    let started = Instant::now();
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    assert_eq!(sent as usize, inputs.len(), "应完整发送筛选词 {text:?}");
    started
}

fn window_height(hwnd: HWND) -> i32 {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.unwrap();
    rect.bottom - rect.top
}

/// 换词期间窗口物理高度的轨迹：输入筛选词前的高度、新首页落地前出现过的
/// 最小高度、落地后的高度。最小值低于起始值说明窗口先收缩再展开。
struct HeightTrack {
    hwnd: HWND,
    start: i32,
    min: i32,
}

impl HeightTrack {
    fn start(hwnd: HWND) -> Self {
        let height = window_height(hwnd);
        Self {
            hwnd,
            start: height,
            min: height,
        }
    }

    fn observe(&mut self) {
        self.min = self.min.min(window_height(self.hwnd));
    }
}

fn first_page(driver: Driver<'_>, note: &str) -> (Duration, SearchPixels, Frame) {
    let scenario = "search-first-page-10k";
    // 搜索按光标所在工作区居中，固定主屏工作区即可在每次重开时复用几何。
    let work = primary_monitor_work_area().unwrap();
    unsafe { SetCursorPos(work.left + 2, work.top + 2) }.unwrap();
    let (_, (hwnd, _)) = driver.open(scenario, SEARCH_TITLE);
    driver.search_foreground(scenario, hwnd);
    let pixels = SearchPixels::new(HWND(hwnd as *mut _));
    let (_, state) = wait_for_frame(
        driver,
        &format!("{scenario}：输入前画面稳定"),
        &pixels,
        Instant::now(),
        pixels.frame(),
        |_, _, stable| stable,
    );
    let baseline = state.latest;
    let mut height = HeightTrack::start(pixels.hwnd);
    let started = send_text("project");
    let mut loading_count = None;
    let (elapsed, state) = wait_for_frame(
        driver,
        &format!("{scenario}：首页落地"),
        &pixels,
        started,
        baseline,
        |state, _, stable| {
            height.observe();
            // 换词立即撤下旧行，防抖中隐藏条数。先观察加载态，再等新条数和列表稳定，
            // 避免把超过 200ms 的加载态算作首页已落地。
            if state.latest.count != baseline.count && state.latest.list != baseline.list {
                loading_count.get_or_insert(state.latest.count);
            }
            stable
                && loading_count.is_some_and(|count| state.latest.count != count)
                && state.latest.count != baseline.count
        },
    );
    println!(
        "latency_benchmark scenario=search-keyword-height-10k {note} start_px={} min_px={} end_px={}",
        height.start,
        height.min,
        window_height(pixels.hwnd)
    );
    (elapsed, pixels, state.latest)
}

/// 把指针移到主屏上的目标点并向下滚动若干格，返回发出时刻。绝对坐标按主屏归一化，
/// 沙盒只有主屏。
fn send_wheel_at(x: i32, y: i32, notches: i32) -> Instant {
    desktop_test_guard::assert_allowed(LATENCY_STAGE);
    let (width, height) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let inputs = [
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: x * 65535 / (width - 1),
                    dy: y * 65535 / (height - 1),
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    mouseData: (notches * 120) as u32,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    ..Default::default()
                },
            },
        },
    ];
    let started = Instant::now();
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    assert_eq!(sent as usize, inputs.len(), "应完整发送指针移动与滚轮输入");
    started
}

/// 一轮触底预载的判据结论。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Landing {
    /// 继续观察。
    Wait,
    /// 请调用方发一条探测滚轮。
    Probe,
    /// 新一页已落地且画面停稳，`by_probe` 表示由探测滚轮确认。
    Appended { by_probe: bool },
    /// 探测滚轮发出后等满等待期列表与计数都没变：下方没有新追加的行，或这一页
    /// 已记入日志而画面还没跟上，由调用方对照落地记录区分。
    NoProgress,
    /// 列表纹丝不动而后面还有内容，本轮滚轮没有生效，请调用方重新定位指针再发。
    Resend,
    /// 滚轮已滚不动列表，后面没有更多内容。
    End,
}

/// 一轮触底预载的判据状态。窗口按最近一次处理过的指针移动分发滚轮；指针刚移进来
/// 就注入的滚轮会在这次移动之前被取走，按旧位置分发而落不到列表上，所以列表 1 秒内
/// 纹丝不动而后面还有内容时，按滚轮无效处理。列表停稳而计数未变时发一条小幅滚轮，
/// 探测追加落地晚于列表停稳或计数没有重画的情况。探得动按追加确认，由调用方对照
/// 落地记录断言计数已重画。探不动时由调用方对照落地记录区分：这一页已记入日志而
/// 画面还没跟上，只等计数重画；追加尚未落地，等下一次落地后重新探测。
struct PageRound {
    /// 本轮开始时的画面。
    baseline: Frame,
    /// 滚到当前页尾后还会不会再追加一页。
    expects_append: bool,
    /// 探测滚轮发出时的列表画面与时刻。
    probe: Option<(u64, Duration)>,
    /// 探测已滚出新行，等画面停稳。
    settling: bool,
}

impl PageRound {
    fn new(baseline: Frame, expects_append: bool) -> Self {
        Self {
            baseline,
            expects_append,
            probe: None,
            settling: false,
        }
    }

    fn observe(&mut self, state: &Stability, at: Duration, stable: bool) -> Landing {
        let appended = |by_probe| {
            if stable {
                Landing::Appended { by_probe }
            } else {
                Landing::Wait
            }
        };
        if self.settling {
            return appended(true);
        }
        if state.latest.count != self.baseline.count {
            // 计数变了就是追加落地的直接证据，等画面停稳再结束本轮。
            return appended(false);
        }
        if let Some((list, sent_at)) = self.probe {
            if state.latest.list != list {
                self.settling = true;
                return Landing::Wait;
            }
            return if at - sent_at < PROBE_WAIT {
                Landing::Wait
            } else {
                Landing::NoProgress
            };
        }
        if !state.changed {
            // 本轮滚轮还没有滚动列表。
            return if at < END_OF_LIST {
                Landing::Wait
            } else if self.expects_append {
                Landing::Resend
            } else {
                Landing::End
            };
        }
        if !stable {
            return Landing::Wait;
        }
        if !self.expects_append {
            return Landing::End;
        }
        self.probe = Some((state.latest.list, at));
        Landing::Probe
    }
}

fn wait_for_count_repaint(
    driver: Driver<'_>,
    scenario: &str,
    pixels: &SearchPixels,
    started: Instant,
    baseline: Frame,
) {
    driver.wait(
        &format!("{scenario} 追加落地后画面更新"),
        started,
        || {
            (unsafe { GetForegroundWindow() } == pixels.hwnd
                && pixels.frame().count != baseline.count)
                .then_some(())
        },
    );
}

/// 新页在滚动动画结束前落地时，滚动会延续进新页并再次触底，一轮可能落地两页。
/// 追加次数按实例日志的「追加落地」记录计，像素用于判定停稳与计时。
fn scroll_to_end(scenario: &str, driver: Driver<'_>, pixels: &SearchPixels, mut baseline: Frame) {
    let landed_at_start = driver.log_count(LANDING_MARK);
    // 视口左侧 6px 内容留白仍在 Flickable 内，避开整行的悬浮气泡命中区。
    let pointer = (
        pixels.origin.x + 1,
        pixels.origin.y + pixels.list[pixels.list.len() / 2],
    );
    let expected_appends = (PROJECT_ROWS.div_ceil(PAGE_SIZE) - 1) as usize;
    let mut probes = 0;
    let mut rounds = Vec::new();
    let mut first_scroll = None;
    let mut round = 0;
    let mut idle_rounds = 0;
    loop {
        round += 1;
        let landed_before = driver.log_count(LANDING_MARK);
        let mut appends = landed_before - landed_at_start;
        let mut attempts = 0;
        let (started, mut elapsed, mut state, landing) = loop {
            attempts += 1;
            assert!(
                attempts <= RESEND_LIMIT,
                "{scenario} 滚轮连续 {attempts} 次无效"
            );
            let mut criteria = PageRound::new(baseline, appends < expected_appends);
            let started = send_wheel_at(pointer.0, pointer.1, -PAGE_NOTCHES);
            let mut landing = Landing::Wait;
            let (elapsed, state) = wait_for_frame(
                driver,
                scenario,
                pixels,
                started,
                baseline,
                |state, at, stable| {
                    landing = criteria.observe(state, at, stable);
                    match landing {
                        Landing::Probe => {
                            send_wheel_at(pointer.0, pointer.1, -PROBE_NOTCHES);
                        }
                        Landing::NoProgress => {
                            let landed = driver.log_count(LANDING_MARK);
                            if landed > landed_before {
                                // 这一页已记入日志，只是落地后的布局与绘制还没上屏。只等头部
                                // 计数重画：不发滚轮，也不等不会再有的一次新落地。
                                wait_for_count_repaint(driver, scenario, pixels, started, baseline);
                                criteria.probe = None;
                                landing = Landing::Wait;
                            } else if landed - landed_at_start < expected_appends {
                                // 探不动而后面还有内容：追加落地晚于等待期。等实例日志记下
                                // 下一次落地并确认头部计数已重画，再清掉探测状态继续判定，
                                // 避免带着过期的稳定时间戳立刻重发探测滚轮；本轮耗时含这段等待。
                                driver.wait_for_landings(
                                    &format!("{scenario} 追加落地日志"),
                                    landed + 1,
                                    TIMEOUT,
                                );
                                wait_for_count_repaint(driver, scenario, pixels, started, baseline);
                                criteria.probe = None;
                                landing = Landing::Wait;
                            }
                        }
                        _ => {}
                    }
                    !matches!(landing, Landing::Wait | Landing::Probe)
                },
            );
            // 滚轮无效时从头再来一轮，计时从生效的那一轮算起。
            if landing != Landing::Resend {
                break (started, elapsed, state, landing);
            }
            appends = driver.log_count(LANDING_MARK) - landed_at_start;
        };
        let first_scroll = *first_scroll.get_or_insert(started);
        assert!(
            onscreen_window(TOOLTIP_TITLE, driver.pid).is_none(),
            "{scenario} 滚轮区域触发悬浮气泡"
        );
        let Landing::Appended { by_probe } = landing else {
            appends = driver.wait_for_landings(
                &format!("{scenario} 追加落地日志"),
                landed_at_start + expected_appends,
                END_OF_LIST,
            ) - landed_at_start;
            assert_eq!(appends, expected_appends, "{scenario} 列表提前停止变化");
            let (p50, p95, max) = percentiles(&rounds[1..]);
            // 末尾一轮只用来确认到底，不计入总耗时。
            println!(
                "latency_benchmark scenario={scenario} n={} first_ms={:.2} p50_ms={:.2} p95_ms={:.2} max_ms={:.2} probes={probes} appends={appends} rows={} total_ms={:.2}",
                rounds.len() - 1,
                ms(rounds[0]),
                ms(p50),
                ms(p95),
                ms(max),
                PAGE_SIZE as usize * (appends + 1),
                ms(started.duration_since(first_scroll))
            );
            return;
        };
        let landed = driver.log_count(LANDING_MARK);
        appends = landed - landed_at_start;
        if landed > landed_before {
            if state.latest.count == baseline.count {
                // `追加落地` 日志已落盘但退出 `wait_for_frame` 时新帧尚未渲染上屏
                //（常见于 `by_probe` 停稳路径）；等该页计数重画并停稳后再断言。
                let (new_elapsed, new_state) = wait_for_frame(
                    driver,
                    scenario,
                    pixels,
                    started,
                    state.latest,
                    |observed, _, stable| observed.latest.count != baseline.count && stable,
                );
                elapsed = new_elapsed;
                state = new_state;
            }
            // 本轮有追加落地：头部条目计数必须随之重画。探测轮里列表能滚进新行，
            // 靠的也是这次落地，所以不限于探测确认的样本。
            assert_ne!(
                state.latest.count, baseline.count,
                "{scenario} 追加落地后头部条目计数没有重画"
            );
            idle_rounds = 0;
        } else {
            // 确认追加却没有落地记录：列表区的变化不是滚进了新行（如缩略图补齐）。
            idle_rounds += 1;
            assert!(
                idle_rounds <= RESEND_LIMIT,
                "{scenario} 连续 {idle_rounds} 轮没有新的落地记录"
            );
        }
        // 探测确认的样本含探测等待与探测滚轮的滚动，只能当作上限；逐轮标出并计数。
        probes += usize::from(by_probe);
        rounds.push(elapsed);
        println!(
            "latency_benchmark scenario={scenario} round={round} ms={:.2} rows={} appended={appends}{by_probe}{resent}",
            ms(elapsed),
            PAGE_SIZE as usize * (appends + 1),
            by_probe = if by_probe { " probe=1" } else { "" },
            resent = if attempts > 1 { " resend=1" } else { "" }
        );
        baseline = state.latest;
    }
}

fn with_instance(
    root: &Path,
    stage: &str,
    settings: UserSetting,
    seed: impl FnOnce(&SqliteRepository),
    run: impl FnOnce(Driver<'_>),
) {
    desktop_test_guard::assert_allowed(LATENCY_STAGE);
    let data_root = root.join(stage);
    fs::create_dir(&data_root).unwrap();
    let instance_id = format!("{}-{stage}", root.file_name().unwrap().to_str().unwrap());
    let app_dir = data_root.join("floatpaste");
    let mut cleanup = Cleanup {
        child: None,
        instance_id: instance_id.clone(),
        original_clipboard: None,
        data_root,
    };
    fs::create_dir(&app_dir).unwrap();
    {
        let repository = SqliteRepository::new(&app_dir.join("floatpaste.db")).unwrap();
        repository.save_settings(&settings).unwrap();
        repository
            .save_picker_window_state(&StoredWindowPosition {
                x: 80,
                y: 80,
                width: Some(420),
                height: Some(400),
            })
            .unwrap();
        seed(&repository);
    }
    let mut clipboard = arboard::Clipboard::new().unwrap();
    retry_clipboard(|| clipboard.clear());
    cleanup.child = Some(spawn_instance(
        &[
            ("APPDATA", cleanup.data_root.to_str().unwrap().to_string()),
            ("FLOATPASTE_INSTANCE_ID", instance_id),
            ("FLOATPASTE_SKIP_AUTOSTART_SYNC", "1".to_string()),
            (
                "RUST_LOG",
                "floatpaste=info,floatpaste::search=debug,floatpaste_core=info".to_string(),
            ),
        ],
        true,
    ));
    let target = FocusTargetGuard::acquire().expect("延迟测量需要沙盒交互桌面的目标编辑窗口");
    let driver = Driver {
        pid: cleanup.child.as_ref().unwrap().id(),
        target: &target,
        app_dir: &app_dir,
    };
    driver.wait_log(stage, "全局快捷键已注册", 0, STARTUP_TIMEOUT);
    run(driver);
}

fn save_text(repository: &SqliteRepository, text: &str) -> String {
    let item = NormalizeService::normalize_text(text, None).unwrap();
    repository.save_text_item(&item).unwrap().id
}

#[test]
#[ignore = "按需在 Windows Sandbox 测量真实键鼠交互"]
fn interaction_latency_benchmark() {
    desktop_test_guard::assert_allowed(LATENCY_STAGE);
    let _daily_instance_slot =
        floatpaste_core::platform::windows::single_instance::reserve_clipboard_test_session()
            .expect("无法确认日常实例是否运行，禁止读写测试剪贴板")
            .expect("日常 FloatPaste 正在运行，禁止读写测试剪贴板");
    assert!(
        !clipboard_unusable_before_start(),
        "启动前无法打开剪贴板，参见 docs/testing.md 的失败排查"
    );
    let timer = TimerPeriod::begin();
    // 单次睡眠会被偶然的调度延迟放大，取多次中的最小值作为分辨率。
    let granularity = (0..20)
        .map(|_| {
            let started = Instant::now();
            thread::sleep(POLL);
            started.elapsed()
        })
        .min()
        .unwrap();
    println!(
        "latency_benchmark timer_granularity_ms={:.2}",
        ms(granularity)
    );
    // 测试线程随后退出，无需把 DPI 上下文传回其他测试线程。
    assert!(
        !unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
            .is_invalid(),
        "测量线程需要物理像素坐标"
    );

    let instance_id = format!(
        "e2e-latency-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let root = std::env::temp_dir().join(&instance_id);
    fs::create_dir(&root).unwrap();
    let mut cleanup = Cleanup {
        child: None,
        instance_id,
        original_clipboard: None,
        data_root: root.clone(),
    };
    cleanup.original_clipboard = Some(retry_clipboard(|| ClipboardSnapshot::capture(true)));
    let expected = "交互延迟测量条目 😀";
    for (stage, double_click) in [("keyboard", false), ("double-click", true)] {
        let settings = UserSetting {
            paste_trigger: if double_click {
                PasteTrigger::DoubleClick
            } else {
                PasteTrigger::Click
            },
            picker_position_mode: PickerPositionMode::LastPosition,
            ..UserSetting::default()
        };
        with_instance(
            &root,
            stage,
            settings,
            |repo| {
                if double_click {
                    for index in 0..16 {
                        save_text(repo, &format!("鼠标测量条目 {index}"));
                    }
                    thread::sleep(POLL);
                }
                save_text(repo, expected);
            },
            |driver| {
                if double_click {
                    driver.paste("picker-paste-double-click", PICKER_TITLE, expected, true);
                    driver.paste("search-paste-double-click", SEARCH_TITLE, expected, true);
                } else {
                    for (scenario, title) in [
                        ("picker-summon", PICKER_TITLE),
                        ("search-summon", SEARCH_TITLE),
                    ] {
                        samples(scenario, |_| {
                            let registrations = driver.log_count("会话快捷键已注册");
                            let (elapsed, (hwnd, _)) = driver.open(scenario, title);
                            if title == PICKER_TITLE {
                                driver.picker_ready(scenario, registrations);
                            } else {
                                driver.search_foreground(scenario, hwnd);
                            }
                            driver.close(scenario, title);
                            elapsed
                        });
                    }
                    driver.paste("picker-paste-enter", PICKER_TITLE, expected, false);
                    driver.paste("search-paste", SEARCH_TITLE, expected, false);
                }
            },
        );
    }
    with_instance(
        &root,
        "deep-page",
        UserSetting {
            history_limit: DATA_ROWS,
            ..UserSetting::default()
        },
        |repo| {
            for index in 0..DATA_ROWS {
                let text = if index % 5 == 0 {
                    format!("https://example.test/archive/{index:05}")
                } else {
                    format!(
                        "归档 案例 project-{index:05} 批次{}\n记录正文 中文搜索样例",
                        index % 52
                    )
                };
                let id = save_text(repo, &text);
                if index % 10 == 0 {
                    repo.set_favorited(&id, true).unwrap();
                }
            }
            let results = repo
                .search(SearchQuery {
                    keyword: "project".into(),
                    filters: Default::default(),
                    offset: 0,
                    limit: PAGE_SIZE,
                    sort: SearchSort::RelevanceDesc,
                })
                .unwrap();
            assert_eq!(results.total, PROJECT_ROWS);
        },
        |driver| {
            let mut closes = Vec::with_capacity(SAMPLES);
            samples("search-first-page-10k", |index| {
                let (elapsed, _, _) = first_page(driver, &format!("sample={index}"));
                let closed = driver.close("search-close-10k", SEARCH_TITLE);
                if index > 0 {
                    println!(
                        "latency_benchmark scenario=search-close-10k sample={index} ms={:.2}",
                        ms(closed)
                    );
                    closes.push(closed);
                }
                elapsed
            });
            report("search-close-10k", &closes);
            {
                let (_, pixels, baseline) = first_page(driver, "before-deep-page");
                scroll_to_end("search-deep-page-10k", driver, &pixels, baseline);
                report(
                    "search-close-after-deep-page-10k",
                    &[driver.close("search-close-after-deep-page-10k", SEARCH_TITLE)],
                );
            }
            {
                // 第二趟同样到底，先让输入队列与界面停下来再关闭。
                let (_, pixels, baseline) = first_page(driver, "before-deep-page-idle");
                scroll_to_end("search-deep-page-idle-10k", driver, &pixels, baseline);
                thread::sleep(IDLE_BEFORE_CLOSE);
                report(
                    "search-close-idle-after-deep-page-10k",
                    &[driver.close("search-close-idle-after-deep-page-10k", SEARCH_TITLE)],
                );
            }
        },
    );
    drop(cleanup);
    drop(timer);
    report_frame_reads();
    println!("latency_benchmark complete");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_use_upper_median_and_nearest_rank_p95() {
        let samples = (1..=21)
            .rev()
            .map(Duration::from_millis)
            .collect::<Vec<_>>();
        assert_eq!(
            percentiles(&samples),
            (
                Duration::from_millis(11),
                Duration::from_millis(20),
                Duration::from_millis(21)
            )
        );
    }

    /// 带画面稳定状态的一轮判据，便于按毫秒时刻喂帧。
    struct Fed {
        round: PageRound,
        state: Stability,
    }

    impl Fed {
        fn new(expects_append: bool) -> Self {
            let base = Frame { list: 1, count: 10 };
            Self {
                round: PageRound::new(base, expects_append),
                state: Stability {
                    latest: base,
                    since: Duration::ZERO,
                    changed: false,
                },
            }
        }

        fn at(&mut self, list: u64, count: u64, millis: u64) -> Landing {
            let at = Duration::from_millis(millis);
            let stable = self.state.observe(Frame { list, count }, at);
            self.round.observe(&self.state, at, stable)
        }
    }

    #[test]
    fn page_round_ends_once_count_changes_and_settles() {
        let mut fed = Fed::new(true);
        assert_eq!(fed.at(2, 10, 100), Landing::Wait);
        // 计数变了但画面还没停稳。
        assert_eq!(fed.at(2, 15, 400), Landing::Wait);
        assert_eq!(fed.at(2, 15, 600), Landing::Appended { by_probe: false });
    }

    #[test]
    fn page_round_probes_when_count_stays_stale() {
        let mut fed = Fed::new(true);
        assert_eq!(fed.at(2, 10, 100), Landing::Wait);
        assert_eq!(fed.at(2, 10, 380), Landing::Probe);
        assert_eq!(fed.at(2, 10, 420), Landing::Wait);
        // 探测滚出了新行，等画面停稳再确认。
        assert_eq!(fed.at(3, 10, 500), Landing::Wait);
        assert_eq!(fed.at(3, 10, 699), Landing::Wait);
        assert_eq!(fed.at(3, 10, 700), Landing::Appended { by_probe: true });
    }

    #[test]
    fn page_round_reports_no_progress_when_probe_does_not_scroll() {
        let mut fed = Fed::new(true);
        assert_eq!(fed.at(2, 10, 100), Landing::Wait);
        assert_eq!(fed.at(2, 10, 380), Landing::Probe);
        assert_eq!(fed.at(2, 10, 529), Landing::Wait);
        assert_eq!(fed.at(2, 10, 530), Landing::NoProgress);
    }

    #[test]
    fn page_round_accepts_count_that_arrives_during_probe() {
        let mut fed = Fed::new(true);
        assert_eq!(fed.at(2, 10, 100), Landing::Wait);
        assert_eq!(fed.at(2, 10, 380), Landing::Probe);
        assert_eq!(fed.at(2, 15, 450), Landing::Wait);
        assert_eq!(fed.at(2, 15, 650), Landing::Appended { by_probe: false });
    }

    #[test]
    fn page_round_resends_when_wheel_has_no_effect_before_the_end() {
        let mut fed = Fed::new(true);
        assert_eq!(fed.at(1, 10, 900), Landing::Wait);
        assert_eq!(fed.at(1, 10, 1000), Landing::Resend);
    }

    #[test]
    fn page_round_reports_end_after_a_wheel_without_effect() {
        let mut fed = Fed::new(false);
        assert_eq!(fed.at(1, 10, 900), Landing::Wait);
        assert_eq!(fed.at(1, 10, 1000), Landing::End);
    }

    #[test]
    fn page_round_reports_end_after_final_scroll_settles() {
        let mut fed = Fed::new(false);
        assert_eq!(fed.at(2, 10, 100), Landing::Wait);
        assert_eq!(fed.at(2, 10, 299), Landing::Wait);
        assert_eq!(fed.at(2, 10, 300), Landing::End);
    }

    #[test]
    fn changed_frame_restarts_stability_window() {
        let first = Frame { list: 1, count: 1 };
        let list_changed = Frame { list: 2, count: 1 };
        let appended = Frame { list: 2, count: 2 };
        let mut state = Stability {
            latest: first,
            since: Duration::ZERO,
            changed: false,
        };
        assert!(state.observe(first, STILL));
        assert!(!state.changed);
        assert!(!state.observe(list_changed, Duration::from_millis(210)));
        assert!(!state.observe(appended, Duration::from_millis(400)));
        assert!(!state.observe(appended, Duration::from_millis(599)));
        assert!(state.observe(appended, Duration::from_millis(600)));
        assert!(state.changed);
    }
}
