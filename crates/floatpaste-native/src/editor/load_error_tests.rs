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
    let html =
        floatpaste_core::services::html_format::encode_html_fragment("<p><b>富文本 中文😀</b></p>");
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
    let entry = floatpaste_core::services::history_service::HistoryService::ingest_text_formats(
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
        let file = floatpaste_core::services::normalize_service::NormalizeService::normalize_files(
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
