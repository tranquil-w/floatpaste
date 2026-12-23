use super::*;
use floatpaste_core::{
    domain::settings::StoredWindowPosition, repository::sqlite_repository::SqliteRepository,
    services::image_storage::ImageStorage, services::normalize_service::NormalizeService,
};
use std::{path::Path, time::Duration};

fn pump(ms: u64) {
    slint::Timer::single_shot(Duration::from_millis(ms), || {
        slint::quit_event_loop().unwrap();
    });
    slint::run_event_loop_until_quit().unwrap();
}

fn wait_for_reveal(hwnd: isize, expected: ScreenPoint) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if win32_ext::physical_rect(hwnd)
            .is_some_and(|r| (r.left, r.top) == (expected.x, expected.y))
        {
            return;
        }
        // 暖帧繁忙时准备超时和显示延迟会在不同轮事件循环调度。
        // 正向显屏断言等实际几何，提前显示/取消断言仍按原时序检查。
        pump(16);
    }
}

pub(crate) fn run() {
    let dir = std::env::temp_dir().join(format!("floatpaste-reveal-{}", std::process::id()));
    let _cleanup = TempDirGuard(dir.clone());
    let repository = SqliteRepository::new(Path::new(":memory:")).unwrap();
    for text in ["首帧甲", "首帧乙"] {
        let item = NormalizeService::normalize_text(text, None).unwrap();
        repository.save_text_item(&item).unwrap();
    }
    let settings = UserSetting {
        picker_position_mode: PickerPositionMode::LastPosition,
        window_material: WindowMaterial::None,
        ..Default::default()
    };
    let core = CoreState::new(repository, ImageStorage::new(dir).unwrap(), settings);
    let win = QuickPasteWindow::new().unwrap();
    win.window()
        .set_position(slint::PhysicalPosition::new(-32000, -32000));
    win.show().unwrap();
    pump(100);
    let hwnd = overlay::silent_assemble_parked(&win).unwrap();
    let app = App {
        state: Arc::new(SharedState::new(core)),
        picker: win.as_weak(),
        tooltip: Default::default(),
        tray_menu: Default::default(),
        search: Default::default(),
        editor: Default::default(),
        settings: Default::default(),
    };
    app.state.picker_hwnd.store(hwnd, Ordering::SeqCst);
    let stored = StoredWindowPosition {
        x: 120,
        y: 140,
        width: Some(360),
        height: Some(420),
    };
    app.core()
        .repository
        .save_picker_window_state(&stored)
        .unwrap();
    let expected = resolve_parked_position(&app, slint::PhysicalSize::new(360, 420)).unwrap();
    let parked = || {
        let rect = win32_ext::physical_rect(hwnd).unwrap();
        assert_eq!((rect.left, rect.top), (-32000, -32000));
        assert!(!mouse_monitor::is_session_active(), "停屏期间不能接管输入");
        assert!(
            !picker_dismiss::is_session_active(),
            "停屏期间不能监控外部输入"
        );
    };

    // 系统调用卡住时不得为连续呼出叠加线程；完成后允许下一份任务。
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let pending = spawn_preparation(move || {
        release_rx.recv().unwrap();
        (Some(expected), None)
    })
    .unwrap();
    assert!(spawn_preparation(|| unreachable!("忙时不得启动第二份任务")).is_none());
    release_tx.send(()).unwrap();
    assert_eq!(
        pending.recv_timeout(Duration::from_secs(1)).unwrap().0,
        Some(expected)
    );
    let deadline = Instant::now() + Duration::from_secs(1);
    while PREPARATION_BUSY.load(Ordering::Acquire) && Instant::now() < deadline {
        pump(8);
    }
    assert!(!PREPARATION_BUSY.load(Ordering::Acquire));

    // 慢准备任务不阻塞 UI；到期后显示，迟到结果不得挪动窗口或换底图。
    let (late_tx, late_rx) = mpsc::sync_channel(1);
    let epoch = app.state.begin_picker_activation();
    win.set_blur_active(false);
    wait_for_preparation(
        &app,
        slint::PhysicalSize::new(360, 420),
        epoch,
        Some(expected),
        Instant::now(),
        Some(late_rx),
        false,
    );
    let responsive = Rc::new(std::cell::Cell::new(false));
    let responsive_cb = responsive.clone();
    slint::Timer::single_shot(Duration::from_millis(8), move || responsive_cb.set(true));
    pump(32);
    assert!(responsive.get(), "后台准备期间事件循环必须能响应其他事件");
    parked();
    pump(PREPARATION_BUDGET.as_millis() as u64 + REVEAL_DELAY_MS + 80);
    wait_for_reveal(hwnd, expected);
    let rect = win32_ext::physical_rect(hwnd).unwrap();
    assert_eq!((rect.left, rect.top), (expected.x, expected.y));
    assert!(!win.get_blur_active(), "超时必须使用当前主题实底");
    // 常驻 HWND 缩条再展开不调整软件渲染表面，也不重建窗口。
    let size = win.window().size();
    let started = Instant::now();
    for _ in 0..20 {
        assert!(win32_ext::clip_window(hwnd, Some((0, 0, 8, 300))));
        assert!(win32_ext::clip_window(hwnd, None));
    }
    eprintln!("停靠区域往返 20 次 {:?}", started.elapsed());
    crate::dock::verify_collapse(&app);
    assert!(!mouse_monitor::is_session_active());
    assert!(!picker_dismiss::is_session_active());
    let repo = &app.core().repository;
    assert_eq!(repo.fixed_picker().unwrap(), None);
    let fixed = floatpaste_core::repository::FixedPicker {
        x: expected.x,
        y: expected.y,
        edge: Some(floatpaste_core::repository::DockEdge::Left),
    };
    repo.save_fixed_picker(Some(fixed)).unwrap();
    assert_eq!(repo.fixed_picker().unwrap(), Some(fixed));
    repo.save_fixed_picker(None).unwrap();
    assert_eq!(repo.fixed_picker().unwrap(), None);
    pump(32);
    assert_eq!(win.window().size(), size);
    assert_eq!(win32_ext::physical_rect(hwnd).unwrap().left, expected.x);
    assert!(
        late_tx
            .send((Some(ScreenPoint { x: 900, y: 900 }), None))
            .is_err(),
        "到期后必须丢弃准备结果接收端"
    );
    hide(&app, false);

    // 重复关闭不能把真实闲置的起点刷新成最近一次空关闭。
    let hidden_at = LAST_HIDDEN_AT.with(std::cell::Cell::get);
    assert!(hidden_at.is_some());
    hide(&app, false);
    assert_eq!(LAST_HIDDEN_AT.with(std::cell::Cell::get), hidden_at);

    // 准备期关闭后再收到结果，不得重新显示。
    let (cancelled_tx, cancelled_rx) = mpsc::sync_channel(1);
    let epoch = app.state.begin_picker_activation();
    wait_for_preparation(
        &app,
        slint::PhysicalSize::new(360, 420),
        epoch,
        Some(expected),
        Instant::now(),
        Some(cancelled_rx),
        false,
    );
    hide(&app, false);
    assert!(cancelled_tx.send((Some(expected), None)).is_err());
    pump(PREPARATION_BUDGET.as_millis() as u64 + REVEAL_DELAY_MS + 80);
    parked();

    // 同一实际窗口依次走首次呼出和编辑返回；返回沿用原 session_id。
    for returning in [false, true] {
        let target = app.state.picker_session();
        let open = || {
            if returning {
                restore_after_editor(&app, target);
            } else {
                activate(&app);
            }
        };
        open();
        let old_epoch = app.state.picker_session_epoch();
        parked();
        activate(&app);
        parked();
        assert_eq!(
            app.state.picker_session_epoch(),
            old_epoch,
            "重复打开不得重启准备期"
        );
        toggle(&app);
        let saved = app
            .core()
            .repository
            .load_picker_window_state()
            .unwrap()
            .unwrap();
        assert_eq!(
            (saved.x, saved.y, saved.width, saved.height),
            (stored.x, stored.y, stored.width, stored.height),
            "取消准备不能污染几何记忆"
        );

        open();
        assert!(!app.state.is_current_picker_activation(old_epoch));
        if REVEAL_DELAY_MS >= 40 {
            pump(REVEAL_DELAY_MS / 2);
            parked();
        }
        pump(REVEAL_DELAY_MS + 80);
        wait_for_reveal(hwnd, expected);
        if !returning {
            assert_eq!(win.get_rows().row_count(), 2, "异步呼出列表须已回填");
        }
        let rect = win32_ext::physical_rect(hwnd).unwrap();
        assert_eq!((rect.left, rect.top), (expected.x, expected.y));
        assert_eq!((rect.right - rect.left, rect.bottom - rect.top), (360, 420));
        assert!(
            mouse_monitor::is_session_active(),
            "真实显示后必须安装鼠标钩子"
        );
        assert!(
            picker_dismiss::is_session_active(),
            "真实显示后必须监控外部输入"
        );
        assert!(window_control::is_topmost(hwnd));
        assert!(TOPMOST_GUARD.with(|slot| slot.borrow().as_ref().unwrap().running()));
        win.set_selected(1);
        let epoch = app.state.picker_session_epoch();
        let state = app.state.clone();
        overlay::after_show(
            hwnd,
            false,
            ForegroundPolicy::Keep,
            ForegroundPolicy::Keep,
            move || state.is_current_picker_activation(epoch),
        );
        hide_for_editor(&app);
        // 拉开新显示与旧补挂的执行时间，让 release 的短等待也覆盖此交错。
        TEST_REVEAL_DELAY_MS.with(|delay| delay.set(Some(200)));
        restore_after_editor(&app, app.state.picker_session());
        assert_eq!(win.get_selected(), 1, "编辑返回不得重置选中");
        // 暂时剥掉置顶位，旧显示的 50ms 补挂不得在新一代准备期重新抬窗。
        use windows::Win32::{
            Foundation::HWND,
            UI::WindowsAndMessaging::{
                SetWindowPos, HWND_NOTOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
            },
        };
        unsafe {
            SetWindowPos(
                HWND(hwnd as *mut _),
                Some(HWND_NOTOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            )
            .unwrap();
        }
        pump(80);
        parked();
        assert!(
            !window_control::is_topmost(hwnd),
            "旧代际补挂不能操作新一代窗口"
        );
        TEST_REVEAL_DELAY_MS.with(|delay| delay.set(None));
        hide_for_editor(&app);
        pump(REVEAL_DELAY_MS + 80);
        parked();
        assert!(
            !app.state.is_picker_active(),
            "取消后不能被延迟回调重新打开"
        );
    }

    // 让位给编辑器时面板留屏；停屏前再次呼出或从编辑器接回，须先回到
    // 停屏位——显示流程在移回屏内前抓屏烘焙底图，面板在屏上会抓到自己。
    let shown = |label: &str| {
        let rect = win32_ext::physical_rect(hwnd).unwrap();
        assert_eq!((rect.left, rect.top), (expected.x, expected.y), "{label}");
    };
    for resumed in [false, true] {
        if !app.state.is_picker_active() {
            activate(&app);
        }
        wait_for_reveal(hwnd, expected);
        shown("呼出后面板须实际显示");
        defer_for_editor(&app);
        assert!(
            win32_ext::physical_rect(hwnd).unwrap().left != -32000,
            "让位期间面板必须留屏"
        );
        assert!(!app.state.is_picker_active(), "让位即结束速贴激活");
        if resumed {
            restore_after_editor(&app, app.state.picker_session());
        } else {
            activate(&app);
        }
        parked();
        wait_for_reveal(hwnd, expected);
        shown("停屏后重现的面板须回到原位");
    }
    hide(&app, false);

    // 交互桌面可用时检查编辑返回归还前台，以及等待期间切换窗口的保留。
    let previous = ActiveAppResolver::current_foreground_hwnd();
    let source = crate::EditorWindow::new().unwrap();
    let other = SearchWindow::new().unwrap();
    // 焦点契约只需要真实可见窗口；首次 show 前停屏，避免辅助窗在
    // 默认位置闪出原生边框或空白内容。屏外窗口仍可取得前台。
    for window in [source.window(), other.window()] {
        window.set_position(slint::PhysicalPosition::new(-32000, -32000));
    }
    source.show().unwrap();
    other.show().unwrap();
    pump(100);
    let source_hwnd = win32_ext::window_hwnd(&source).unwrap();
    let other_hwnd = win32_ext::window_hwnd(&other).unwrap();
    if ActiveAppResolver::force_foreground_window(other_hwnd) {
        let target = TargetSession {
            target_window_hwnd: Some(source_hwnd),
            ..Default::default()
        };
        restore_after_editor(&app, target);
        assert_eq!(
            ActiveAppResolver::current_foreground_hwnd(),
            Some(source_hwnd),
            "编辑返回应先归还前台"
        );
        assert!(ActiveAppResolver::force_foreground_window(other_hwnd));
        pump(REVEAL_DELAY_MS + 80);
        assert_eq!(
            ActiveAppResolver::current_foreground_hwnd(),
            Some(other_hwnd),
            "显示与补挂不能覆盖等待期的前台切换"
        );
        hide(&app, true);
        pump(80);
        assert_eq!(
            ActiveAppResolver::current_foreground_hwnd(),
            Some(other_hwnd),
            "关闭延迟恢复不能覆盖新前台"
        );
        eprintln!("速贴交互桌面前台恢复契约通过");

        // 真正显屏后转移前台，须自动停屏并保留用户的新前台。
        assert!(ActiveAppResolver::force_foreground_window(source_hwnd));
        restore_after_editor(&app, target);
        wait_for_reveal(hwnd, expected);
        assert!(app.state.is_picker_active());
        assert!(ActiveAppResolver::force_foreground_window(other_hwnd));
        pump(100);
        assert!(!app.state.is_picker_active(), "前台切换须结束速贴会话");
        parked();
        assert_eq!(
            ActiveAppResolver::current_foreground_hwnd(),
            Some(other_hwnd)
        );
        eprintln!("速贴交互桌面切换任务退出契约通过");
    } else {
        eprintln!("无可控交互前台，跳过速贴前台恢复契约");
    }
    for hwnd in [source_hwnd, other_hwnd] {
        let rect = win32_ext::physical_rect(hwnd).unwrap();
        assert_eq!(
            (rect.left, rect.top),
            (-32000, -32000),
            "焦点辅助窗须保持屏外"
        );
    }
    restore_after_editor(&app, app.state.picker_session());
    app.core().begin_quit();
    pump(REVEAL_DELAY_MS + 80);
    parked();
    hide(&app, false);
    if let Some(hwnd) = previous {
        let _ = ActiveAppResolver::restore_foreground_window(hwnd);
    }
}

struct TempDirGuard(std::path::PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
