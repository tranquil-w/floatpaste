use super::*;

#[test]
fn open_bounds_center_and_fit_cursor_work_area() {
    for (left, top, w, h, scale, expected) in [
        (0, 0, 1920, 1080, 1.0, (500, 160, 920, 760)),
        (0, 0, 1920, 1008, 1.5, (270, 18, 1380, 972)),
        (0, 0, 1366, 728, 1.0, (223, 12, 920, 704)),
        (-1280, -100, 1280, 960, 1.5, (-1262, -82, 1244, 924)),
    ] {
        let area = ScreenRect {
            left,
            top,
            right: left + w,
            bottom: top + h,
        };
        let (x, y, width, height) = resolve_open_bounds(area, scale);
        assert_eq!((x, y, width, height), expected);
        assert!(x >= left && y >= top);
        assert!(x + width <= area.right && y + height <= area.bottom);
    }
}

pub(crate) fn run() {
    let win = SettingsWindow::new().expect("实例化设置窗失败");

    // 数字输入提交规范化（回车/失焦收口；编辑中间态不回写，
    // 多位数如 150 不再被逐键钳制成 80/160）
    assert_eq!(normalized_number("104", 80, 160, 104), None);
    for (text, expected) in [("1", "80"), ("999", "160"), ("", "104"), (" 150 ", "150")] {
        assert_eq!(
            normalized_number(text, 80, 160, 104).as_deref(),
            Some(expected)
        );
    }

    let failures = [(crate::HOTKEY_ID_MAIN, crate::ERROR_HOTKEY_OCCUPIED)];
    win.set_shortcut("Win+Q".into());
    refresh_hotkey_status_hints(&win, &failures);
    assert!(!win.get_main_hotkey_status().contains("Win+V"));
    assert!(win.get_main_hotkey_status().contains("占用"));

    win.set_shortcut("Win+V".into());
    refresh_hotkey_status_hints(&win, &failures);
    assert!(win.get_main_hotkey_status().contains("Win+V"));
    assert!(win.get_main_hotkey_status().contains("先开启"));
    win.set_winv_enabled(true);
    refresh_hotkey_status_hints(&win, &failures);
    assert!(win.get_main_hotkey_status().contains("重启资源管理器"));

    win.set_tag_rows(slint::ModelRc::new(VecModel::from(vec![
        crate::TagRowData {
            name: "Work".into(),
            ..Default::default()
        },
        crate::TagRowData {
            name: "Life".into(),
            ..Default::default()
        },
    ])));
    update_tag_conflict(&win, 0, "work");
    assert!(!win.get_tag_rows().row_data(0).unwrap().conflict);
    update_tag_conflict(&win, 0, "life");
    assert!(win.get_tag_rows().row_data(0).unwrap().conflict);

    win.window().set_size(slint::LogicalSize::new(880.0, 760.0));
    win.set_session_key_rows(slint::ModelRc::new(VecModel::from(session_key_rows(
        &UserSetting::default(),
    ))));
    win.set_history_retention_text("0".into());
    win.set_deleted_retention_text("30".into());
    let draft = current_draft(&win);
    assert_eq!(draft.history_retention_days, 0);
    assert_eq!(draft.deleted_retention_days, 30);
    win.set_history_retention_text("9999".into());
    win.set_deleted_retention_text("9999".into());
    assert_eq!(current_draft(&win).history_retention_days, 3650);
    assert_eq!(current_draft(&win).deleted_retention_days, 365);
    win.set_history_retention_text("0".into());
    win.set_deleted_retention_text("30".into());
    win.set_main_hotkey_status("".into());
    win.set_search_hotkey_status("".into());
    win.set_winv_enabled(false);
    // 快捷键页整体高度：分页后 content-height 即当前页内容高，
    // 错误提示换行撑高行卡应体现在页高上
    win.set_active_section(section::SHORTCUTS);
    let section_height = || {
        let _ = win.window().take_snapshot().unwrap();
        win.get_content_height()
    };
    let baseline = section_height();
    let occupied = "注册失败：组合键已被其他程序占用，请换一组组合。";
    win.set_main_hotkey_status(occupied.into());
    assert!(
        section_height() > baseline + 1.0,
        "速贴快捷键的多行错误提示应撑高行卡，不能向上溢出被裁切"
    );
    win.set_main_hotkey_status("".into());
    win.set_search_hotkey_status(occupied.into());
    assert!(
        section_height() > baseline + 1.0,
        "搜索快捷键的多行错误提示应撑高行卡"
    );
    win.set_search_hotkey_status("".into());
    update_session_row(&win, 0, None, Some(occupied));
    assert!(
        section_height() > baseline + 1.0,
        "会话快捷键的多行错误提示应撑高行卡"
    );
    update_session_row(&win, 0, None, Some(""));

    // 最窄窗口中通过指针打开实际选择框；方向键预选、Esc 取消、
    // Enter 确认，不绕过弹层分发。坐标对应「速贴与上屏」页默认
    // 次级动作卡的普通文本行（页首 → 该卡需滚动到视口内）。
    win.set_active_section(section::QUICK_PASTE);
    assert!(!win.get_secondary_expanded());
    let collapsed_height = section_height();
    win.set_secondary_expanded(true);
    assert!(section_height() > collapsed_height);
    win.set_scroll_y(-360.0);
    // 滚动后重解一次布局：指针命中的行位置以新偏移为准
    let _ = win.window().take_snapshot().unwrap();
    let weak = win.as_weak();
    win.on_secondary_plain_selected(move |index| {
        weak.unwrap().set_secondary_plain(index);
    });
    let closed = std::rc::Rc::new(std::cell::Cell::new(false));
    let closed_cb = closed.clone();
    win.on_request_close(move || closed_cb.set(true));
    let click = |x, y| {
        use slint::platform::{PointerEventButton, WindowEvent};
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
    let send_key = |text: slint::SharedString| {
        win.window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
        win.window()
            .dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
    };
    // 坐标来源：880×760 窗口、本页滚到 -360 时，「普通文本」下拉框
    // 中心 (730, 263)；弹层第二项中心 (730, 339)（按快照量测）。上方
    // 「显示速贴顶栏提示」开关行（54px + 1px 分割线）已计入行位
    click(730.0, 263.0);
    send_key(slint::platform::Key::DownArrow.into());
    assert_eq!(win.get_secondary_plain(), 0, "预选不应保存");
    send_key(slint::platform::Key::Escape.into());
    assert_eq!(win.get_secondary_plain(), 0, "Esc 取消选择");
    assert!(!closed.get(), "弹层 Esc 不得关闭设置窗口");
    click(730.0, 263.0);
    send_key(slint::platform::Key::DownArrow.into());
    send_key(slint::platform::Key::Return.into());
    assert_eq!(win.get_secondary_plain(), 1, "确认应选择文本文件");
    win.set_secondary_plain(0);
    click(730.0, 263.0);
    click(730.0, 339.0);
    assert_eq!(win.get_secondary_plain(), 1, "指针选择第二项应保存");
    win.set_secondary_plain(0);
    click(730.0, 263.0);
    click(400.0, 350.0);
    assert_eq!(win.get_secondary_plain(), 0, "点击外部取消，不应保存");
    send_key(slint::platform::Key::Escape.into());
    assert!(closed.get(), "弹层关闭后 Esc 应恢复窗口级处理");

    win.set_active_section(section::TAGS);
    win.set_scroll_y(0.0);
    let weak = win.as_weak();
    win.on_tag_delete_cancel(move || reset_tag_rows(&weak.unwrap()));
    let weak = win.as_weak();
    win.on_tag_rename_cancel(move || reset_tag_rows(&weak.unwrap()));
    let row_state = || win.get_tag_rows().row_data(0).unwrap().state;
    set_tag_row_state(&win, 0, 2);
    section_height();
    // 首行右侧「取消」，标题换行时沿按钮列查找。
    for y in (145..215).step_by(8) {
        click(794.0, y as f32);
        if row_state() == 0 {
            break;
        }
    }
    assert_eq!(row_state(), 0, "删除确认的取消按钮应恢复常规行");
    assert!(!win.get_tag_action_active());
    section_height();
    for state in [1, 2] {
        closed.set(false);
        set_tag_row_state(&win, 0, state);
        section_height();
        assert!(win.get_tag_action_active());
        send_key(slint::platform::Key::Escape.into());
        assert_eq!(row_state(), 0);
        assert!(!closed.get(), "首次 Esc 只取消标签操作");
        send_key(slint::platform::Key::Escape.into());
        assert!(closed.get(), "再次 Esc 关闭设置");
    }

    closed.set(false);
    win.set_active_section(section::SHORTCUTS);
    section_height();
    let recording = std::rc::Rc::new(std::cell::Cell::new(false));
    let observed = recording.clone();
    win.on_any_recording_changed(move |active| observed.set(active));
    let captured = std::rc::Rc::new(RefCell::new(None));
    let observed = captured.clone();
    win.on_session_key_captured(move |action, value| {
        observed.replace(Some((action, value)));
    });
    // 从全局快捷键卡下沿向下找首个会话键，兼容不同字体行高。
    for y in (274..410).step_by(8) {
        click(730.0, y as f32);
        slint::platform::update_timers_and_animations();
        if win.get_session_recorder_id() > 0 {
            break;
        }
    }
    assert_eq!(win.get_session_recorder_id(), 1);
    assert!(recording.get());
    send_key(slint::platform::Key::Escape.into());
    assert_eq!(*captured.borrow(), Some((0, "Escape".into())));
    assert!(!closed.get(), "录制上屏键时 Esc 不应关闭设置");
    assert_eq!(win.get_session_key_rows().row_count(), 9);
    assert_eq!(
        win.get_session_key_rows().row_data(8).unwrap().value,
        "Ctrl+K"
    );

    // 破坏性弹窗默认聚焦「取消」，直接回车只取消不清除；Tab 切到确认再回车才触发。
    let confirmed = std::rc::Rc::new(std::cell::Cell::new(false));
    let observed = confirmed.clone();
    win.on_clear_history_confirmed(move || observed.set(true));
    win.set_active_section(section::PRIVACY);
    win.set_clear_history_dialog_open(true);
    section_height();
    send_key(slint::platform::Key::Return.into());
    assert!(!confirmed.get(), "清除历史弹窗直接回车不得触发确认");
    assert!(
        !win.get_clear_history_dialog_open(),
        "默认聚焦取消时回车应关闭弹窗"
    );
    win.set_clear_history_dialog_open(true);
    section_height();
    send_key(slint::platform::Key::Tab.into());
    send_key(slint::platform::Key::Return.into());
    assert!(confirmed.get(), "Tab 移到确认钮后回车应触发清除回调");
    win.set_clear_history_dialog_open(false);

    win.set_active_section(section::SYSTEM);
    win.set_scroll_y(0.0);
    let _ = win.window().take_snapshot().unwrap();
    let weak = win.as_weak();
    win.on_log_level_selected(move |index| weak.unwrap().set_log_level(index));
    // 用键盘展开高级系统设置，再进入日志级别下拉框。
    win.invoke_focus_root_scope();
    send_key(slint::platform::Key::Tab.into());
    send_key(slint::platform::Key::Return.into());
    send_key(slint::platform::Key::Tab.into());
    send_key(slint::platform::Key::Return.into());
    send_key(slint::platform::Key::UpArrow.into());
    send_key(slint::platform::Key::Return.into());
    assert_eq!(current_draft(&win).log_level, LogLevel::Info);
    win.set_log_level(3);

    if std::env::var_os("FLOATPASTE_UI_SNAPSHOTS").is_some() {
        let dir = crate::ui_snapshot_dir();
        std::fs::create_dir_all(&dir).unwrap();
        win.set_status_kind(STATUS_SAVED);
        // 分页快照：逐页存图（页顶 + 超页内容补底），深浅主题各一轮
        let save_snap = |file: String| {
            std::thread::sleep(Duration::from_millis(150));
            slint::platform::update_timers_and_animations();
            let pixels = win.window().take_snapshot().unwrap();
            image::save_buffer(
                dir.join(file),
                pixels.as_bytes(),
                pixels.width(),
                pixels.height(),
                image::ColorType::Rgba8,
            )
            .unwrap();
        };
        // 直设 scroll-y 不经滚轮钳制，触底量按当前页内容高计算
        //（先 take_snapshot 迫使布局求解出最新页高）
        let scroll_bottom = || {
            let _ = win.window().take_snapshot().unwrap();
            -((win.get_content_height() - win.get_view_height()).max(0.0))
        };
        let scale = (win.window().scale_factor() * 100.0).round() as u32;
        for (name, resolved) in [
            ("light", ResolvedTheme::Light),
            ("dark", ResolvedTheme::Dark),
        ] {
            slint::platform::update_timers_and_animations();
            let tokens = theme::derive_tokens("default", "", resolved);
            theme_bridge::apply_theme(None, None, None, None, None, Some(&win), &tokens);
            win.set_session_key_rows(slint::ModelRc::new(VecModel::from(session_key_rows(
                &UserSetting::default(),
            ))));
            // ── 速贴与上屏页（数字框给真实值，验证行排布而非空框）──
            win.set_history_limit_text("1000".into());
            win.set_picker_limit_text("50".into());
            win.set_picker_card_height_text("104".into());
            win.set_app_version(env!("CARGO_PKG_VERSION").into());
            win.set_active_section(section::QUICK_PASTE);
            win.set_scroll_y(0.0);
            let _ = win.window().take_snapshot().unwrap();
            save_snap(format!("settings-page-quick-paste-{name}-{scale}.png"));
            // ── 快捷键页：页顶错误提示 + 底部会话键 ──
            win.set_active_section(section::SHORTCUTS);
            win.set_scroll_y(0.0);
            win.set_main_hotkey_status(occupied.into());
            win.set_search_hotkey_status(occupied.into());
            win.set_shortcut_parts(slint::ModelRc::new(VecModel::from(parts_vec(
                &UserSetting::default().shortcut,
            ))));
            win.set_search_shortcut_parts(slint::ModelRc::new(VecModel::from(parts_vec(
                &UserSetting::default().search_shortcut,
            ))));
            update_session_row(&win, 0, None, Some(occupied));
            let _ = win.window().take_snapshot().unwrap();
            save_snap(format!("shortcut-errors-{name}-{scale}.png"));
            win.set_scroll_y(scroll_bottom());
            let _ = win.window().take_snapshot().unwrap();
            save_snap(format!("shortcut-errors-session-{name}-{scale}.png"));
            win.set_main_hotkey_status("".into());
            win.set_search_hotkey_status("".into());
            update_session_row(&win, 0, None, Some(""));
            // ── 外观页（预设卡与强调色按当前明暗主题派生）──
            rebuild_preview_models(&win, &UserSetting::default(), resolved);
            win.set_active_section(section::APPEARANCE);
            win.set_scroll_y(0.0);
            let _ = win.window().take_snapshot().unwrap();
            save_snap(format!("settings-page-appearance-{name}-{scale}.png"));
            // ── 系统页（启动与管理员权限）──
            win.set_active_section(section::SYSTEM);
            win.set_scroll_y(0.0);
            let _ = win.window().take_snapshot().unwrap();
            save_snap(format!("settings-page-system-{name}-{scale}.png"));
            // ── 速贴与上屏页默认次级动作：两组说明状态（最小窗口宽度）──
            win.window().set_size(slint::LogicalSize::new(880.0, 760.0));
            win.set_active_section(section::QUICK_PASTE);
            win.set_scroll_y(0.0);
            for (state, index, key) in [("default", 1, "Shift+Enter"), ("files", 2, "Alt+Enter")] {
                slint::platform::update_timers_and_animations();
                win.set_secondary_plain(if state == "files" { 1 } else { 0 });
                win.set_secondary_rich(if state == "files" { 2 } else { 1 });
                win.set_secondary_link(if state == "files" { 1 } else { 0 });
                win.set_secondary_path(if state == "files" { 1 } else { 0 });
                win.set_secondary_image(index);
                win.set_secondary_file(index);
                update_session_row(&win, 1, Some(key), None);
                // 让「默认次级动作」卡顶贴视口顶（页不足长时触底）
                win.set_scroll_y(scroll_bottom().max(-650.0));
                let _ = win.window().take_snapshot().unwrap();
                save_snap(format!("paste-settings-{state}-{name}-{scale}.png"));
                if state == "files" {
                    // 图片行（滚到页底后位于视口内）的菜单可整块落在窗内，
                    // 供快照核对靠近底部的弹层不被视口裁切
                    click(730.0, 604.0);
                    save_snap(format!("paste-settings-menu-{name}-{scale}.png"));
                    send_key(slint::platform::Key::Escape.into());
                }
            }
            // ── 隐私与数据页与清除确认框 ──
            win.set_active_section(section::PRIVACY);
            win.set_scroll_y(0.0);
            for dialog in [false, true] {
                win.set_clear_history_dialog_open(dialog);
                let _ = win.window().take_snapshot().unwrap();
                save_snap(format!("privacy-data-{name}-{dialog}-{scale}.png"));
            }
            win.set_clear_history_dialog_open(false);
            // ── 标签页与关于页 ──
            win.set_active_section(section::TAGS);
            let _ = win.window().take_snapshot().unwrap();
            save_snap(format!("settings-page-tags-{name}-{scale}.png"));
            win.set_active_section(section::ABOUT);
            let _ = win.window().take_snapshot().unwrap();
            save_snap(format!("settings-page-about-{name}-{scale}.png"));
        }
    }
}
