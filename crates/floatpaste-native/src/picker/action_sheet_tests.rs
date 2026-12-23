//! 速贴更多操作菜单契约（docs/testing.md L2 层）：菜单
//! 展开期间会话键先服务浮层——↑↓ 移动高亮并循环，Esc 只收浮层，
//! 次级键/数字直达收浮层但不上屏；指针点击选中/未选中行的更多按钮
//! 只开浮层。不执行真实上屏（系统剪贴板属 L3 串行资源）。
//! 由 l2_headless_ui_contracts 单线程串行调用。

use super::*;
use std::sync::Arc;

use floatpaste_core::repository::sqlite_repository::SqliteRepository;
use floatpaste_core::services::image_storage::ImageStorage;
use floatpaste_core::state::CoreState;

use crate::app_state::SharedState;

fn file_summary() -> ClipItemSummary {
    ClipItemSummary {
        has_html: false,
        id: "sheet-file".into(),
        r#type: "file".into(),
        content_preview: r"C:\dir\a.txt".into(),
        source_app: None,
        is_favorited: false,
        file_count: 1,
        directory_count: 0,
        created_at: String::new(),
        updated_at: String::new(),
        last_used_at: None,
        image_path: None,
        image_width: None,
        image_height: None,
        image_format: None,
        file_size: None,
        tags: vec![],
        text_kind: Default::default(),
    }
}

/// 单测试函数串行多段中的一段（见模块注释）
pub(crate) fn run() {
    let stamp = std::process::id();
    let dir = std::env::temp_dir().join(format!("floatpaste-sheet-{stamp}"));
    std::fs::create_dir_all(&dir).unwrap();
    let repository = SqliteRepository::new(&dir.join("floatpaste.db")).unwrap();
    let core = CoreState::new(
        repository,
        ImageStorage::new(dir).unwrap(),
        UserSetting::default(),
    );
    let win = QuickPasteWindow::new().expect("实例化速贴窗失败");
    let app = App {
        state: Arc::new(SharedState::new(core)),
        picker: win.as_weak(),
        tooltip: Default::default(),
        tray_menu: Default::default(),
        search: Default::default(),
        editor: Default::default(),
        settings: Default::default(),
    };
    app.state.set_items(vec![file_summary()]);

    // 展开：选中切到该行，高亮回主动作（目录首项）
    open_actions(&app, 0);
    assert_eq!(win.get_actions_row(), 0);
    assert_eq!(win.get_action_selected(), 0);
    assert_eq!(win.get_selected(), 0);

    // 文件条目菜单 = 4 项动作目录（含「打开所在文件夹」）+ 3 项管理操作
    use slint::Model;
    assert_eq!(win.get_menu_actions().row_count(), 7);
    let reveal = win.get_menu_actions().row_data(3).unwrap();
    assert_eq!(reveal.label, "打开所在文件夹");
    assert_eq!(reveal.shortcut, "");

    // ↑↓ 在 7 项间循环
    use floatpaste_core::platform::windows::session_keyboard::SessionAction;
    handle_session_action_with_actions(&app, 0, SessionAction::NavigateDown);
    assert_eq!(win.get_action_selected(), 1);
    for _ in 0..6 {
        handle_session_action_with_actions(&app, 0, SessionAction::NavigateDown);
    }
    assert_eq!(win.get_action_selected(), 0, "高亮循环回主动作");
    handle_session_action_with_actions(&app, 0, SessionAction::NavigateUp);
    assert_eq!(win.get_action_selected(), 6, "向上移动循环到删除");

    // 激活「打开所在文件夹」收起菜单；该测试条目无库详情，读取
    // 详情即失败，不会真开资源管理器（真开属桌面验收）
    activate_menu_item(&app, 0, 3);
    assert_eq!(win.get_actions_row(), -1);

    // 次级键与数字直达：只收浮层，不上屏（无剪贴板写入即通过）
    open_actions(&app, 0);
    handle_session_action_with_actions(&app, 0, SessionAction::ConfirmAsPath);
    assert_eq!(win.get_actions_row(), -1);

    // Esc 同样只收浮层；面板开关状态不在本契约范围
    open_actions(&app, 0);
    handle_session_action_with_actions(&app, 0, SessionAction::Dismiss);
    assert_eq!(win.get_actions_row(), -1);

    pointer_actions_button(&app, &win);
    equal_height_cards(&app, &win);
    header_hint_visibility(&app, &win);
    file_summary_cards(&app, &win);
    previews_follow_viewport(&app, &win);
    deletion_interactions(&app, &win);

    let _ = std::fs::remove_dir_all(std::env::temp_dir().join(format!("floatpaste-sheet-{stamp}")));
}

fn previews_follow_viewport(app: &App, win: &QuickPasteWindow) {
    win.window().set_size(slint::LogicalSize::new(360.0, 400.0));
    win.set_selected(0);
    win.set_preview_scroll_top(0.0);
    let items: Vec<_> = (0..40)
        .map(|index| ClipItemSummary {
            id: format!("preview-{index}"),
            r#type: "text".into(),
            content_preview: "测试预览 ".repeat(40),
            ..file_summary()
        })
        .collect();
    build_rows(app, win, &items);
    assert!(!win.get_rows().row_data(0).unwrap().preview_pending);
    assert!(win.get_rows().row_data(30).unwrap().preview_pending);
    let _ = win.window().take_snapshot().unwrap();
    win.set_selected(30);
    slint::Timer::single_shot(Duration::from_millis(50), || {
        slint::quit_event_loop().unwrap();
    });
    slint::run_event_loop_until_quit().unwrap();
    let stride = win.global::<PanelGeometry>().get_row_stride();
    assert!(win.get_preview_scroll_top() > 20.0 * stride);
    assert!(realize_visible_previews(win) > 0);
    let row = win.get_rows().row_data(30).unwrap();
    assert!(!row.preview_pending);
    assert!(row.preview.ends_with('…'));
    win.set_selected(0);
    win.set_preview_scroll_top(0.0);
}

fn pointer_actions_button(app: &App, win: &QuickPasteWindow) {
    use slint::platform::{PointerEventButton, WindowEvent};

    let mut second = file_summary();
    second.id = "sheet-file-2".into();
    let items = vec![file_summary(), second];
    app.state.set_items(items.clone());
    win.window().set_size(slint::LogicalSize::new(360.0, 420.0));
    build_rows(app, win, &items);
    win.set_selected(0);

    let hovered = Rc::new(std::cell::Cell::new(-1));
    let hovered_cb = hovered.clone();
    win.on_row_hover(move |row, _, _| hovered_cb.set(row));
    let row_clicks = Rc::new(std::cell::Cell::new(0));
    let clicks_cb = row_clicks.clone();
    win.on_row_clicked(move |_| clicks_cb.set(clicks_cb.get() + 1));
    let app_cb = app.clone();
    win.on_row_actions_requested(move |row| open_actions(&app_cb, row as usize));

    // 用实际布局的悬停事件确定行顶部，再命中右上方更多按钮。
    let _ = win.window().take_snapshot().unwrap();
    let mut bounds = [(i32::MAX, 0); 2];
    for y in 40..320 {
        hovered.set(-1);
        win.window().dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(100.0, y as f32),
        });
        if let Some(bound) = bounds.get_mut(hovered.get() as usize) {
            bound.0 = bound.0.min(y);
            bound.1 = y;
        }
    }
    for (row, (top, bottom)) in bounds.into_iter().enumerate() {
        assert!(top < bottom, "应找到第 {row} 行的完整命中区域");
        let y = (top + bottom) as f32 / 2.0;
        win.window().dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(100.0, y),
        });
        let position = slint::LogicalPosition::new(318.0, top as f32 + 20.0);
        win.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        let _ = win.window().take_snapshot().unwrap();
        win.window().dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        win.window().dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
        assert_eq!(row_clicks.get(), 0, "更多按钮不能触发行点击上屏");
        assert_eq!(win.get_actions_row(), row as i32, "应打开对应行的浮层");
        assert_eq!(win.get_selected(), row as i32);
        close_actions(app);
    }
}

/// 顶栏提示显示跟随设置：保存路径（refresh_copy）即时生效，隐藏只
/// 影响顶栏文本，提示内容仍按会话状态生成（删除确认等由菜单呈现）
fn header_hint_visibility(app: &App, win: &QuickPasteWindow) {
    assert!(win.get_header_hint_visible(), "顶栏提示默认显示");
    let hint = win.get_header_hint();
    assert!(!hint.is_empty(), "默认生成当前上屏键提示");

    let mut settings = app.state.current_settings();
    settings.picker_header_hint_visible = false;
    app.core().update_settings(settings).unwrap();
    refresh_copy(app);
    assert!(!win.get_header_hint_visible(), "关闭设置后隐藏顶栏提示");
    assert_eq!(win.get_header_hint(), hint, "隐藏不改变提示内容");

    let mut settings = app.state.current_settings();
    settings.picker_header_hint_visible = true;
    app.core().update_settings(settings).unwrap();
    refresh_copy(app);
    assert!(win.get_header_hint_visible(), "重新开启后恢复显示");
}

fn deletion_interactions(app: &App, win: &QuickPasteWindow) {
    use floatpaste_core::services::normalize_service::NormalizeService;
    use session_keyboard::SessionAction;
    use slint::platform::{PointerEventButton, WindowEvent};

    for text in ["速贴删除甲", "速贴删除乙", "速贴删除丙"] {
        let item = NormalizeService::normalize_text(text, None).unwrap();
        app.core().repository.save_text_item(&item).unwrap();
        std::thread::sleep(Duration::from_millis(2));
    }
    wire(app);
    win.window().set_size(slint::LogicalSize::new(360.0, 420.0));
    refresh_list(app, false);
    let mut settings = app.state.current_settings();
    settings.session_keys.delete_entry = "Ctrl+L".into();
    settings.session_keys.dismiss = "Ctrl+Escape".into();
    settings.session_keys.confirm = "Alt+Enter".into();
    settings.session_keys.open_editor = "Ctrl+Shift+E".into();
    settings.session_keys.toggle_favorite = "Ctrl+Shift+D".into();
    settings.picker_digit_shortcuts_enabled = false;
    app.core().update_settings(settings).unwrap();
    refresh_copy(app);
    assert_eq!(win.get_delete_shortcut(), "Ctrl+L");
    assert_eq!(win.get_header_hint(), "Alt+Enter 粘贴为文本");
    assert_eq!(win.get_rows().row_data(0).unwrap().digit, "");
    request_delete(app, 0);
    assert_eq!(win.get_delete_armed_row(), -1, "失活时不能删除");
    app.state.begin_picker_activation();
    set_selected(app, 1);
    handle_session_action(app, SessionAction::DeleteEntry);
    assert_eq!(win.get_delete_armed_row(), 1);
    assert_eq!(win.get_header_hint(), "Ctrl+L 确认删除 · Ctrl+Escape 取消");
    handle_session_action(app, SessionAction::Dismiss);
    assert_eq!(win.get_delete_armed_row(), -1);
    assert!(app.state.is_picker_active(), "Esc 先取消确认，不关闭面板");
    request_delete(app, 1);
    set_selected(app, 0);
    assert_eq!(win.get_delete_armed_row(), -1, "切换条目取消确认");
    request_delete(app, 0);
    open_actions(app, 0);
    assert_eq!(win.get_delete_armed_row(), -1, "打开浮层取消确认");
    handle_session_action(app, SessionAction::DeleteEntry);
    assert_eq!(win.get_actions_row(), 0);
    assert_eq!(win.get_delete_armed_row(), 0, "Delete 在浮层内确认发起行");
    handle_session_action(app, SessionAction::OpenActions);
    assert_eq!(win.get_actions_row(), -1, "再按更多操作键应收起菜单");
    set_selected(app, 1);
    handle_session_action(app, SessionAction::OpenActions);
    assert_eq!(win.get_actions_row(), 1, "更多操作键应打开当前选中行菜单");
    assert_eq!(win.get_open_actions_shortcut(), "Ctrl+K");
    close_actions(app);

    let mut paused_settings = app.state.current_settings();
    paused_settings.pause_monitoring = true;
    app.core().update_settings(paused_settings).unwrap();
    refresh_copy(app);
    assert!(win.get_monitoring_paused(), "非空列表同步暂停监听状态");
    let _ = win.window().take_snapshot().unwrap();
    let mut resume_settings = app.state.current_settings();
    resume_settings.pause_monitoring = false;
    app.core().update_settings(resume_settings).unwrap();
    refresh_copy(app);
    assert!(!win.get_monitoring_paused());

    refresh_list(app, true);
    assert_eq!(win.get_delete_armed_row(), -1, "刷新取消确认，防止行号漂移");

    // 即使事件循环尚未执行超时回调，超时的第二击也只能重新确认。
    request_delete(app, 0);
    ARMED_DELETE
        .with(|slot| slot.borrow_mut().as_mut().unwrap().1 = Instant::now() - DELETE_ARM_TIMEOUT);
    request_delete(app, 0);
    assert_eq!(app.state.items().len(), 3);
    slint::Timer::single_shot(DELETE_ARM_TIMEOUT + Duration::from_millis(50), || {
        slint::quit_event_loop().unwrap();
    });
    slint::run_event_loop_until_quit().unwrap();
    assert_eq!(win.get_delete_armed_row(), -1, "超时自动解除确认");

    close_actions(app);
    set_selected(app, 1);
    let hovered = Rc::new(std::cell::Cell::new(-1));
    let hovered_cb = hovered.clone();
    win.on_row_hover(move |row, _, _| hovered_cb.set(row));
    let clicks = Rc::new(std::cell::Cell::new(0));
    let clicks_cb = clicks.clone();
    win.on_row_clicked(move |_| clicks_cb.set(clicks_cb.get() + 1));
    let double_clicks_cb = clicks.clone();
    win.on_row_double_clicked(move |_| double_clicks_cb.set(double_clicks_cb.get() + 1));
    let hint = Rc::new(std::cell::RefCell::new(String::new()));
    let hint_cb = hint.clone();
    win.on_button_hint(move |text, _, _| *hint_cb.borrow_mut() = text.to_string());
    let _ = win.window().take_snapshot().unwrap();
    let top = (0..180)
        .find(|y| {
            hovered.set(-1);
            win.window().dispatch_event(WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(100.0, *y as f32),
            });
            hovered.get() == 0
        })
        .expect("找到首行顶部");
    let position = slint::LogicalPosition::new(318.0, top as f32 + 20.0);
    win.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    let _ = win.window().take_snapshot().unwrap();
    assert_eq!(
        hint.borrow().as_str(),
        "更多操作（Ctrl+K）",
        "普通文本也有更多入口"
    );
    win.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    win.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    assert_eq!(clicks.get(), 0, "更多按钮不能触发行点击或双击上屏");
    assert_eq!(win.get_actions_row(), 0);
    use slint::Model;
    assert_eq!(win.get_menu_actions().row_count(), 5);
    assert_eq!(
        win.get_menu_actions().row_data(0).unwrap().shortcut,
        "Alt+Enter"
    );
    assert_eq!(
        win.get_menu_actions().row_data(2).unwrap().shortcut,
        "Ctrl+Shift+D"
    );
    assert_eq!(
        win.get_menu_actions().row_data(3).unwrap().shortcut,
        "Ctrl+Shift+E"
    );
    assert_eq!(
        win.get_menu_actions().row_data(4).unwrap().shortcut,
        "Ctrl+L"
    );
    activate_menu_item(app, 0, 2);
    assert!(
        app.state.item_at(0).unwrap().is_favorited,
        "菜单收藏更新条目"
    );
    assert_eq!(win.get_actions_row(), -1);
    open_actions(app, 0);
    assert_eq!(
        win.get_menu_actions().row_data(2).unwrap().label,
        "取消收藏"
    );
    slint::Timer::single_shot(Duration::from_millis(180), || {
        slint::quit_event_loop().unwrap()
    });
    slint::run_event_loop_until_quit().unwrap();
    // 菜单底部删除项，首次点击不关闭菜单或上屏。
    let position = slint::LogicalPosition::new(100.0, 385.0);
    win.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    win.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    win.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    assert_eq!(win.get_delete_armed_row(), 0);
    assert_eq!(win.get_actions_row(), 0);
    assert_eq!(clicks.get(), 0, "菜单删除不能触发行上屏");

    if std::env::var_os("FLOATPASTE_UI_SNAPSHOTS").is_some() {
        for (mode, resolved) in [
            ("light", theme::ResolvedTheme::Light),
            ("dark", theme::ResolvedTheme::Dark),
        ] {
            theme_bridge::reapply_theme(app, &theme::derive_tokens("default", "", resolved));
            for armed in [false, true] {
                win.set_delete_armed_row(if armed { 0 } else { -1 });
                slint::Timer::single_shot(Duration::from_millis(180), || {
                    slint::quit_event_loop().unwrap()
                });
                slint::run_event_loop_until_quit().unwrap();
                let pixels = win.window().take_snapshot().unwrap();
                let path = crate::ui_snapshot_dir().join(format!(
                    "picker-more-{mode}-{armed}-{}.png",
                    (win.window().scale_factor() * 100.0).round() as u32
                ));
                image::save_buffer(
                    path,
                    pixels.as_bytes(),
                    pixels.width(),
                    pixels.height(),
                    image::ColorType::Rgba8,
                )
                .unwrap();
            }
        }
    }
    reset_delete_arm(app);
    // 较矮窗口内，删除键应把最后一项滚入视口，点击仍命中删除。
    win.window().set_size(slint::LogicalSize::new(280.0, 180.0));
    open_actions(app, 0);
    handle_session_action(app, SessionAction::DeleteEntry);
    slint::Timer::single_shot(Duration::from_millis(180), || {
        slint::quit_event_loop().unwrap()
    });
    slint::run_event_loop_until_quit().unwrap();
    let activated = Rc::new(std::cell::Cell::new(-1));
    let activated_cb = activated.clone();
    win.on_action_item_clicked(move |index| activated_cb.set(index));
    let position = slint::LogicalPosition::new(100.0, 145.0);
    win.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    win.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    win.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    assert_eq!(
        activated.get(),
        win.get_menu_actions().row_count() as i32 - 1,
        "窄窗口可滚动并点击菜单末项"
    );
    handle_session_action(app, SessionAction::Dismiss);
    assert_eq!(win.get_delete_armed_row(), -1);
    assert_eq!(win.get_actions_row(), 0, "Esc 先取消确认");
    handle_session_action(app, SessionAction::Dismiss);
    assert_eq!(win.get_actions_row(), -1, "再次 Esc 只收菜单");
    assert!(app.state.is_picker_active());
    activate_menu_item(app, 0, 99);
    assert_eq!(app.state.items().len(), 3, "越界菜单项不能回退成上屏动作");
    wire(app);
    win.window().set_size(slint::LogicalSize::new(360.0, 420.0));
    set_selected(app, 1);
    let expected_next = app.state.item_at(2).unwrap().id;
    request_delete(app, 1);
    handle_session_action(app, SessionAction::Confirm);
    assert_eq!(win.get_selected(), 1);
    assert_eq!(
        app.state.selected_id(),
        Some(expected_next),
        "删除中间项后选中下一条"
    );
    request_delete(app, 1);
    request_delete(app, 1);
    assert_eq!(win.get_selected(), 0, "删除末项后选中上一条");
    request_delete(app, 0);
    request_delete(app, 0);
    assert!(app.state.items().is_empty());
    assert_eq!(app.state.selected_id(), None);
    assert!(app.state.is_picker_active(), "删空仍保持面板打开");
    request_delete(app, 0);
    assert_eq!(win.get_delete_armed_row(), -1, "空列表不能进入确认");
    assert!(win.get_can_undo_delete());
    win.invoke_undo_delete();
    assert_eq!(app.state.items().len(), 1, "连续删除只撤销最后一条");
    assert!(!win.get_can_undo_delete());
    win.invoke_undo_delete();
    assert_eq!(app.state.items().len(), 1);
    request_delete(app, 0);
    request_delete(app, 0);
    crate::undo_delete::clear(app);
    win.invoke_undo_delete();
    assert!(app.state.items().is_empty());
    app.state.end_picker_activation();
}

fn file_summary_cards(app: &App, win: &QuickPasteWindow) {
    use floatpaste_core::services::normalize_service::NormalizeService;
    use slint::Model;

    let samples = [
        (
            vec![r"D:\agents", r"D:\commands", r"D:\skills"],
            3,
            "agents\ncommands",
            "3 个文件夹",
        ),
        (vec![r"D:\SKILL.md"], 0, "SKILL.md", "文件"),
        (
            vec![r"D:\SKILL.md", r"D:\references", r"D:\examples"],
            2,
            "SKILL.md\nreferences",
            "1 个文件 · 2 个文件夹",
        ),
    ];
    let settings = app.state.current_settings();
    let items: Vec<_> = samples
        .iter()
        .enumerate()
        .map(|(index, (paths, directories, _, _))| {
            let file = NormalizeService::normalize_files(
                paths.iter().copied().map(str::to_owned).collect(),
                *directories,
                None,
                Some("explorer.exe".into()),
            )
            .unwrap();
            ClipItemSummary {
                id: format!("sheet-file-{index}"),
                content_preview: file.normalized.preview_text,
                source_app: file.source_app,
                file_count: file.normalized.file_count,
                directory_count: file.normalized.directory_count,
                ..file_summary()
            }
        })
        .collect();

    win.window().set_size(slint::LogicalSize::new(360.0, 400.0));
    win.set_selected(0);
    build_rows(app, win, &items);
    for (index, (_, _, title, badge)) in samples.iter().enumerate() {
        let row = win.get_rows().row_data(index).unwrap();
        assert_eq!(row.preview.as_str(), *title);
        assert_eq!(row.type_label.as_str(), *badge);
        let search = crate::search::make_row(
            &items[index],
            &settings.session_keys,
            &settings.secondary_paste,
            settings.skip_text_file_naming,
        );
        assert_eq!(search.preview.as_str(), *title);
        assert!(search
            .meta
            .starts_with(if index == 1 { "1 个文件" } else { badge }));
    }
    if std::env::var_os("FLOATPASTE_UI_SNAPSHOTS").is_some() {
        let dir = crate::ui_snapshot_dir();
        std::fs::create_dir_all(&dir).unwrap();
        for (name, mode) in [
            ("light", theme::ResolvedTheme::Light),
            ("dark", theme::ResolvedTheme::Dark),
        ] {
            theme_bridge::reapply_theme(app, &theme::derive_tokens("default", "", mode));
            slint::Timer::single_shot(Duration::from_millis(180), || {
                slint::quit_event_loop().unwrap()
            });
            slint::run_event_loop_until_quit().unwrap();
            let pixels = win.window().take_snapshot().unwrap();
            image::save_buffer(
                dir.join(format!(
                    "picker-file-summary-{name}-{}.png",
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
}

fn equal_height_cards(app: &App, win: &QuickPasteWindow) {
    use slint::platform::WindowEvent;
    use slint::Model;

    let mut items = vec![file_summary(); 4];
    items[0].r#type = "text".into();
    items[0].content_preview = "短文本".into();
    items[1].r#type = "text".into();
    items[1].has_html = true;
    items[1].content_preview = "多行中文与 emoji 😀\n".repeat(12);
    items[1].tags = vec![
        "一个需要省略的长标签名称".into(),
        "工作".into(),
        "常用".into(),
    ];
    items[1].is_favorited = true;
    items[1].created_at = "2026-01-01T00:00:00Z".into();
    items[1].source_app = Some("一个需要省略的很长的来源应用名称".into());
    items[2].r#type = "image".into();
    items[2].content_preview = "图片预览".into();
    items[3].r#type = "text".into();
    items[3].text_kind = TextKind::Code;
    items[3].content_preview = "fn main() {\n    println!(\"Hello, 浮贴 😀\");\n}".into();
    app.state.set_items(items.clone());
    let hovered = Rc::new(std::cell::Cell::new(-1));
    let hovered_cb = hovered.clone();
    win.on_row_hover(move |row, _, _| hovered_cb.set(row));

    for width in [360.0, 280.0, PICKER_MIN_WIDTH as f32] {
        win.window().set_size(slint::LogicalSize::new(width, 600.0));
        build_rows(app, win, &items);
        let rows = win.get_rows();
        assert_eq!(rows.row_data(1).unwrap().tags.row_count(), 1);
        assert_eq!(rows.row_data(1).unwrap().tag_more, 2);
        assert!(rows.row_data(1).unwrap().preview.ends_with('…'));
        assert!(rows.row_data(3).unwrap().is_code);
        assert!(rows.row_data(3).unwrap().preview.contains("\n    "));
        for with_thumb in [false, true] {
            let mut image_row = rows.row_data(2).unwrap();
            image_row.has_thumb = with_thumb;
            image_row.thumb = slint::Image::from_rgba8(slint::SharedPixelBuffer::new(60, 60));
            rows.set_row_data(2, image_row);
            win.set_selected(if with_thumb { 1 } else { 0 });
            close_actions(app);
            let _ = win.window().take_snapshot().unwrap();
            let mut bounds = [(i32::MAX, 0); 4];
            for y in 0..580 {
                hovered.set(-1);
                win.window().dispatch_event(WindowEvent::PointerMoved {
                    position: slint::LogicalPosition::new(100.0, y as f32),
                });
                if let Some(bound) = bounds.get_mut(hovered.get() as usize) {
                    bound.0 = bound.0.min(y);
                    bound.1 = y;
                }
            }
            let expected = win.global::<PanelGeometry>().get_row_height();
            for (row, (top, bottom)) in bounds.into_iter().enumerate() {
                assert!(top < bottom, "应找到第 {row} 行的完整命中区域");
                assert!(
                    ((bottom - top + 1) as f32 - expected).abs() <= 1.0,
                    "行 {row} 在宽度 {width}、缩略图 {with_thumb} 时应保持等高：{top}..={bottom}"
                );
            }
            if with_thumb && std::env::var_os("FLOATPASTE_UI_SNAPSHOTS").is_some() {
                let dir = crate::ui_snapshot_dir();
                std::fs::create_dir_all(&dir).unwrap();
                for (mode, resolved) in [
                    ("light", theme::ResolvedTheme::Light),
                    ("dark", theme::ResolvedTheme::Dark),
                ] {
                    theme_bridge::reapply_theme(
                        app,
                        &theme::derive_tokens("default", "", resolved),
                    );
                    for armed in [false, true] {
                        if armed {
                            open_actions(app, 1);
                            win.set_delete_armed_row(1);
                            win.set_action_selected(win.get_menu_actions().row_count() as i32 - 1);
                        } else {
                            close_actions(app);
                        }
                        slint::Timer::single_shot(Duration::from_millis(180), || {
                            slint::quit_event_loop().unwrap()
                        });
                        slint::run_event_loop_until_quit().unwrap();
                        let pixels = win.window().take_snapshot().unwrap();
                        image::save_buffer(
                            dir.join(format!(
                                "picker-equal-height-{width}-{mode}{}-{}.png",
                                if armed { "-menu" } else { "-idle" },
                                (win.window().scale_factor() * 100.0).round() as u32
                            )),
                            pixels.as_bytes(),
                            pixels.width(),
                            pixels.height(),
                            image::ColorType::Rgba8,
                        )
                        .unwrap();
                        close_actions(app);
                    }
                }
            }
        }
    }
    win.set_delete_armed_row(-1);

    // 注入更高卡片后，同样的条目应容纳更多正文；各行仍然等高。
    win.window().set_size(slint::LogicalSize::new(360.0, 760.0));
    build_rows(app, win, &items);
    let default_preview = win.get_rows().row_data(1).unwrap().preview;
    let geo = win.global::<PanelGeometry>();
    geo.set_card_height(140.0);
    build_rows(app, win, &items);
    assert_eq!(geo.get_row_height(), 140.0);
    let tall_preview = win.get_rows().row_data(1).unwrap().preview;
    assert!(
        tall_preview.lines().count() > default_preview.lines().count(),
        "更高卡片应显示更多正文"
    );
    win.set_selected(0);
    let _ = win.window().take_snapshot().unwrap();
    let mut tall_bounds = [(i32::MAX, 0); 4];
    for y in 0..740 {
        hovered.set(-1);
        win.window().dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(100.0, y as f32),
        });
        if let Some(bound) = tall_bounds.get_mut(hovered.get() as usize) {
            bound.0 = bound.0.min(y);
            bound.1 = y;
        }
    }
    for (row, (top, bottom)) in tall_bounds.into_iter().enumerate() {
        assert!(top < bottom, "应找到第 {row} 行的完整命中区域");
        assert!(
            ((bottom - top + 1) as f32 - 140.0).abs() <= 1.0,
            "行 {row} 在卡片高度 140 时应保持等高：{top}..={bottom}"
        );
    }
    geo.set_card_height(app.state.current_settings().picker_card_height as f32);
}
