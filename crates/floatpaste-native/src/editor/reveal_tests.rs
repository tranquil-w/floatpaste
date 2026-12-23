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
        let hit = unsafe { SendMessageW(HWND(hwnd as *mut _), WM_NCHITTEST, None, Some(point)) };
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
