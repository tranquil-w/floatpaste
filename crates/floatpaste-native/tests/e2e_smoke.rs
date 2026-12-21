//! L3 真进程端到端冒烟：spawn 真实二进制，靠隔离钩子把被测实例的数据与
//! 系统副作用圈在临时目录内（APPDATA 重定向隔离数据库/图片/日志；
//! FLOATPASTE_INSTANCE_ID 隔离单实例互斥量与唤醒事件；
//! FLOATPASTE_RETENTION_FIRST_DELAY_MS 把首轮保留清理缩短到秒级；
//! FLOATPASTE_SKIP_AUTOSTART_SYNC 挡住对真实系统 Run 键与任务计划的同步）。
//!
//! 外部驱动只走真实用户路径：写系统剪贴板触发录入、二次启动进程经唤醒
//! 事件开关速贴面板、命名事件驱动托盘「切换监听」「打开搜索」与搜索窗
//! Esc 关闭（key-close 回调，与按键经键位解析后的终点相同）的处理路径；
//! 断言落在隔离库（只读连接）与窗口几何/前台归属上。
//! 官方 Windows Sandbox 另通过系统键鼠分发和独立编辑窗口验证上屏路径。
//!
//! 单测试函数串行推进：系统剪贴板、全局热键、速贴窗口都是会话级全局
//! 资源，不可并行。运行期间被测实例会短暂占用配置的全局快捷键并读写
//! 剪贴板，结束时尽力恢复原文本。

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{atomic::AtomicBool, atomic::Ordering, Arc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use floatpaste_core::{
    domain::settings::{PasteTrigger, PickerPositionMode, StoredWindowPosition, UserSetting},
    platform::windows::picker_position::{
        current_cursor_point, primary_monitor_work_area, work_area_from_point,
    },
    repository::sqlite_repository::SqliteRepository,
    services::normalize_service::NormalizeService,
    services::picker_position_service::center_in_work_area,
};
use floatpaste_core::{
    domain::{
        clip_item::{ClipType, PasteMode, SearchFilters, SearchQuery, SearchSort},
        error::AppError,
    },
    platform::windows::{
        clipboard_formats::{write_text_formats, ClipboardSnapshot},
        file_clipboard::write_file_paths_to_clipboard,
    },
    services::{
        history_service::HistoryService,
        html_format::{encode_html_fragment, MAX_HTML_BYTES},
        image_storage::ImageStorage,
        paste_support::{publish_item, schedule_clipboard_restore},
    },
    state::CoreState,
};
use windows::{
    core::{w, BOOL, PCWSTR},
    Win32::{
        Foundation::{HWND, LPARAM, RECT, WPARAM},
        System::DataExchange::{CloseClipboard, OpenClipboard},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{
                GetDoubleClickTime, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
                KEYBDINPUT, KEYEVENTF_KEYUP, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEINPUT,
                VIRTUAL_KEY, VK_CONTROL, VK_MENU, VK_OEM_3, VK_Q, VK_RETURN,
            },
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, DispatchMessageW, EnumWindows, GetForegroundWindow,
                GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
                PeekMessageW, SetCursorPos, SetWindowTextW, ShowWindow, TranslateMessage,
                ES_MULTILINE, MSG, PM_REMOVE, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE,
                WS_OVERLAPPEDWINDOW,
            },
        },
    },
};

/// 预置未收藏条目数：越过 history_limit 触发溢出清理
const BULK_ITEMS: usize = 105;
const HISTORY_LIMIT: u32 = 100;
const PICKER_TITLE: &str = "FloatPaste · 速贴";
const SEARCH_TITLE: &str = "FloatPaste · 搜索";
const TOOLTIP_TITLE: &str = "FloatPaste · 悬浮气泡";
/// 停屏位在 Windows 坐标下限（-32000），左上角小于该阈值视为屏外
const OFFSCREEN_THRESHOLD: i32 = -30_000;

// 测试入口是 crate 根，子模块默认只会在 tests/ 下查找；显式指到同名目录，避免成为独立测试目标。
#[path = "../src/desktop_test_guard.rs"]
mod desktop_test_guard;
#[path = "e2e_smoke/latency_benchmark.rs"]
mod latency_benchmark;
#[path = "e2e_smoke/resources.rs"]
mod resources;

const DESKTOP_TEST_STAGE: &str = "L3 e2e_smoke";

fn wait_until(timeout: Duration, interval: Duration, mut probe: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if probe() {
            return true;
        }
        thread::sleep(interval);
    }
    probe()
}

/// 启动前约 1.2 秒内探测能否打开剪贴板，只反映当时的可用性，不判定占用原因。
/// 普通模式可跳过并报告缺失覆盖，严格模式失败；运行中失败仍由短重试后 panic 兜底。
fn clipboard_unusable_before_start() -> bool {
    desktop_test_guard::assert_allowed(DESKTOP_TEST_STAGE);
    for _ in 0..8 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            unsafe {
                let _ = CloseClipboard();
            }
            return false;
        }
        thread::sleep(Duration::from_millis(150));
    }
    true
}
/// 剪贴板是互斥资源，输入法、剪贴板管理器等外部进程会间歇占用；
/// 写入类操作短重试，持续失败才让测试失败
fn retry_clipboard<T, E: std::fmt::Debug>(mut op: impl FnMut() -> Result<T, E>) -> T {
    let mut last = None;
    for _ in 0..15 {
        match op() {
            Ok(value) => return value,
            Err(error) => last = Some(error),
        }
        thread::sleep(Duration::from_millis(200));
    }
    panic!("剪贴板操作短重试后仍失败: {last:?}；保留隔离目录与实例日志，区分占用、格式转换和实例行为，排查步骤见 docs/testing.md");
}

/// 单次锁内发布文本与隐私标记，避免监听先看到未加标记的中间态。
fn write_marked_text(text: &str, name: &str, value: u32) -> Result<(), AppError> {
    desktop_test_guard::assert_allowed(DESKTOP_TEST_STAGE);
    use windows::Win32::System::DataExchange::RegisterClipboardFormatW;

    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let marker = unsafe { RegisterClipboardFormatW(PCWSTR(name.as_ptr())) };
    let html = unsafe { RegisterClipboardFormatW(windows::core::w!("HTML Format")) };
    if marker == 0 || html == 0 {
        return Err(AppError::Message("注册测试格式失败".into()));
    }
    let bytes = text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    write_test_formats(&[
        (marker, value.to_le_bytes().to_vec()),
        (13, bytes),
        (html, encode_html_fragment("<b>受保护富文本</b>")),
    ])
}

struct ClipboardTestOwner(HWND);

impl ClipboardTestOwner {
    fn new() -> Result<Self, AppError> {
        Ok(Self(unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                windows::core::w!("STATIC"),
                windows::core::w!("FloatPasteClipboardTest"),
                Default::default(),
                0,
                0,
                0,
                0,
                Some(windows::Win32::UI::WindowsAndMessaging::HWND_MESSAGE),
                None,
                None,
                None,
            )?
        }))
    }
}

impl Drop for ClipboardTestOwner {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

fn write_test_formats(formats: &[(u32, Vec<u8>)]) -> Result<(), AppError> {
    desktop_test_guard::assert_allowed(DESKTOP_TEST_STAGE);
    use windows::Win32::{
        Foundation::{GlobalFree, HANDLE},
        System::{
            DataExchange::{EmptyClipboard, SetClipboardData},
            Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE},
        },
    };
    let owner = ClipboardTestOwner::new()?;
    unsafe {
        OpenClipboard(Some(owner.0))?;
    }
    let result = (|| {
        unsafe {
            EmptyClipboard()?;
        }
        for (format, bytes) in formats {
            let global = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len())? };
            let ptr = unsafe { GlobalLock(global) }.cast::<u8>();
            if ptr.is_null() {
                unsafe {
                    let _ = GlobalFree(Some(global));
                }
                return Err(AppError::Message("测试载荷分配失败".into()));
            }
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
                let _ = GlobalUnlock(global);
                if let Err(error) = SetClipboardData(*format, Some(HANDLE(global.0))) {
                    let _ = GlobalFree(Some(global));
                    return Err(AppError::Windows(error));
                }
            }
        }
        Ok(())
    })();
    unsafe {
        let _ = CloseClipboard();
    }
    result
}

fn signal_session_change(process_id: u32, locked: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowExW, SendMessageW, HWND_MESSAGE, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK,
        WTS_SESSION_UNLOCK,
    };
    let mut after = None;
    loop {
        let hwnd = unsafe {
            FindWindowExW(
                Some(HWND_MESSAGE),
                after,
                windows::core::w!("FloatPasteClipboardMonitor"),
                PCWSTR::null(),
            )
        }
        .expect("找到隔离实例剪贴板消息窗");
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == process_id {
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_WTSSESSION_CHANGE,
                    Some(WPARAM(if locked {
                        WTS_SESSION_LOCK
                    } else {
                        WTS_SESSION_UNLOCK
                    } as usize)),
                    Some(LPARAM(0)),
                );
            }
            break;
        }
        after = Some(hwnd);
    }
}

/// 只读连接查隔离库；被测实例持有写连接（短事务），busy_timeout 兜并发。
/// 库文件由测试预置或实例已创建时才可调用：只读打开不存在的文件会报错
fn count_rows(db_path: &Path, sql: &str, param: Option<&str>) -> i64 {
    let connection =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    connection.busy_timeout(Duration::from_secs(5)).unwrap();
    match param {
        Some(value) => connection
            .query_row(sql, [value], |row| row.get(0))
            .unwrap(),
        None => connection.query_row(sql, [], |row| row.get(0)).unwrap(),
    }
}

/// 轮询友好的行数探测：库文件不存在、刚创建尚未提交或只读连接撞上
/// WAL 恢复等瞬时错误都返回 0 继续轮询；超时失败仍由上层断言负责，
/// 不会把瞬时错误当作通过
fn count_rows_if_exists(db_path: &Path, sql: &str, param: Option<&str>) -> i64 {
    fn try_count(db_path: &Path, sql: &str, param: Option<&str>) -> Option<i64> {
        let connection = rusqlite::Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .ok()?;
        connection.busy_timeout(Duration::from_secs(5)).ok()?;
        let result = match param {
            Some(value) => connection.query_row(sql, [value], |row| row.get(0)),
            None => connection.query_row(sql, [], |row| row.get(0)),
        };
        result.ok()
    }
    if !db_path.exists() {
        return 0;
    }
    try_count(db_path, sql, param).unwrap_or(0)
}

fn count_active_unfavorited(db_path: &Path) -> i64 {
    count_rows(
        db_path,
        "SELECT COUNT(*) FROM clip_items WHERE deleted_at IS NULL AND is_favorited = 0",
        None,
    )
}

fn active_full_text_exists(db_path: &Path, text: &str) -> bool {
    count_rows(
        db_path,
        "SELECT COUNT(*) FROM clip_items WHERE deleted_at IS NULL AND full_text = ?1",
        Some(text),
    ) > 0
}

/// 只读查询隔离库 settings 表，取 user_settings JSON 的 pauseMonitoring
/// 当前落库值（UserSetting 按 serde camelCase 序列化；托盘切换监听翻转后
/// 经 update_settings 即时落库，可作切换已受理的确认信号）
fn monitoring_paused(db_path: &Path) -> bool {
    let connection =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    connection.busy_timeout(Duration::from_secs(5)).unwrap();
    let raw: String = connection
        .query_row(
            "SELECT value FROM settings WHERE key = 'user_settings'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    serde_json::from_str::<serde_json::Value>(&raw)
        .ok()
        .and_then(|value| {
            value
                .get("pauseMonitoring")
                .and_then(|field| field.as_bool())
        })
        .unwrap_or(false)
}

/// 速贴显隐是「屏内/屏外停屏」语义而非 SW_HIDE：隐藏=平移到 (-32000,-32000)，
/// Win32 可见性恒真。以窗口左上角是否落在屏内判定面板开合
fn picker_onscreen(process_id: u32) -> bool {
    onscreen_window(PICKER_TITLE, process_id).is_some()
}

struct WindowEnumState {
    title: &'static str,
    process_id: u32,
    found: Option<(isize, RECT)>,
}

unsafe extern "system" fn enum_onscreen_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &mut *(lparam.0 as *mut WindowEnumState);
    let mut process_id = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut process_id));
    if process_id != state.process_id {
        return BOOL::from(true);
    }
    let mut text = [0u16; 64];
    let len = GetWindowTextW(hwnd, &mut text);
    if len > 0 && String::from_utf16_lossy(&text[..len as usize]) == state.title {
        let mut rect = RECT::default();
        // 屏内过滤必须叠加可见性：winit 预建的隐藏窗口自进程启动起就停在
        // 级联默认位（CI 实测 top 130~156），矩形上过得了停屏位阈值；不看
        // IsWindowVisible 会把「尚未装配/落位」的隐藏窗口当成已落位，测试
        // 与应用赛跑（CI 实测测试先赢：应用随即将窗正确落位 top=50，断言
        // 却已拿默认位 130 失败）。装配后的搜索窗走 Slint show + 停屏平移，
        // Win32 恒可见，可见性过滤不影响正常路径
        if GetWindowRect(hwnd, &mut rect).is_ok()
            && rect.left > OFFSCREEN_THRESHOLD
            && rect.top > OFFSCREEN_THRESHOLD
            && IsWindowVisible(hwnd).as_bool()
        {
            state.found = Some((hwnd.0 as isize, rect));
            return BOOL::from(false);
        }
    }
    BOOL::from(true)
}

/// 按进程、标题与屏内可见性查找，隔离日常实例及同场景的其他被测实例。
fn onscreen_window(title: &'static str, process_id: u32) -> Option<(isize, RECT)> {
    let mut state = WindowEnumState {
        title,
        process_id,
        found: None,
    };
    unsafe {
        let _ = EnumWindows(
            Some(enum_onscreen_window_proc),
            LPARAM(&mut state as *mut _ as isize),
        );
    }
    state.found
}

fn onscreen_search_window(process_id: u32) -> Option<(isize, RECT)> {
    onscreen_window(SEARCH_TITLE, process_id)
}

/// 搜索窗在自身 DPI 下的满高（物理像素）：窗口逻辑 max 620px，首开无
/// 历史基线时以该高度起步并按光标所在工作区居中
fn search_window_full_height(hwnd: isize) -> i32 {
    let dpi = unsafe { GetDpiForWindow(HWND(hwnd as *mut _)) };
    (620.0 * dpi as f32 / 96.0).round() as i32
}

/// 搜索窗开窗落位的期望上边沿：被测实例与测试进程读的是同一静止光标，
/// 用同源的居中计算复算「满高起步」的居中 top，作为顶边锚定的基准——
/// 直接对比窗口两次读数会在「首读已收缩完成」时漏检重居中回归。
/// 光标读取被拒（输入桌面不可达，CI 断连会话必现）时与应用同样退回
/// 主屏工作区：单屏下矩形相同，基准与落位仍逐位一致
fn expected_search_top_at_full_height(full_height: i32) -> i32 {
    let work = match current_cursor_point().and_then(|cursor| work_area_from_point(cursor)) {
        Ok(work) => work,
        Err(error) => {
            eprintln!("[e2e] 光标/工作区不可得（{error}），基准退回主屏工作区");
            primary_monitor_work_area().expect("主屏工作区不可得")
        }
    };
    center_in_work_area(work, 0, full_height).y
}

/// 焦点还原与上屏断言的目标：测试进程创建的屏外顶层编辑窗口。搜索窗
/// 打开瞬间捕获当前前台为会话目标，关闭后「前台还原给目标」的断言要求
/// 该目标确定可控。无人值守会话（前台锁定策略拒绝转让，CI 断连环境必现）
/// 拿不到前台时返回 None，调用方跳过焦点段——焦点语义只能在交互桌面
/// 验证，窗口几何断言不受影响照常执行
struct FocusTargetGuard {
    hwnd: isize,
}

/// 泵掉目标窗口的待处理消息（绘制等）：不泵则 SetForegroundWindow 后的
/// 前台归属可能滞后于可见性建立
fn pump_window_messages(hwnd: HWND) {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, Some(hwnd), 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

impl FocusTargetGuard {
    fn acquire() -> Option<Self> {
        desktop_test_guard::assert_allowed(DESKTOP_TEST_STAGE);
        unsafe {
            let module = GetModuleHandleW(None).ok()?;
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                w!(""),
                WS_OVERLAPPEDWINDOW | WINDOW_STYLE(ES_MULTILINE as u32),
                -32000,
                -32000,
                240,
                160,
                None,
                None,
                Some(module.into()),
                None,
            )
            .ok()?;
            let _ = ShowWindow(hwnd, SW_SHOW);
            // 测试进程未必是前台进程（cargo 经工具链/CI 拉起，前台在终端/
            // IDE 上或无人值守会话无前台），裸 SetForegroundWindow 受前台锁
            // 拒绝——复用被测实例同款 AttachThreadInput 抢前台手法
            floatpaste_core::platform::windows::active_app::ActiveAppResolver::force_foreground_window(
                hwnd.0 as isize,
            );
            let owned = wait_until(Duration::from_secs(3), Duration::from_millis(50), || {
                pump_window_messages(hwnd);
                GetForegroundWindow() == hwnd
            });
            if !owned {
                let _ = DestroyWindow(hwnd);
                return None;
            }
            Some(Self {
                hwnd: hwnd.0 as isize,
            })
        }
    }

    fn has_foreground(&self) -> bool {
        pump_window_messages(HWND(self.hwnd as *mut _));
        (unsafe { GetForegroundWindow().0 as isize }) == self.hwnd
    }

    fn assert_received(&self, expected: &str, stage: &str) {
        let mut actual = String::new();
        assert!(
            wait_until(Duration::from_secs(10), Duration::from_millis(25), || {
                let foreground = self.has_foreground();
                let mut buffer = [0; 256];
                let len = unsafe { GetWindowTextW(HWND(self.hwnd as *mut _), &mut buffer) };
                actual = String::from_utf16_lossy(&buffer[..len as usize]);
                foreground && actual == expected
            }),
            "{stage}应归还前台并粘贴到目标编辑窗口，实际收到 {actual:?}，预期 {expected:?}"
        );
    }
}

impl Drop for FocusTargetGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(HWND(self.hwnd as *mut _));
        }
    }
}

fn send_key_chord(keys: &[VIRTUAL_KEY]) -> Instant {
    desktop_test_guard::assert_allowed(DESKTOP_TEST_STAGE);
    let make_input = |key, flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    let inputs: Vec<_> = keys
        .iter()
        .map(|&key| make_input(key, Default::default()))
        .chain(
            keys.iter()
                .rev()
                .map(|&key| make_input(key, KEYEVENTF_KEYUP)),
        )
        .collect();
    let started = Instant::now();
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    assert_eq!(sent as usize, inputs.len(), "应完整发送测试组合键 {keys:?}");
    started
}

fn verify_keyboard_paste(target: &FocusTargetGuard, pid: u32, app_dir: &Path, stamp: &str) {
    let db_path = app_dir.join("floatpaste.db");
    let timeout = Duration::from_secs(10);
    let poll = Duration::from_millis(25);

    let plain = format!("e2e-picker-中文😀-{stamp}");
    retry_clipboard(|| write_text_formats(&plain, None, None));
    assert!(
        wait_until(timeout, poll, || active_full_text_exists(&db_path, &plain)),
        "速贴上屏前应已录入普通文本"
    );
    assert!(target.has_foreground(), "呼出速贴前目标须持有前台");
    send_key_chord(&[VK_MENU, VK_OEM_3]);
    assert!(
        wait_until(timeout, poll, || {
            // 会话键在专用线程异步注册，窗口显屏并不代表 Enter 已就绪。
            target.has_foreground()
                && picker_onscreen(pid)
                && instance_log_contains(app_dir, "会话快捷键已注册")
        }),
        "Alt+反引号应打开速贴并接管会话键，目标仍持有前台"
    );
    send_key_chord(&[VK_RETURN]);
    target.assert_received(&plain, "速贴普通文本上屏");
    assert!(!picker_onscreen(pid), "上屏后速贴应停屏");
    // 等上屏线程完成活动时间更新，再录入搜索条目，避免两者竞争列表首行。
    assert!(
        wait_until(timeout, poll, || {
            count_rows(
                &db_path,
                "SELECT COUNT(*) FROM clip_items WHERE full_text = ?1 AND last_used_at IS NOT NULL",
                Some(&plain),
            ) == 1
        }),
        "速贴上屏后应更新条目使用时间"
    );
    eprintln!("[e2e] 速贴快捷键与普通文本上屏通过");

    unsafe { SetWindowTextW(HWND(target.hwnd as *mut _), w!("")) }.unwrap();
    let rich = format!("e2e-search-中文😀-{stamp}");
    let html = encode_html_fragment(&format!("<b>{rich}</b>"));
    retry_clipboard(|| write_text_formats(&rich, Some(&html), None));
    assert!(
        wait_until(timeout, poll, || {
            count_rows(
                &db_path,
                "SELECT COUNT(*) FROM clip_items ci JOIN clip_text_formats f ON f.item_id = ci.id \
             WHERE ci.full_text = ?1 AND ci.deleted_at IS NULL",
                Some(&rich),
            ) == 1
        }),
        "搜索上屏前应已录入富文本"
    );
    assert_eq!(
        retry_clipboard(|| ClipboardSnapshot::capture(true)).html(),
        Some(html.as_slice())
    );
    assert!(target.has_foreground(), "呼出搜索前目标须持有前台");
    send_key_chord(&[VK_MENU, VK_Q]);
    assert!(
        wait_until(timeout, poll, || {
            target.has_foreground(); // 搜索激活时仍需泵目标窗口的消息。
            onscreen_search_window(pid).is_some_and(|(hwnd, rect)| {
                (unsafe { GetForegroundWindow().0 as isize }) == hwnd
                    && rect.bottom - rect.top < search_window_full_height(hwnd) * 550 / 620
            })
        }),
        "Alt+Q 应打开搜索、取得前台并加载结果"
    );
    send_key_chord(&[VK_CONTROL, VK_RETURN]);
    target.assert_received(&rich, "搜索富文本按纯文本上屏");
    assert!(onscreen_search_window(pid).is_none(), "上屏后搜索窗应停屏");
    let published = retry_clipboard(|| ClipboardSnapshot::capture(true));
    assert_eq!(published.text().as_deref(), Some(rich.as_str()));
    assert!(published.html().is_none(), "搜索次级上屏不得发布 HTML");
    eprintln!("[e2e] 搜索快捷键与富文本按纯文本上屏通过");
}

fn send_left_click() -> Instant {
    desktop_test_guard::assert_allowed(DESKTOP_TEST_STAGE);
    let inputs = [MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP].map(|flags| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                ..Default::default()
            },
        },
    });
    let started = Instant::now();
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    assert_eq!(sent as usize, inputs.len(), "应完整发送鼠标左键按下及释放");
    started
}

fn verify_mouse_paste(stamp: &str, trigger: PasteTrigger, fixed: bool) {
    const ROW_COUNT: usize = 17;
    let stage = match trigger {
        PasteTrigger::Click => "单击上屏",
        PasteTrigger::DoubleClick => "双击上屏",
    };
    let instance_id = format!("e2e-mouse-{trigger:?}-{fixed}-{stamp}");
    let data_root = std::env::temp_dir().join(&instance_id);
    fs::create_dir(&data_root).unwrap();
    let mut cleanup = Cleanup {
        child: None,
        instance_id: instance_id.clone(),
        original_clipboard: None,
        data_root: data_root.clone(),
    };
    let app_dir = data_root.join("floatpaste");
    fs::create_dir(&app_dir).unwrap();
    let expected = format!("e2e-mouse-中文😀-{trigger:?}-{stamp}");
    {
        let repository = SqliteRepository::new(&app_dir.join("floatpaste.db")).unwrap();
        repository
            .save_settings(&UserSetting {
                paste_trigger: trigger,
                picker_position_mode: PickerPositionMode::LastPosition,
                ..UserSetting::default()
            })
            .unwrap();
        repository
            .save_picker_window_state(&StoredWindowPosition {
                x: 80,
                y: 80,
                width: Some(420),
                height: Some(400),
            })
            .unwrap();
        if fixed {
            use floatpaste_core::repository::{DockEdge, FixedPicker};
            repository
                .save_fixed_picker(Some(FixedPicker {
                    x: 80,
                    y: 80,
                    edge: Some(DockEdge::Left),
                }))
                .unwrap();
            unsafe { SetCursorPos(600, 80) }.unwrap();
        }
        // 保持列表可滚动，覆盖 Flickable 拦截鼠标按下的路径。
        for index in 0..ROW_COUNT - 1 {
            let item =
                NormalizeService::normalize_text(&format!("e2e-mouse-row-{index}"), None).unwrap();
            repository.save_text_item(&item).unwrap();
        }
        thread::sleep(Duration::from_millis(1));
        let item = NormalizeService::normalize_text(&expected, None).unwrap();
        repository.save_text_item(&item).unwrap();
    }
    let mut clipboard = arboard::Clipboard::new().unwrap();
    retry_clipboard(|| clipboard.clear());
    let envs = [
        ("APPDATA", data_root.to_str().unwrap().to_owned()),
        ("FLOATPASTE_INSTANCE_ID", instance_id),
        ("FLOATPASTE_SKIP_AUTOSTART_SYNC", "1".to_owned()),
    ];
    cleanup.child = Some(spawn_instance(&envs, true));
    let pid = cleanup.child.as_ref().unwrap().id();
    let target = FocusTargetGuard::acquire().expect("沙盒鼠标上屏验收需要目标编辑窗口");
    // 实例刚启动，全局快捷键在专用线程异步注册，注册前的组合键会丢失。
    // 等注册完成后只呼出一次：落位前重发会把已打开的面板切回关闭（调试
    // 构建首次呼出约 400–500ms，固定的重发间隔与之相撞）
    assert!(
        wait_until(Duration::from_secs(15), Duration::from_millis(25), || {
            instance_log_contains(&app_dir, "全局快捷键已注册")
        }),
        "被测实例应完成全局快捷键注册"
    );
    assert!(target.has_foreground(), "呼出速贴前目标须持有前台");
    if !fixed {
        send_key_chord(&[VK_MENU, VK_OEM_3]);
    }
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(25), || {
            target.has_foreground() && picker_onscreen(pid)
        }),
        "速贴应落位且目标保有前台"
    );
    if fixed {
        let (_, rect) = onscreen_window(PICKER_TITLE, pid).unwrap();
        let area = floatpaste_core::platform::windows::picker_position::work_area_from_point(
            floatpaste_core::platform::windows::picker_position::ScreenPoint { x: 80, y: 80 },
        )
        .unwrap();
        assert_eq!(rect.left, area.left, "启动须恢复左侧停靠");
        thread::sleep(Duration::from_millis(250));
        unsafe { SetCursorPos(rect.left + 2, rect.top + 80) }.unwrap();
        thread::sleep(Duration::from_millis(600));
    }
    for (title, row_y) in [(PICKER_TITLE, 80), (SEARCH_TITLE, 124)] {
        if title == SEARCH_TITLE {
            unsafe { SetWindowTextW(HWND(target.hwnd as *mut _), w!("")) }.unwrap();
            retry_clipboard(|| clipboard.clear());
            assert!(target.has_foreground(), "呼出搜索前目标须持有前台");
            send_key_chord(&[VK_MENU, VK_Q]);
            assert!(
                wait_until(Duration::from_secs(10), Duration::from_millis(25), || {
                    target.has_foreground(); // 搜索激活时仍需泵目标窗口的消息。
                    onscreen_search_window(pid).is_some_and(|(hwnd, _)| {
                        (unsafe { GetForegroundWindow().0 as isize }) == hwnd
                    })
                }),
                "搜索应取得前台"
            );
        }
        let (hwnd, rect) = onscreen_window(title, pid).unwrap();
        let dpi = unsafe { GetDpiForWindow(HWND(hwnd as *mut _)) } as i32;
        // 首行正文区域，避开窗口边缘和行右侧操作按钮。
        let x = rect.left + (rect.right - rect.left) / 2;
        let y = rect.top + row_y * dpi / 96;
        let mut offset = 0;
        assert!(
            wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
                if onscreen_window(TOOLTIP_TITLE, pid).is_some() {
                    return true;
                }
                // 宿主已停屏时再移动指针也不会有悬停，与「宿主在屏而气泡未显示」
                // 分开报告，实例日志尾部见收尾守卫
                assert!(
                    onscreen_window(title, pid).is_some(),
                    "{title}等待首行悬浮气泡期间已停屏"
                );
                // 窗口落位先于搜索结果加载，移动指针直到真实条目收到悬停。
                // 交替移动一像素，避免 Windows 合并相同位置的 WM_MOUSEMOVE。
                unsafe { SetCursorPos(x + offset, y) }.unwrap();
                offset ^= 1;
                false
            }),
            "{title}首行应收到鼠标移动并显示悬浮气泡"
        );
        if trigger == PasteTrigger::DoubleClick {
            send_left_click();
            // 等单击超过 Slint 的 500ms 双击间隔，再发送独立的一对点击。
            let click_interval = unsafe { GetDoubleClickTime() }.max(500);
            thread::sleep(Duration::from_millis(u64::from(click_interval) + 50));
            assert!(
                onscreen_window(title, pid).is_some(),
                "双击模式下单击应保持{title}打开"
            );
            assert!(
                retry_clipboard(|| ClipboardSnapshot::capture(true))
                    .text()
                    .is_none(),
                "双击模式下单击{title}不得发布条目"
            );
            send_left_click();
            thread::sleep(Duration::from_millis(80));
        }
        send_left_click();
        target.assert_received(&expected, &format!("{title}{stage}"));
        if fixed {
            assert!(picker_onscreen(pid) && target.has_foreground());
            eprintln!("[e2e] 启动恢复停靠、悬停展开、固定显示鼠标上屏通过");
            return;
        }
        assert!(
            onscreen_window(title, pid).is_none(),
            "{stage}后{title}应停屏"
        );
        eprintln!("[e2e] {title}{stage}通过");
    }
    if trigger == PasteTrigger::Click {
        resources::verify(cleanup.child.as_ref().unwrap(), &cleanup.instance_id);
    }
}

/// 停屏浮层装配闪现守卫：启动到首次主动打开速贴前，主实例的全部
/// 业务窗口必须停在屏外或隐藏；采样可见性和位置，防止先 show 后停屏。
/// 活跃会话允许合法悬浮气泡，因此首次打开速贴前收口。
struct RogueWindowGuard {
    hit: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

struct RogueScanState {
    process_id: u32,
    hit: Arc<AtomicBool>,
}

unsafe extern "system" fn rogue_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &mut *(lparam.0 as *mut RogueScanState);
    let mut process_id = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut process_id));
    if process_id != state.process_id {
        return BOOL::from(true);
    }
    let mut text = [0u16; 64];
    let len = GetWindowTextW(hwnd, &mut text);
    if len > 0 {
        let title = String::from_utf16_lossy(&text[..len as usize]);
        if title.starts_with("FloatPaste") || title.eq_ignore_ascii_case("floatpaste") {
            let mut rect = RECT::default();
            if IsWindowVisible(hwnd).as_bool()
                && GetWindowRect(hwnd, &mut rect).is_ok()
                && rect.left > OFFSCREEN_THRESHOLD
                && rect.top > OFFSCREEN_THRESHOLD
            {
                eprintln!("[e2e] 主实例停屏浮层意外上屏: {title}");
                state.hit.store(true, Ordering::SeqCst);
            }
        }
    }
    BOOL::from(true)
}

impl RogueWindowGuard {
    fn start(process_id: u32) -> Self {
        let hit = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let hit_for_worker = hit.clone();
        let stop_for_worker = stop.clone();
        let worker = thread::spawn(move || {
            while !stop_for_worker.load(Ordering::Relaxed) {
                let mut state = RogueScanState {
                    process_id,
                    hit: hit_for_worker.clone(),
                };
                unsafe {
                    let _ = EnumWindows(
                        Some(rogue_window_proc),
                        LPARAM(&mut state as *mut _ as isize),
                    );
                }
                thread::sleep(Duration::from_millis(15));
            }
        });
        Self {
            hit,
            stop,
            worker: Some(worker),
        }
    }

    fn assert_no_rogue_window(self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker {
            let _ = worker.join();
        }
        assert!(
            !self.hit.load(Ordering::SeqCst),
            "主实例在首次主动打开前的业务窗口不得屏内可见——\
             装配顺序回归：silent_assemble_* 必须在 show 前先停屏，\
             否则窗口在 winit 级联默认位闪现（overlay.rs）"
        );
    }
}

fn spawn_instance(envs: &[(&str, String)], silent: bool) -> Child {
    desktop_test_guard::assert_allowed(DESKTOP_TEST_STAGE);
    // 发布验收复用同一业务链路，直接启动安装后或解压后的交付程序。
    let executable = std::env::var_os("FLOATPASTE_E2E_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_floatpaste")));
    let mut command = Command::new(executable);
    command
        .envs(envs.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if silent {
        command.arg("--silent");
    }
    command.spawn().expect("启动被测实例失败")
}

/// 二次启动进程：单实例互斥量被主实例持有 → 发唤醒信号 → 干净退出。
/// 这是「二次启动唤醒面板」的真实用户路径，不依赖键盘注入。
fn wake_via_second_launch(envs: &[(&str, String)]) {
    desktop_test_guard::assert_allowed(DESKTOP_TEST_STAGE);
    let mut second = spawn_instance(envs, false);
    let exited_cleanly = wait_until(
        Duration::from_secs(15),
        Duration::from_millis(100),
        || matches!(second.try_wait(), Ok(Some(status)) if status.success()),
    );
    if !exited_cleanly {
        let _ = second.kill();
        let _ = second.wait();
        panic!("二次启动进程应在发送唤醒信号后以退出码 0 退出");
    }
}

/// 被测实例日志里是否已出现指定文本（日志文件尚未创建时为否）。
fn instance_log_contains(app_dir: &Path, text: &str) -> bool {
    fs::read_dir(app_dir.join("logs")).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| fs::read_to_string(entry.path()).is_ok_and(|log| log.contains(text)))
    })
}

/// 失败时带到测试输出的实例日志行数
const INSTANCE_LOG_TAIL_LINES: usize = 60;

/// 被测实例日志（`floatpaste/logs` 下最近写入的文件）的末尾若干行。
fn instance_log_tail(data_root: &Path, max_lines: usize) -> Vec<String> {
    let Ok(entries) = fs::read_dir(data_root.join("floatpaste").join("logs")) else {
        return Vec::new();
    };
    let Some(latest) = entries
        .flatten()
        .filter(|entry| entry.path().is_file())
        .max_by_key(|entry| entry.metadata().and_then(|meta| meta.modified()).ok())
    else {
        return Vec::new();
    };
    let bytes = fs::read(latest.path()).unwrap_or_default();
    let log = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = log.lines().collect();
    let excess = lines.len().saturating_sub(max_lines);
    lines.drain(..excess);
    lines.into_iter().map(str::to_owned).collect()
}

#[cfg(test)]
mod instance_log_tests {
    use super::*;

    #[test]
    fn instance_log_tail_reads_last_lines_of_newest_log() {
        let dir =
            std::env::temp_dir().join(format!("floatpaste-e2e-log-tail-{}", std::process::id()));
        let logs = dir.join("floatpaste").join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(
            logs.join("floatpaste.log.2026-12-05"),
            "旧日志第 1 行\n旧日志第 2 行\n",
        )
        .unwrap();
        fs::write(logs.join("floatpaste.log"), "第 1 行\n第 2 行\n第 3 行\n").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(logs.join("floatpaste.log.2026-12-05"))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(86_400))
            .unwrap();

        assert_eq!(instance_log_tail(&dir, 2), ["第 2 行", "第 3 行"]);
        assert_eq!(instance_log_tail(&dir, 10).len(), 3);
        assert!(instance_log_tail(&dir.join("missing"), 10).is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }
}

/// 收尾守卫：无论测试成败（含断言 panic 的 unwind 路径）都让被测实例退出、
/// 尽力恢复剪贴板并清理临时目录——孤儿被测实例持有外层管道句柄会把
/// 整条测试命令挂死
struct Cleanup {
    child: Option<Child>,
    instance_id: String,
    original_clipboard: Option<ClipboardSnapshot>,
    data_root: PathBuf,
}

impl Cleanup {
    fn assert_running(&mut self, stage: &str) {
        let Some(child) = self.child.as_mut() else {
            unreachable!("守卫内子进程不应被提前取走");
        };
        let status = child.try_wait().expect("查询被测实例状态失败");
        assert!(
            status.is_none(),
            "被测实例在「{stage}」阶段前已退出: {status:?}"
        );
    }
    fn stop_instance(&mut self) {
        if let Some(mut child) = self.child.take() {
            // 优雅退出优先：被测实例若正处剪贴板打开临界区，强杀会把系统
            // 剪贴板锁死（OpenClipboard 持续 ERROR_ACCESS_DENIED，无法自愈）；
            // 超时（信号未装载或收尾卡住）才兜底强杀
            let _ = floatpaste_core::platform::windows::single_instance::signal_test_exit(
                &self.instance_id,
            );
            let exited = wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
                matches!(child.try_wait(), Ok(Some(_)))
            });
            if !exited {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        self.stop_instance();
        let clipboard_restored = self.original_clipboard.as_ref().is_none_or(|snapshot| {
            for _ in 0..5 {
                if snapshot.restore(None, None).is_ok() {
                    return true;
                }
                thread::sleep(Duration::from_millis(200));
            }
            // 恢复失败时尽力移除测试内容，不能静默成功后让日常实例采集它。
            let mut cleared = false;
            for _ in 0..5 {
                if arboard::Clipboard::new().and_then(|mut clipboard| clipboard.clear()).is_ok() {
                    cleared = true;
                    break;
                }
                thread::sleep(Duration::from_millis(200));
            }
            eprintln!("[e2e] 恢复原剪贴板失败；测试内容清空结果={cleared}。请确认剪贴板已无测试内容后再启动日常实例");
            false
        });
        // 失败展开时把实例日志尾部带到测试输出：沙盒通道设不了
        // FLOATPASTE_E2E_KEEP=1，目录删除后就没有对齐驱动与实例时序的依据
        if thread::panicking() {
            for line in instance_log_tail(&self.data_root, INSTANCE_LOG_TAIL_LINES) {
                eprintln!("[instance] {line}");
            }
        }
        // 诊断开关：FLOATPASTE_E2E_KEEP=1 时保留临时目录（实例日志在
        // floatpaste/logs），供间歇失败的事后取证；平时不留痕
        if std::env::var("FLOATPASTE_E2E_KEEP").as_deref() != Ok("1") {
            // 句柄延迟释放时删除失败不视作测试失败，留给系统临时目录自清
            let _ = fs::remove_dir_all(&self.data_root);
        } else {
            eprintln!(
                "[e2e] FLOATPASTE_E2E_KEEP=1，临时目录已保留: {}",
                self.data_root.display()
            );
        }
        // 已在 unwind 时只记录错误，避免 Drop 再次 panic 导致进程 abort。
        if !clipboard_restored && !thread::panicking() {
            panic!("E2E 未能恢复原剪贴板，不能视为验证通过");
        }
    }
}

#[test]
fn app_e2e_smoke_flow() {
    desktop_test_guard::assert_allowed(DESKTOP_TEST_STAGE);
    // APPDATA 只能隔离被测实例的直接写入，挡不住日常实例采集测试剪贴板。
    // 持有日常单实例入口到 Cleanup 完成，堵住启动前检查与测试期间启动的竞态。
    let _daily_instance_slot =
        match floatpaste_core::platform::windows::single_instance::reserve_clipboard_test_session()
            .expect("无法确认日常实例是否运行，禁止读写测试剪贴板")
        {
            Some(guard) => guard,
            None => {
                assert!(
                    std::env::var("FLOATPASTE_E2E_STRICT").as_deref() != Ok("1"),
                    "日常 FloatPaste 正在运行，禁止写入测试剪贴板以免污染个人数据库；请手动退出日常实例或使用专用 Windows 会话后重试"
                );
                eprintln!("::warning::日常 FloatPaste 正在运行，E2E 主要业务段已跳过以保护个人数据库和配置；未读写剪贴板、未启动被测实例");
                return;
            }
        };
    // 前置探测不提供根因结论；严格模式要求主要业务段实际执行。
    if clipboard_unusable_before_start() {
        assert!(
            std::env::var("FLOATPASTE_E2E_STRICT").as_deref() != Ok("1"),
            "严格模式要求实际执行主要 E2E；启动前约 1.2 秒内无法打开剪贴板。取证与恢复见 docs/testing.md 的失败排查"
        );
        eprintln!(
            "[e2e] 普通模式跳过主要业务段：启动前约 1.2 秒内无法打开剪贴板，\n\
             录入、清理与窗口工作流均未覆盖，原因尚未确定。\n\
             取证与恢复见 docs/testing.md「失败排查 / 剪贴板持续不可用时的恢复」。"
        );
        return;
    }
    eprintln!("[e2e] 主要业务段开始");

    // ── 预置：105 条未收藏 + 1 条收藏 + history_limit=100 + 记忆位置 ──
    // 定位模式取 LastPosition 并预置屏内记忆位置：Mouse/Caret 模式依赖
    // 运行环境的光标与前台窗口（E2E 会话里不稳定），本测试验证的是
    // 唤醒开关面板链路而非定位模式本身
    let stamp = format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let data_root: PathBuf = std::env::temp_dir().join(format!("floatpaste-e2e-{stamp}"));
    let app_dir = data_root.join("floatpaste");
    fs::create_dir(&data_root).unwrap();
    let instance_id = format!("e2e-{stamp}");
    let mut cleanup = Cleanup {
        child: None,
        instance_id: instance_id.clone(),
        original_clipboard: None,
        data_root: data_root.clone(),
    };
    fs::create_dir(&app_dir).unwrap();
    let db_path = app_dir.join("floatpaste.db");

    {
        let repository = SqliteRepository::new(&db_path).unwrap();
        let mut settings = UserSetting::default();
        settings.history_limit = HISTORY_LIMIT;
        settings.picker_position_mode = PickerPositionMode::LastPosition;
        // 录入断言以「复制」为驱动，采集来源进程取决于运行宿主：CI 的测试
        // 进程由终端拉起、前台即终端，默认排除表含终端——不清空会让
        // marker 撞排除被静默过滤，录入链路在 CI 上必失败
        settings.excluded_apps.clear();
        repository.save_settings(&settings).unwrap();
        repository
            .save_picker_window_state(&StoredWindowPosition {
                x: 80,
                y: 80,
                width: Some(420),
                height: Some(600),
            })
            .unwrap();

        for index in 0..BULK_ITEMS {
            let item =
                NormalizeService::normalize_text(&format!("e2e-bulk-{index:03}"), None).unwrap();
            repository.save_text_item(&item).unwrap();
            // 活动时间戳以 1ms 步进保证严格单调，溢出清理「保留最新」的
            // 语义才可断言（同毫秒并列时 SQLite 删哪些行不确定）
            thread::sleep(Duration::from_millis(1));
        }
        let favorite = NormalizeService::normalize_text("e2e-favorite-keeper", None).unwrap();
        let favorite_id = repository.save_text_item(&favorite).unwrap().id;
        repository.set_favorited(&favorite_id, true).unwrap();
    }

    // spawn 前清空剪贴板：被测实例启动即主动核对一次当前剪贴板，
    // 残留内容会作为首条录入污染计数
    let mut clipboard = arboard::Clipboard::new().unwrap();
    cleanup.original_clipboard = Some(retry_clipboard(|| ClipboardSnapshot::capture(true)));
    retry_clipboard(|| clipboard.clear());

    let envs = [
        (
            "APPDATA",
            data_root
                .to_str()
                .expect("临时目录路径应为 UTF-8")
                .to_string(),
        ),
        ("FLOATPASTE_INSTANCE_ID", instance_id.clone()),
        ("FLOATPASTE_RETENTION_FIRST_DELAY_MS", "1500".to_string()),
        ("FLOATPASTE_SKIP_AUTOSTART_SYNC", "1".to_string()),
    ];
    // 场景 6/6b 托盘、速贴收藏与删除事件的信号侧副本。
    let instance_id_for_toggle = instance_id.clone();
    let instance_id_for_signals = instance_id.clone();
    cleanup.child = Some(spawn_instance(&envs, true));
    let picker_pid = cleanup.child.as_ref().unwrap().id();
    // 监测启动装配到首次主动打开速贴；活跃会话可能合法显示悬浮气泡。
    let rogue_windows = RogueWindowGuard::start(picker_pid);

    // ── 场景 1：保留清理接线（启动 → 延迟 → 首轮溢出清理）──
    cleanup.assert_running("保留清理");
    let compressed = wait_until(Duration::from_secs(20), Duration::from_millis(300), || {
        count_active_unfavorited(&db_path) == HISTORY_LIMIT as i64
    });
    assert!(
        compressed,
        "溢出清理应把未收藏未删条目压缩到 history_limit={HISTORY_LIMIT}，实际 {}",
        count_active_unfavorited(&db_path)
    );
    assert!(
        !active_full_text_exists(&db_path, "e2e-bulk-000"),
        "最旧的溢出条目应被物理删除"
    );
    assert!(
        active_full_text_exists(&db_path, "e2e-favorite-keeper"),
        "收藏条目应豁免溢出清理"
    );

    // ── 场景 2：剪贴板文本录入（监听 → 归一化 → 入库）──
    cleanup.assert_running("文本录入");
    let marker = format!("e2e-live-{stamp}");
    retry_clipboard(|| clipboard.set_text(marker.clone()));
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(200), || {
            active_full_text_exists(&db_path, &marker)
        }),
        "复制文本后应经剪贴板监听录入；当前前台进程={:?}，剪贴板仍为测试内容={}",
        floatpaste_core::platform::windows::active_app::ActiveAppResolver::current_foreground_process_name(),
        clipboard.get_text().is_ok_and(|text| text == marker)
    );

    // 隐私标记必须拒绝整条；不能经 HTML/图片回退等分支录入。
    for (name, value, reject) in [
        ("ExcludeClipboardContentFromMonitorProcessing", 1, true),
        ("CanIncludeInClipboardHistory", 0, true),
        ("CanIncludeInClipboardHistory", 1, false),
        ("CanUploadToCloudClipboard", 0, false),
    ] {
        let marked = format!("e2e-privacy-{name}-{stamp}");
        retry_clipboard(|| write_marked_text(&marked, name, value));
        let snapshot = retry_clipboard(|| ClipboardSnapshot::capture(true));
        assert_eq!(snapshot.excluded_from_history, reject);
        // 先清空再恢复同一快照，核对恢复没有丢失禁止历史/云同步标记。
        retry_clipboard(|| clipboard.clear());
        retry_clipboard(|| snapshot.restore(None, None));
        assert_eq!(
            retry_clipboard(|| ClipboardSnapshot::capture(false)).excluded_from_history,
            reject
        );
        if reject {
            thread::sleep(Duration::from_millis(1000));
            assert!(
                !active_full_text_exists(&db_path, &marked),
                "禁止历史标记不得进入数据库"
            );
        } else {
            assert!(
                wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
                    active_full_text_exists(&db_path, &marked)
                }),
                "云同步策略不能错误地禁止本地采集"
            );
        }
    }
    // 合成会话通知只验证进程接线，不锁用户桌面，也不替代真实锁屏验收。
    signal_session_change(picker_pid, true);
    let locked_marker = format!("e2e-locked-secret-{stamp}");
    retry_clipboard(|| clipboard.set_text(locked_marker.clone()));
    thread::sleep(Duration::from_millis(500));
    assert!(!active_full_text_exists(&db_path, &locked_marker));
    signal_session_change(picker_pid, false);
    thread::sleep(Duration::from_millis(500));
    assert!(
        !active_full_text_exists(&db_path, &locked_marker),
        "解锁不得补采锁屏内容"
    );
    let unlocked_marker = format!("e2e-unlocked-{stamp}");
    retry_clipboard(|| clipboard.set_text(unlocked_marker.clone()));
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(100),
        || active_full_text_exists(&db_path, &unlocked_marker)
    ));

    // ── 场景 3：重复复制去重（bump 置顶而非新增）──
    cleanup.assert_running("去重");
    let count_before = count_active_unfavorited(&db_path);
    retry_clipboard(|| clipboard.set_text(marker.clone()));
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        count_active_unfavorited(&db_path),
        count_before,
        "重复复制相同文本应去重置顶，不得新增条目"
    );

    // 多格式采集跨进程持久化；快照/发布契约串行使用同一剪贴板隔离范围。
    let html_text = format!("e2e-html-中文😀-{stamp}");
    let html_bytes = encode_html_fragment(&format!("<p><b>{html_text}</b></p>"));
    retry_clipboard(|| write_text_formats(&html_text, Some(&html_bytes), None));
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(200), || {
            count_rows(&db_path, "SELECT count(*) FROM clip_items ci JOIN clip_text_formats f ON f.item_id = ci.id WHERE ci.full_text = ?1 AND ci.deleted_at IS NULL", Some(&html_text)) == 1
        }),
        "HTML 与纯文本应作为同一条目持久化"
    );
    let snapshot = retry_clipboard(|| ClipboardSnapshot::capture(true));
    assert_eq!(snapshot.html(), Some(html_bytes.as_slice()));
    let repository = SqliteRepository::new(&db_path).unwrap();
    let persisted = repository
        .search(SearchQuery {
            keyword: html_text.clone(),
            filters: Default::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RecentDesc,
        })
        .unwrap();
    let rich = repository
        .get_item_for_paste(&persisted.items[0].id)
        .unwrap();
    assert_eq!(rich.html_bytes, Some(html_bytes.clone()));
    let driver = CoreState::new(
        repository,
        ImageStorage::new(app_dir.clone()).unwrap(),
        UserSetting::default(),
    );
    // 复用真正上屏的发布逻辑，只验证写回、不向外部应用注入按键。
    retry_clipboard(|| publish_item(&driver, &rich, PasteMode::Original, None, Some(&snapshot)));
    assert!(
        HistoryService::ingest_text_formats(&driver, &html_text, Some(html_bytes.clone()), None)
            .unwrap()
            .is_none(),
        "发布须登记完整格式身份"
    );
    let plain_sequence = retry_clipboard(|| {
        publish_item(&driver, &rich, PasteMode::PlainText, None, Some(&snapshot))
    });
    assert!(retry_clipboard(|| { ClipboardSnapshot::capture(true) })
        .html()
        .is_none());
    assert!(
        HistoryService::ingest_text(&driver, &html_text, None)
            .unwrap()
            .is_none(),
        "发布须登记纯文本回退身份"
    );
    // 锁屏后快速解锁也不能让旧的延迟恢复重新生效。
    schedule_clipboard_restore(
        &driver,
        snapshot.clone(),
        None,
        0,
        0,
        plain_sequence,
        driver.privacy_generation(),
    )
    .unwrap();
    driver.set_session_locked(true).unwrap();
    driver.set_session_locked(false).unwrap();
    thread::sleep(Duration::from_millis(700));
    assert!(
        retry_clipboard(|| ClipboardSnapshot::capture(true))
            .html()
            .is_none(),
        "隐私代际变化应取消延迟恢复"
    );
    schedule_clipboard_restore(
        &driver,
        snapshot.clone(),
        None,
        0,
        1,
        plain_sequence,
        driver.privacy_generation(),
    )
    .unwrap();
    let newer = format!("e2e-user-new-copy-{stamp}");
    retry_clipboard(|| clipboard.set_text(newer.clone()));
    thread::sleep(Duration::from_millis(700));
    assert_eq!(
        retry_clipboard(|| clipboard.get_text()),
        newer,
        "延迟恢复不得覆盖用户的新复制"
    );
    assert!(retry_clipboard(|| snapshot.restore(None, Some(plain_sequence))).is_none());
    let sequence = retry_clipboard(|| write_text_formats(&html_text, None, None));
    assert!(retry_clipboard(|| snapshot.restore(None, Some(sequence))).is_some());
    assert_eq!(
        retry_clipboard(|| { ClipboardSnapshot::capture(true) }).html(),
        Some(html_bytes.as_slice())
    );
    let extracted_marker = format!("e2e-html-only-中文😀-{stamp}");
    let html_only = encode_html_fragment(&format!("<b>{extracted_marker}</b>"));
    retry_clipboard(|| write_text_formats("", Some(&html_only), None));
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
            active_full_text_exists(&db_path, &extracted_marker)
        }),
        "无可用系统纯文本时应从有效 HTML 片段提取文字"
    );
    let oversized_fallback = format!("e2e-html-oversized-{stamp}");
    let oversized = format!("<p>{}</p>", "x".repeat(MAX_HTML_BYTES));
    retry_clipboard(|| clipboard.set_html(oversized.as_str(), Some(oversized_fallback.as_str())));
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
            active_full_text_exists(&db_path, &oversized_fallback)
        }),
        "超限 HTML 应保留可用纯文本"
    );
    let over_limit_error = retry_clipboard(|| match ClipboardSnapshot::capture(true) {
        Err(AppError::Clipboard(message)) if message.contains("4 MiB") => Ok(message),
        Err(error) => Err(error),
        Ok(_) => panic!("恢复快照不得接受超限 HTML"),
    });
    assert!(over_limit_error.contains("取消"));
    assert_eq!(retry_clipboard(|| clipboard.get_text()), oversized_fallback);
    let paths = vec![db_path.to_string_lossy().into_owned()];
    retry_clipboard(|| write_file_paths_to_clipboard(&paths, None, None));
    // 后续发布契约复用监听录入的文件条目；必须等后台采集完成再覆盖剪贴板。
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
            count_rows(
                &db_path,
                "SELECT count(*) FROM clip_items WHERE type = 'file' AND deleted_at IS NULL",
                None,
            ) == 1
        }),
        "文件样本应经剪贴板监听录入后再验证发布"
    );
    let files_snapshot = retry_clipboard(|| ClipboardSnapshot::capture(true));
    assert_eq!(files_snapshot.files.as_ref(), Some(&paths));
    retry_clipboard(|| clipboard.set_text("文件快照恢复前"));
    assert!(retry_clipboard(|| files_snapshot.restore(None, None)).is_some());
    assert_eq!(
        retry_clipboard(|| { ClipboardSnapshot::capture(true) })
            .files
            .as_ref(),
        Some(&paths)
    );

    // 文件条目的路径/文件名文本形态：均逐行（CRLF）作为文本发布，
    // 并登记自写抑制身份（发布内容不得再入库）
    let file_items = driver
        .repository
        .search(SearchQuery {
            keyword: String::new(),
            filters: SearchFilters {
                clip_type: Some(ClipType::File),
                ..Default::default()
            },
            offset: 0,
            limit: 10,
            sort: SearchSort::RecentDesc,
        })
        .unwrap();
    let file_detail = driver
        .repository
        .get_item_for_paste(&file_items.items[0].id)
        .unwrap();
    retry_clipboard(|| publish_item(&driver, &file_detail, PasteMode::PathText, None, None));
    assert_eq!(
        retry_clipboard(|| clipboard.get_text()),
        paths.join("\r\n"),
        "完整路径形态应逐行发布路径"
    );
    retry_clipboard(|| publish_item(&driver, &file_detail, PasteMode::FileNameText, None, None));
    let expected_names: Vec<String> = paths
        .iter()
        .map(|path| {
            std::path::Path::new(path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone())
        })
        .collect();
    assert_eq!(
        retry_clipboard(|| clipboard.get_text()),
        expected_names.join("\r\n"),
        "文件名形态应逐行只发布文件名"
    );
    assert!(
        HistoryService::ingest_text(&driver, &expected_names.join("\r\n"), None)
            .unwrap()
            .is_none(),
        "文件名发布须登记自写抑制身份"
    );
    // 文本文件通过真实 CF_HDROP 发布，原文不因扩展名转换；沿用同一串行剪贴板隔离。
    let mut attachment_detail = rich.clone();
    attachment_detail.full_text = "中文 😀\r\n    缩进  \n```py\nprint(1)\n```".into();
    for (name, expected) in [
        ("附件", "附件.txt"),
        ("笔记.md", "笔记.md"),
        ("示例.py", "示例.py"),
    ] {
        retry_clipboard(|| {
            floatpaste_core::services::paste_support::publish_text_file_if_current(
                &driver,
                &attachment_detail,
                &floatpaste_core::services::text_file_storage::TextFileDestination::Temporary(
                    name.into(),
                ),
                None,
                Some(&files_snapshot),
                driver.privacy_generation(),
            )
        });
        let snapshot = retry_clipboard(|| ClipboardSnapshot::capture(true));
        let files = snapshot.files.clone().unwrap();
        assert_eq!(files.len(), 1);
        let path = std::path::Path::new(&files[0]);
        assert_eq!(path.file_name().unwrap(), expected);
        assert_eq!(
            std::fs::read(path).unwrap(),
            attachment_detail.full_text.as_bytes()
        );
        assert!(
            snapshot.html().is_none(),
            "富文本生成文件时只保存纯文本正文"
        );
        assert!(
            HistoryService::ingest_files(
                &driver,
                files,
                0,
                Some(attachment_detail.full_text.len() as i64),
                None
            )
            .unwrap()
            .is_none(),
            "生成附件发布须登记自写抑制"
        );
    }
    let old_generation = driver.privacy_generation();
    // 非法属主使发布失败：撤销新附件，并保留原剪贴板供重试。
    let before_failure = retry_clipboard(|| ClipboardSnapshot::capture(true));
    let cache = app_dir.join("text-files");
    let cached_count = std::fs::read_dir(&cache).unwrap().count();
    assert!(
        floatpaste_core::services::paste_support::publish_text_file_if_current(
            &driver,
            &attachment_detail,
            &floatpaste_core::services::text_file_storage::TextFileDestination::Temporary(
                "失败重试.txt".into()
            ),
            Some(-1),
            Some(&before_failure),
            old_generation,
        )
        .is_err()
    );
    assert_eq!(std::fs::read_dir(cache).unwrap().count(), cached_count);
    assert_eq!(
        retry_clipboard(|| ClipboardSnapshot::capture(true)).files,
        before_failure.files,
        "发布失败不得破坏原剪贴板"
    );
    use floatpaste_core::services::text_file_storage::{save_selected_file, TextFileDestination};
    let selected_path = app_dir.join("用户选择的附件.md");
    save_selected_file(&selected_path, &attachment_detail.full_text, false).unwrap();
    let selected = TextFileDestination::Selected(selected_path.clone());
    let publish_selected = |owner| {
        floatpaste_core::services::paste_support::publish_text_file_if_current(
            &driver,
            &attachment_detail,
            &selected,
            owner,
            Some(&before_failure),
            old_generation,
        )
    };
    assert!(publish_selected(Some(-1)).is_err());
    assert_eq!(
        std::fs::read_to_string(&selected_path).unwrap(),
        attachment_detail.full_text
    );
    retry_clipboard(|| publish_selected(None));
    assert_eq!(
        retry_clipboard(|| ClipboardSnapshot::capture(true))
            .files
            .unwrap(),
        [selected_path.to_string_lossy().into_owned()]
    );
    driver.set_session_locked(true).unwrap();
    driver.set_session_locked(false).unwrap();
    assert!(matches!(
        floatpaste_core::services::paste_support::publish_text_file_if_current(
            &driver,
            &attachment_detail,
            &floatpaste_core::services::text_file_storage::TextFileDestination::Temporary(
                "过期.txt".into()
            ),
            None,
            None,
            old_generation,
        ),
        Err(floatpaste_core::domain::error::AppError::OperationCancelled)
    ));
    retry_clipboard(|| files_snapshot.restore(None, None));
    drop(driver);

    // ── 场景 4：图片录入（CF 读取 → 解码 → 落盘 images/）──
    cleanup.assert_running("图片录入");
    let mut pixels = Vec::with_capacity(8 * 8 * 4);
    for _ in 0..8 * 8 {
        pixels.extend_from_slice(&[255, 0, 0, 255]);
    }
    retry_clipboard(|| {
        clipboard.set_image(arboard::ImageData {
            width: 8,
            height: 8,
            bytes: std::borrow::Cow::Owned(pixels.clone()),
        })
    });
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(200), || {
            count_rows(
                &db_path,
                "SELECT COUNT(*) FROM clip_items WHERE deleted_at IS NULL AND type = 'image'",
                None,
            ) > 0
        }),
        "复制图片后应录入图片条目"
    );
    let images_written = wait_until(Duration::from_secs(5), Duration::from_millis(200), || {
        fs::read_dir(app_dir.join("images"))
            .map(|entries| entries.filter_map(Result::ok).count() > 0)
            .unwrap_or(false)
    });
    assert!(images_written, "图片条目应把文件写入 images/ 存储");

    let image_snapshot = retry_clipboard(|| ClipboardSnapshot::capture(true));
    let image = image_snapshot.image().expect("图片快照应可解码");
    retry_clipboard(|| {
        floatpaste_core::platform::windows::image_clipboard::write_image_to_clipboard(
            None,
            &image,
            Some(&image_snapshot),
        )
    });
    let restored_image = retry_clipboard(|| ClipboardSnapshot::capture(true))
        .image()
        .unwrap();
    assert_eq!(
        restored_image.rgba, image.rgba,
        "PNG/DIB 共用发布器应保留像素"
    );

    // 图片文件形态：保存的 PNG 以文件列表（CF_HDROP）发布，目标应用按
    // 文件附件接收；发布的文件必须真实存在
    let image_driver = CoreState::new(
        SqliteRepository::new(&db_path).unwrap(),
        ImageStorage::new(app_dir.clone()).unwrap(),
        UserSetting::default(),
    );
    let image_items = image_driver
        .repository
        .search(SearchQuery {
            keyword: String::new(),
            filters: SearchFilters {
                clip_type: Some(ClipType::Image),
                ..Default::default()
            },
            offset: 0,
            limit: 10,
            sort: SearchSort::RecentDesc,
        })
        .unwrap();
    let image_detail = image_driver
        .repository
        .get_item_for_paste(&image_items.items[0].id)
        .unwrap();
    let mut bmp = Vec::new();
    {
        use image::{codecs::bmp::BmpEncoder, ExtendedColorType, ImageEncoder};
        let rgb: Vec<u8> = image
            .rgba
            .chunks_exact(4)
            .flat_map(|pixel| pixel[..3].iter().copied())
            .collect();
        BmpEncoder::new(&mut bmp)
            .write_image(
                &rgb,
                image.width as u32,
                image.height as u32,
                ExtendedColorType::Rgb8,
            )
            .unwrap();
    }
    const CF_DIB: u32 = 8;
    let formats = [(CF_DIB, bmp.split_off(14))];
    retry_clipboard(|| write_test_formats(&formats));
    let dib_snapshot = retry_clipboard(|| ClipboardSnapshot::capture(true));
    let original_dib = dib_snapshot.image().expect("24 位 DIB 夹具应可读");
    assert!(original_dib.png_bytes.is_none());
    assert_eq!(original_dib.rgba, image.rgba, "DIB 夹具应保持像素");
    let image_file_sequence = retry_clipboard(|| {
        publish_item(
            &image_driver,
            &image_detail,
            PasteMode::ImageFile,
            None,
            None,
        )
    });
    let image_file_snapshot = retry_clipboard(|| ClipboardSnapshot::capture(true));
    let published_image_files = image_file_snapshot
        .files
        .expect("图片文件形态应以 CF_HDROP 文件列表发布");
    assert_eq!(published_image_files.len(), 1, "应只发布该图片的保存文件");
    assert!(
        published_image_files[0].to_lowercase().ends_with(".png"),
        "发布引用的应是保存的 PNG：{}",
        published_image_files[0]
    );
    assert!(
        std::path::Path::new(&published_image_files[0]).is_file(),
        "发布引用的图片文件必须存在"
    );
    assert_eq!(
        image_file_snapshot.sequence, image_file_sequence,
        "捕获附件快照时剪贴板版本应仍有效"
    );
    // 和应用一样使用 UI 线程持有的窗口，延迟恢复线程退出时属主仍存活。
    let restore_owner = ClipboardTestOwner::new().unwrap();
    schedule_clipboard_restore(
        &image_driver,
        dib_snapshot,
        Some(restore_owner.0 .0 as isize),
        0,
        2,
        image_file_sequence,
        image_driver.privacy_generation(),
    )
    .unwrap();
    assert!(
        wait_until(Duration::from_secs(3), Duration::from_millis(30), || {
            pump_window_messages(restore_owner.0);
            floatpaste_core::platform::windows::clipboard_formats::clipboard_sequence()
                != image_file_sequence
        }),
        "定时恢复应发布新版本"
    );
    let restored = retry_clipboard(|| ClipboardSnapshot::capture(true))
        .image()
        .expect("应恢复原始 DIB");
    assert!(restored.png_bytes.is_none());
    assert_eq!(restored.rgba, original_dib.rgba, "应恢复原始像素");
    assert!(
        image_driver
            .self_write_guard()
            .is_suppressed(&image_detail.hash)
            .unwrap(),
        "恢复 DIB 应沿用图片入库的像素身份抑制回录"
    );
    drop(restore_owner);
    drop(image_driver);

    // ── 场景 5：二次启动经唤醒事件开关速贴面板（屏内 ↔ 停屏）──
    cleanup.assert_running("唤醒面板");
    rogue_windows.assert_no_rogue_window();
    wake_via_second_launch(&envs);
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(150), || {
            picker_onscreen(picker_pid)
        }),
        "唤醒事件后速贴面板应落位屏内"
    );
    // 坐标与 WS_VISIBLE 不能证明用户看得到面板：后台冷启动时必须持续
    // 位于置顶带，不能只在 SetWindowPos 后短暂带位、随样式重排落回底部。
    let mut topmost_samples = 0;
    assert!(
        wait_until(Duration::from_secs(3), Duration::from_millis(50), || {
            let topmost = onscreen_window(PICKER_TITLE, picker_pid).is_some_and(|(hwnd, _)| {
                floatpaste_core::platform::windows::window_control::is_topmost(hwnd)
            });
            topmost_samples = if topmost { topmost_samples + 1 } else { 0 };
            topmost_samples >= 6
        }),
        "未打开设置的冷启动速贴应持续置顶，不能只有屏内几何而被其他窗口遮挡"
    );
    wake_via_second_launch(&envs);
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(150), || {
            !picker_onscreen(picker_pid)
        }),
        "再次唤醒应切换关闭面板（平移回屏外停屏位）"
    );

    // ── 场景 6：托盘切换监听（暂停即停录；去抖窗口内恢复一次即生效）──
    // 回归：旧壳移植的去抖闸门曾把暂停后 1.5 秒内的恢复当重复事件吞掉
    // （「要点两次才恢复」）。模态菜单点击无法可靠自动化，经命名事件走
    // 与托盘菜单选择完全相同的 toggle 路径（翻转落库 + 运行时联动）
    cleanup.assert_running("切换监听");
    let toggle_monitoring = move || {
        assert!(
            floatpaste_core::platform::windows::single_instance::signal_test_toggle_monitoring(
                &instance_id_for_toggle
            ),
            "发送切换监听事件失败（被测实例未装载钩子）"
        );
    };
    // 暂停 → 确认落库：确认即代表上一次切换已受理，此后立刻恢复，
    // 间隔压在旧去抖窗口（1.5s）内才能回归「第二次被吞」
    toggle_monitoring();
    assert!(
        wait_until(Duration::from_secs(5), Duration::from_millis(50), || {
            monitoring_paused(&db_path)
        }),
        "托盘切换后 pause_monitoring 应翻转为 true 并落库"
    );
    toggle_monitoring();
    assert!(
        wait_until(Duration::from_secs(5), Duration::from_millis(50), || {
            !monitoring_paused(&db_path)
        }),
        "暂停后立即（旧去抖窗口 1.5s 内）再次切换应恢复监听，不得被吞"
    );
    // 行为验证：暂停期间复制不入库、恢复后复制恢复录入（监听停启是
    // 处理时读设置即时判断，无需等待异步启停）
    toggle_monitoring();
    assert!(
        wait_until(Duration::from_secs(5), Duration::from_millis(50), || {
            monitoring_paused(&db_path)
        }),
        "再次暂停应翻转落库"
    );
    let paused_marker = format!("e2e-paused-{stamp}");
    retry_clipboard(|| clipboard.set_text(paused_marker.clone()));
    thread::sleep(Duration::from_secs(2));
    assert!(
        !active_full_text_exists(&db_path, &paused_marker),
        "暂停监听期间复制的内容不应录入"
    );
    toggle_monitoring();
    assert!(
        wait_until(Duration::from_secs(5), Duration::from_millis(50), || {
            !monitoring_paused(&db_path)
        }),
        "恢复监听应翻转落库"
    );
    let resumed_marker = format!("e2e-resumed-{stamp}");
    retry_clipboard(|| clipboard.set_text(resumed_marker.clone()));
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(200), || {
            active_full_text_exists(&db_path, &resumed_marker)
        }),
        "恢复监听后复制的内容应重新录入"
    );

    // ── 场景 6b：速贴收藏切换（选中行 = 列表首行 = 最新条目）──
    // 收藏是键盘/点击路径，经命名事件触发 toggle_favorite（与会话键处理后
    // 的终点相同）。开面板即选中 0（refresh_list_reset），列表按活动时间
    // 排序，选中条目即 resumed_marker
    cleanup.assert_running("收藏切换");
    wake_via_second_launch(&envs);
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(150), || {
            picker_onscreen(picker_pid)
        }),
        "收藏场景前置：唤醒事件后速贴面板应落位屏内"
    );
    let assert_favorited = |text: &str, expected: bool, stage: &str| {
        assert!(
            wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
                count_rows(
                    &db_path,
                    "SELECT is_favorited FROM clip_items WHERE deleted_at IS NULL AND full_text = ?1",
                    Some(text),
                ) == i64::from(expected)
            }),
            "{stage}: 条目「{text}」的收藏态应为 {expected}"
        );
    };
    assert!(
        floatpaste_core::platform::windows::single_instance::signal_test_picker_favorite(
            &instance_id_for_signals
        ),
        "发送速贴收藏信号失败（被测实例未装载钩子）"
    );
    assert_favorited(&resumed_marker, true, "首次收藏");
    thread::sleep(Duration::from_millis(400));
    assert!(
        floatpaste_core::platform::windows::single_instance::signal_test_picker_favorite(
            &instance_id_for_signals
        ),
        "发送速贴取消收藏信号失败"
    );
    assert_favorited(&resumed_marker, false, "再次取消");

    // 同一速贴会话内两段式删除：第一击保留条目，第二击软删且面板继续显示。
    assert!(
        floatpaste_core::platform::windows::single_instance::signal_test_picker_delete(
            &instance_id_for_signals
        )
    );
    thread::sleep(Duration::from_millis(400));
    assert_eq!(
        count_rows(
            &db_path,
            "SELECT COUNT(*) FROM clip_items WHERE deleted_at IS NULL AND full_text = ?1",
            Some(&resumed_marker)
        ),
        1,
        "首次速贴删除只进入待确认"
    );
    assert!(
        floatpaste_core::platform::windows::single_instance::signal_test_picker_delete(
            &instance_id_for_signals
        )
    );
    assert!(
        wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
            count_rows(
                &db_path,
                "SELECT COUNT(*) FROM clip_items WHERE deleted_at IS NOT NULL AND full_text = ?1",
                Some(&resumed_marker),
            ) == 1
        }),
        "再次确认后应软删除条目"
    );
    assert!(picker_onscreen(picker_pid), "删除后速贴应保持打开");
    wake_via_second_launch(&envs);
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(150), || {
            !picker_onscreen(picker_pid)
        }),
        "收藏场景收尾：应关闭面板（平移回屏外停屏位）"
    );

    let sandbox =
        std::env::var("USERNAME").is_ok_and(|name| name.eq_ignore_ascii_case("WDAGUtilityAccount"));
    if sandbox {
        // 释放主实例注册的全局热键，交给下面使用小数据集的独立实例。
        cleanup.stop_instance();
    }

    // ── 场景 7：搜索窗顶边锚定（独立实例；落地收缩不移动上边沿）──
    // 回归：开窗首落重居中标记曾因 changed 值相等哑火而悬置，泄漏到后续
    // 高度变化时触发「以新尺寸重居中」，表现为筛选后高度变低、窗口跳回
    // 屏幕中心、顶边下移。矮数据集让「起步满高 → 落地收缩」必然发生，
    // 断言收缩后上边沿仍停在开窗居中基准上（顶边锚定）。独立实例隔离
    // 数据与信号，不与主场景链互扰
    {
        let search_stamp = format!("e2e-search-{stamp}");
        let search_root: PathBuf =
            std::env::temp_dir().join(format!("floatpaste-e2e-search-{stamp}"));
        let search_app_dir = search_root.join("floatpaste");
        fs::create_dir(&search_root).unwrap();
        let mut search_cleanup = Cleanup {
            child: None,
            instance_id: search_stamp.clone(),
            original_clipboard: None,
            data_root: search_root.clone(),
        };
        fs::create_dir(&search_app_dir).unwrap();
        {
            let repository = SqliteRepository::new(&search_app_dir.join("floatpaste.db")).unwrap();
            for index in 0..3 {
                let item =
                    NormalizeService::normalize_text(&format!("e2e-search-row-{index}"), None)
                        .unwrap();
                repository.save_text_item(&item).unwrap();
                // 活动时间戳 1ms 步进保证排序确定：场景 9 的删除按选中 0
                // （列表首行）定位目标，同毫秒并列时首行不确定
                thread::sleep(Duration::from_millis(1));
            }
        }
        let search_envs = [
            (
                "APPDATA",
                search_root
                    .to_str()
                    .expect("临时目录路径应为 UTF-8")
                    .to_string(),
            ),
            ("FLOATPASTE_INSTANCE_ID", search_stamp.clone()),
            ("FLOATPASTE_SKIP_AUTOSTART_SYNC", "1".to_string()),
        ];
        search_cleanup.child = Some(spawn_instance(&search_envs, true));
        let search_pid = search_cleanup.child.as_ref().unwrap().id();

        // 场景 8 前置：目标窗口持前台后再开窗，被测实例捕获的会话目标即它。
        // 无人值守会话拿不到前台（前台锁定策略）时场景 8 整段跳过
        let focus_target = FocusTargetGuard::acquire();
        if focus_target.is_none() {
            if std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true") {
                println!(
                    "::warning::当前 runner 无交互前台；焦点还原未覆盖，其他 E2E 场景继续执行"
                );
            }
            eprintln!(
                "[e2e] 3 秒内未取得前台目标窗口（无人值守会话前台锁定策略），\n\
                 跳过 Esc 关闭焦点还原断言段；几何断言不受影响"
            );
        }

        // 打开搜索窗：钩子在装配段装载，早于装载的信号打不开事件，轮询重试
        search_cleanup.assert_running("打开搜索窗");
        assert!(
            wait_until(Duration::from_secs(15), Duration::from_millis(200), || {
                floatpaste_core::platform::windows::single_instance::signal_test_open_search(
                    &search_stamp,
                )
            }),
            "打开搜索信号应送达被测实例（钩子装载后必然成功）"
        );

        // 屏内落位（首开无历史基线：起步高度=满高，按光标所在工作区居中）
        assert!(
            wait_until(Duration::from_secs(10), Duration::from_millis(150), || {
                onscreen_search_window(search_pid).is_some()
            }),
            "搜索窗应落位屏内"
        );
        let (hwnd, _) = onscreen_search_window(search_pid).unwrap();
        let full_height = search_window_full_height(hwnd);
        let baseline_top = expected_search_top_at_full_height(full_height);

        // 落地收缩到 3 行：起步满高 620 逻辑，落地整档更矮（阈值 550 逻辑）
        assert!(
            wait_until(Duration::from_secs(10), Duration::from_millis(150), || {
                onscreen_search_window(search_pid)
                    .map(|(_, rect)| (rect.bottom - rect.top) < full_height * 550 / 620)
                    .unwrap_or(false)
            }),
            "矮数据集落地后搜索窗高度应收缩到满高以下"
        );
        let (_, shrunk) = onscreen_search_window(search_pid).unwrap();
        assert_eq!(
            shrunk.top, baseline_top,
            "落地收缩不得移动上边沿（顶边锚定，保持开窗居中基准）"
        );

        // ── 场景 8：搜索窗 Esc 关闭还原会话目标前台 ──
        // 回归：Esc 关闭曾被归入「失焦自关」一档不还原前台——失焦自关的
        // 前提（用户点击处已持有前台）对键盘路径不成立，Esc 时前台在搜索
        // 窗自己手上，停屏后键盘焦点须显式还给会话目标。
        // 测试路径无 RegisterHotKey 的前台锁豁免（热键路径用户按键即显式
        // 输入事件，命名事件没有），被测实例打开搜索后拿不到前台是预期——
        // 由测试进程把前台交给搜索窗（跨进程 AttachThreadInput 手法），
        // 才能区分「显式还原给目标」与「停屏后前台自然流转」
        if let Some(target) = &focus_target {
            let search_hwnd = hwnd;
            let handed =
                floatpaste_core::platform::windows::active_app::ActiveAppResolver::force_foreground_window(
                    search_hwnd,
                );
            assert!(
                handed
                    && wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
                        pump_window_messages(HWND(search_hwnd as *mut _));
                        (unsafe { GetForegroundWindow().0 as isize }) == search_hwnd
                    }),
                "测试进程应能把前台交给搜索窗（Esc 还原的前置态）"
            );
            assert!(
                floatpaste_core::platform::windows::single_instance::signal_test_search_escape(
                    &search_stamp,
                ),
                "发送搜索 Esc 信号失败（被测实例未装载钩子）"
            );
            assert!(
                wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
                    onscreen_search_window(search_pid).is_none()
                }),
                "Esc 后搜索窗应停屏（平移回屏外）"
            );
            assert!(
                wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
                    target.has_foreground()
                }),
                "Esc 关闭后前台应还原给会话目标窗口"
            );
            eprintln!("[e2e] 焦点还原段通过（命名事件驱动，未覆盖真实按键分发）");
        } else {
            assert!(
                floatpaste_core::platform::windows::single_instance::signal_test_search_escape(
                    &search_stamp,
                ),
                "发送搜索 Esc 信号失败（被测实例未装载钩子）"
            );
            assert!(
                wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
                    onscreen_search_window(search_pid).is_none()
                }),
                "Esc 后搜索窗应停屏（平移回屏外）"
            );
        }

        if sandbox {
            verify_keyboard_paste(
                focus_target.as_ref().expect("沙盒上屏验收需要目标编辑窗口"),
                search_pid,
                &search_app_dir,
                &search_stamp,
            );
        } else {
            eprintln!("[e2e] 跳过系统按键上屏段，该段由 Windows Sandbox 执行");
        }

        // ── 场景 9：搜索窗两段式删除（选中行 = 列表首行 = 最新条目）──
        // 首次触发进入待确认态（库无变化），3 秒内再次触发同一目标才真删。
        // 删除目标=选中 0=列表首行=库中活动时间最新的未删条目（与列表排序
        // 同源；预置数据之外还可能有启动核对录入的剪贴板残留，故动态读取
        // 而非假设为最后一条预置数据）
        let delete_marker: String = {
            let connection = rusqlite::Connection::open_with_flags(
                search_app_dir.join("floatpaste.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            connection.busy_timeout(Duration::from_secs(5)).unwrap();
            connection
                .query_row(
                    "SELECT full_text FROM clip_items WHERE deleted_at IS NULL \
                     ORDER BY COALESCE(last_used_at, created_at) DESC, created_at DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .expect("删除场景前置：库中应有未删条目")
        };
        let delete_soft_count = || {
            count_rows(
                search_app_dir.join("floatpaste.db").as_path(),
                "SELECT COUNT(*) FROM clip_items WHERE full_text = ?1 AND deleted_at IS NOT NULL",
                Some(&delete_marker),
            )
        };
        assert!(
            floatpaste_core::platform::windows::single_instance::signal_test_open_search(
                &search_stamp,
            ),
            "删除场景前置：打开搜索信号应送达"
        );
        assert!(
            wait_until(Duration::from_secs(10), Duration::from_millis(150), || {
                onscreen_search_window(search_pid).is_some()
            }),
            "删除场景前置：搜索窗应落位屏内"
        );
        // 等列表数据落地再发删除：落位先于异步加载（fetch_next），选中行
        // 此时读不到条目会静默返回；高度收缩完成 = 数据已入库渲染
        let full = search_window_full_height(hwnd);
        assert!(
            wait_until(Duration::from_secs(10), Duration::from_millis(150), || {
                onscreen_search_window(search_pid)
                    .map(|(_, rect)| (rect.bottom - rect.top) < full * 550 / 620)
                    .unwrap_or(false)
            }),
            "删除场景前置：搜索窗应收缩到结果高度（数据落地）"
        );
        assert!(
            floatpaste_core::platform::windows::single_instance::signal_test_search_delete(
                &search_stamp,
            ),
            "发送搜索删除信号失败（被测实例未装载钩子）"
        );
        thread::sleep(Duration::from_millis(300));
        assert_eq!(delete_soft_count(), 0, "首次删除只进入待确认态，不得软删");
        // 待确认窗口 3 秒，间隔 300ms 的第二次触发必落在窗口内
        assert!(
            floatpaste_core::platform::windows::single_instance::signal_test_search_delete(
                &search_stamp,
            ),
            "发送搜索确认删除信号失败"
        );
        assert!(
            wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
                delete_soft_count() > 0
            }),
            "待确认窗口内的第二次触发应软删条目"
        );
    }

    if sandbox {
        verify_mouse_paste(&stamp, PasteTrigger::Click, false);
        verify_mouse_paste(&stamp, PasteTrigger::DoubleClick, false);
        verify_mouse_paste(&stamp, PasteTrigger::Click, true);
    } else {
        eprintln!("[e2e] 跳过系统鼠标上屏段，该段由 Windows Sandbox 执行");
    }

    // ── 场景 10：运行产物清理（确认 → 实例退出 → 辅助进程删除 → 重启
    //    全新初始化）──独立实例隔离数据与信号。覆盖每类产物：数据库与
    //    旁车（实例自然产生）、日志、预置的图片与文本附件、旧版本数据
    //    目录；junction 指向外部验证不跟随重解析点。回退日志目录是全局
    //    共享位置，仅在不存在时构造并断言，避免触碰宿主已有回退日志
    {
        let cleanup_stamp = format!("e2e-cleanup-{stamp}");
        let cleanup_root: PathBuf =
            std::env::temp_dir().join(format!("floatpaste-e2e-cleanup-{stamp}"));
        let cleanup_app_dir = cleanup_root.join("floatpaste");
        let cleanup_legacy_dir = cleanup_root.join("com.floatpaste");
        fs::create_dir(&cleanup_root).unwrap();
        let mut cleanup_guard = Cleanup {
            child: None,
            instance_id: cleanup_stamp.clone(),
            original_clipboard: None,
            data_root: cleanup_root.clone(),
        };
        fs::create_dir(&cleanup_app_dir).unwrap();
        fs::create_dir(&cleanup_legacy_dir).unwrap();
        fs::write(cleanup_legacy_dir.join("floatpaste.db"), "旧版数据").unwrap();
        fs::create_dir_all(cleanup_app_dir.join("images")).unwrap();
        fs::write(cleanup_app_dir.join("images/e2e.png"), "png").unwrap();
        let attachment_dir =
            cleanup_app_dir.join("text-files/11111111-2222-3333-4444-555555555555");
        fs::create_dir_all(&attachment_dir).unwrap();
        fs::write(attachment_dir.join("文本.txt"), "附件").unwrap();
        let outside = cleanup_root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("用户文件.txt"), "保留").unwrap();
        let junction = cleanup_app_dir.join("images-link");
        let junction_ready = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        assert!(
            junction_ready,
            "mklink /J 应可用（junction 不需要特权，失败说明环境异常）"
        );

        let fallback_root = std::env::temp_dir().join("FloatPaste");
        let fallback_preexisting = fallback_root.is_dir();
        if !fallback_preexisting {
            fs::create_dir_all(&fallback_root).unwrap();
        }

        let cleanup_db_path = cleanup_app_dir.join("floatpaste.db");
        let cleanup_envs = [
            (
                "APPDATA",
                cleanup_root
                    .to_str()
                    .expect("临时目录路径应为 UTF-8")
                    .to_string(),
            ),
            ("FLOATPASTE_INSTANCE_ID", cleanup_stamp.clone()),
            ("FLOATPASTE_SKIP_AUTOSTART_SYNC", "1".to_string()),
            ("RUST_LOG", "floatpaste=info".to_string()),
        ];
        cleanup_guard.child = Some(spawn_instance(&cleanup_envs, true));
        let cleanup_pid = cleanup_guard.child.as_ref().unwrap().id();
        cleanup_guard.assert_running("运行产物清理");
        assert!(
            wait_until(Duration::from_secs(20), Duration::from_millis(300), || {
                count_rows_if_exists(&cleanup_db_path, "SELECT COUNT(*) FROM clip_items", None) > 0
            }),
            "清理场景前置：实例应完成全新初始化（欢迎条目落库）"
        );
        assert!(
            cleanup_app_dir.join("logs").is_dir(),
            "清理场景前置：实例应已创建日志目录（产物之一）"
        );

        // 独有 marker 直写入旧库（WAL 并发写，实例短事务 busy_timeout 兜底）：
        // 清理删除旧库后该条目不应出现在重启实例的新库中，区分新旧数据库
        let cleanup_marker = format!("e2e-cleanup-marker-{stamp}");
        {
            let repository = SqliteRepository::new(&cleanup_db_path).unwrap();
            let item = NormalizeService::normalize_text(&cleanup_marker, None).unwrap();
            repository.save_text_item(&item).unwrap();
        }

        // 欢迎条目入库早于命名事件注册。仅在发送失败时重试。
        assert!(
            wait_until(Duration::from_secs(15), Duration::from_millis(200), || {
                floatpaste_core::platform::windows::single_instance::signal_test_cleanup_products(
                    &cleanup_stamp,
                )
            }),
            "清理信号应送达被测实例"
        );
        let child = cleanup_guard.child.as_mut().unwrap();
        assert!(
            wait_until(Duration::from_secs(30), Duration::from_millis(200), || {
                matches!(child.try_wait(), Ok(Some(_)))
            }),
            "清理确认后被测实例应退出"
        );

        // 辅助进程删除产物目录；junction 只移除自身，外部内容保留。
        // 重启实例的初始化会立刻重建数据目录（logs 与全新库），「整目录
        // 不存在」的窗口小于轮询间隔，不能直接断言；改用重启不会重建的
        // 产物（附件目录、预置图片文件）证明删除确实发生，库内容新旧由
        // 独有 marker 区分（下方断言）。删除发生在报告写出之前，把断言
        // 包进轮询以避开与实例退出的相位竞速
        assert!(
            wait_until(Duration::from_secs(30), Duration::from_millis(200), || {
                !cleanup_app_dir.join("text-files").exists()
                    && !cleanup_app_dir.join("images/e2e.png").exists()
            }),
            "生成的附件目录与预置应用图片应被删除（重启实例不会重建）"
        );
        assert!(
            !cleanup_legacy_dir.exists(),
            "旧版本数据目录应被删除（避免下次启动重新迁入）"
        );
        if !fallback_preexisting {
            assert!(!fallback_root.exists(), "日志回退目录应被删除");
        }
        assert_eq!(
            fs::read_to_string(outside.join("用户文件.txt")).unwrap(),
            "保留",
            "重解析点目标内容不得被清理跟随删除"
        );

        // 报告可能在一次轮询间隔内写出并被重启实例读完。新日志中仅在
        // 成功解析报告后写出对应记录，读取日志可证明报告确实写出并被消费。
        assert!(
            wait_until(Duration::from_secs(30), Duration::from_millis(200), || {
                fs::read_dir(cleanup_app_dir.join("logs")).is_ok_and(|entries| {
                    entries.flatten().any(|entry| {
                        fs::read_to_string(entry.path())
                            .is_ok_and(|log| log.contains("运行产物清理报告"))
                    })
                })
            }),
            "重启实例应成功读取辅助进程写出的清理报告"
        );
        let report_prefix = format!("floatpaste-cleanup-report-{cleanup_pid}-");
        assert!(
            wait_until(Duration::from_secs(30), Duration::from_millis(200), || {
                !fs::read_dir(std::env::temp_dir())
                    .expect("读取清理报告目录失败")
                    .map(|entry| entry.expect("枚举清理报告文件失败"))
                    .any(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with(&report_prefix)
                    })
            }),
            "重启实例应读取并删除清理报告"
        );
        let new_db = cleanup_app_dir.join("floatpaste.db");
        assert!(
            wait_until(Duration::from_secs(30), Duration::from_millis(300), || {
                count_rows_if_exists(&new_db, "SELECT COUNT(*) FROM clip_items", None) > 0
            }),
            "重启实例应按全新状态初始化（欢迎条目落库）"
        );
        assert!(
            !active_full_text_exists(&new_db, &cleanup_marker),
            "重启后的新库不得包含旧库条目（marker 应随旧库删除）"
        );
        eprintln!("[e2e] 运行产物清理段通过（真实退出与辅助进程删除，未覆盖确认框点击交互）");
    }

    for entry in fs::read_dir(app_dir.join("logs")).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let log = fs::read_to_string(path).unwrap();
            assert!(
                !log.contains(&locked_marker),
                "默认日志不得记录锁屏时的剪贴正文"
            );
            assert!(!log.contains(&html_text), "默认日志不得记录富文本正文");
        }
    }
    eprintln!("[e2e] 主要业务段通过；焦点段结果见上方独立报告");
    // 收尾（终止被测实例、恢复剪贴板、清理临时目录）由 Cleanup 守卫统一执行
}
