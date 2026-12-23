//! 「更多动作」菜单契约（docs/testing.md L2 层）：行级动作目录
//! 投影、菜单开合、键盘高亮与跨行 Delete 路由，不执行真实上屏
//! （系统剪贴板属 L3 串行资源）。例外是末尾的命名上屏前台落地段：
//! 真实发布 CF_HDROP 并注入以回归焦点时序，自持日常实例互斥量并
//! 以快照恢复剪贴板。由 l2_headless_ui_contracts 单线程串行调用。

use super::*;
use std::sync::Arc;

use floatpaste_core::repository::sqlite_repository::SqliteRepository;
use floatpaste_core::services::image_storage::ImageStorage;
use floatpaste_core::state::CoreState;

use crate::app_state::SharedState;

fn headless_app() -> (TempDirGuard, App, SearchWindow) {
    let cleanup = TempDirGuard::new("floatpaste-menu");
    let dir = cleanup.0.clone();
    let db_path = dir.join("floatpaste.db");
    let repository = SqliteRepository::new(&db_path).unwrap();
    let core = CoreState::new(
        repository,
        ImageStorage::new(dir).unwrap(),
        UserSetting::default(),
    );
    let win = SearchWindow::new().expect("实例化搜索窗失败");
    win.window().set_size(slint::LogicalSize::new(780.0, 620.0));
    let app = App {
        state: Arc::new(SharedState::new(core)),
        picker: Default::default(),
        tooltip: Default::default(),
        tray_menu: Default::default(),
        search: win.as_weak(),
        editor: Default::default(),
        settings: Default::default(),
    };
    (cleanup, app, win)
}

fn summary(clip_type: &str, has_html: bool) -> ClipItemSummary {
    ClipItemSummary {
        has_html,
        id: format!("{clip_type}-{has_html}"),
        r#type: clip_type.to_string(),
        content_preview: "p".into(),
        source_app: None,
        is_favorited: false,
        file_count: 0,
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

fn row_labels(row: &SearchRow) -> Vec<String> {
    row.actions
        .iter()
        .map(|action| action.label.to_string())
        .collect()
}

/// 单测试函数串行多段中的一段（见模块注释）
pub(crate) fn run() {
    let keys = UserSetting::default().session_keys;
    let defaults = SecondaryPasteDefaults::default();

    // 行投影：目录按类型展开，普通文本不凑「纯文本」选项，
    // 次级动作提示名跟随默认配置
    let plain = make_row(&summary("text", false), &keys, &defaults, false);
    let mut code = summary("text", false);
    code.text_kind = floatpaste_core::domain::clip_item::TextKind::Code;
    code.content_preview = "fn main() {\n    println!(\"浮贴 😀\");\n}".into();
    let code_row = make_row(&code, &keys, &defaults, false);
    assert!(code_row.is_code);
    assert_eq!(code_row.purpose_label, "代码");
    assert!(code_row.preview.contains("    println!"));
    assert_eq!(plain.actions.row_count(), 2);
    assert_eq!(row_labels(&plain), vec!["粘贴为文本", "粘贴为文件…"]);
    assert_eq!(plain.secondary_label, "", "默认普通文本不重复提示主动作");
    let skip_naming = make_row(&summary("text", false), &keys, &defaults, true);
    assert_eq!(
        row_labels(&skip_naming),
        vec!["粘贴为文本", "粘贴为文件", "命名后粘贴为文件…"]
    );

    let rich = make_row(&summary("text", true), &keys, &defaults, false);
    assert_eq!(
        row_labels(&rich),
        vec!["粘贴为原格式", "粘贴为纯文本", "粘贴为文件…"]
    );
    assert_eq!(rich.secondary_label, "粘贴为纯文本");
    assert_eq!(rich.purpose_label, "富文本");
    for (purpose, label) in [(TextKind::Link, "链接"), (TextKind::Path, "路径")] {
        let mut item = summary("text", true);
        item.text_kind = purpose;
        let row = make_row(&item, &keys, &defaults, false);
        assert_eq!(row.purpose_label, label);
        assert_eq!(row.secondary_label, "粘贴为纯文本");
        assert_eq!(row.actions.row_count(), 4);
        assert_eq!(
            row_labels(&row)[3],
            if purpose == TextKind::Link {
                "在浏览器中打开"
            } else {
                "打开所在文件夹"
            }
        );
    }

    let configured = SecondaryPasteDefaults {
        plain_text: PasteMode::TextFile,
        rich_text: PasteMode::TextFile,
        link: Some(PasteMode::OpenInBrowser),
        path: Some(PasteMode::RevealInFolder),
        ..defaults
    };
    for has_html in [false, true] {
        for (kind, label) in [
            (TextKind::Plain, "粘贴为文件…"),
            (TextKind::Link, "在浏览器中打开"),
            (TextKind::Path, "打开所在文件夹"),
        ] {
            let mut item = summary("text", has_html);
            item.text_kind = kind;
            let row = make_row(&item, &keys, &configured, false);
            assert_eq!(row.secondary_label, label);
            let action = row
                .actions
                .iter()
                .find(|action| action.label == label)
                .unwrap();
            assert_eq!(action.shortcut, keys.confirm_as_file);
        }
    }

    let image = make_row(&summary("image", false), &keys, &defaults, false);
    assert_eq!(
        row_labels(&image),
        vec!["粘贴为图片", "粘贴为图片路径", "粘贴为图片文件"]
    );
    assert_eq!(image.secondary_label, "粘贴为图片路径");

    let file = make_row(&summary("file", false), &keys, &defaults, false);
    assert_eq!(
        row_labels(&file),
        vec![
            "粘贴为文件",
            "粘贴为完整路径",
            "粘贴为文件名",
            "打开所在文件夹"
        ]
    );
    assert_eq!(file.secondary_label, "粘贴为完整路径");

    // 改配文件名后：次级动作提示换名，快捷键提示跟随新默认
    let file_named = make_row(
        &summary("file", false),
        &keys,
        &SecondaryPasteDefaults {
            file: PasteMode::FileNameText,
            ..defaults
        },
        false,
    );
    assert_eq!(file_named.secondary_label, "粘贴为文件名");
    assert_eq!(
        row_labels(&file_named),
        vec![
            "粘贴为文件",
            "粘贴为完整路径",
            "粘贴为文件名",
            "打开所在文件夹"
        ]
    );
    let shortcuts: Vec<String> = (0..file_named.actions.row_count())
        .filter_map(|index| {
            file_named
                .actions
                .row_data(index)
                .map(|action| action.shortcut.to_string())
        })
        .collect();
    assert_eq!(
        shortcuts,
        vec![
            keys.confirm.clone(),
            String::new(),
            keys.confirm_as_file.clone(),
            String::new()
        ],
        "次级键提示应跟随新默认（文件名），主动作恒带主键提示"
    );

    // 配置「打开所在文件夹」为默认次级：提示名与次级键提示跟随
    let file_revealed = make_row(
        &summary("file", false),
        &keys,
        &SecondaryPasteDefaults {
            file: PasteMode::RevealInFolder,
            ..defaults
        },
        false,
    );
    assert_eq!(file_revealed.secondary_label, "打开所在文件夹");

    // 配置等同主动作（富文本选原格式）：不重复提示，菜单仍完整
    let rich_original = make_row(
        &summary("text", true),
        &keys,
        &SecondaryPasteDefaults {
            rich_text: PasteMode::Original,
            ..defaults
        },
        false,
    );
    assert_eq!(rich_original.secondary_label, "");
    assert_eq!(rich_original.actions.row_count(), 3);

    // 菜单状态流转（不执行真实上屏）：直接注入 summary，
    // 等价一次查询落地后的行缓存
    let (_cleanup, app, win) = headless_app();
    verify_query_queue(&app);
    verify_thumbnail_after_list_refresh(&app, &win);
    app.state
        .set_search_items(vec![summary("text", false), summary("file", false)]);

    // 普通文本同样提供文件动作菜单
    open_actions_menu(&app, 0, 10.0, 100.0);
    assert_eq!(win.get_actions_menu_row(), 0, "普通文本提供文件动作");
    close_actions_menu(&app);

    // 文件条目：打开后高亮回主动作，锚点入属性；键盘循环移动
    set_selected(&app, 0);
    request_delete(&app, 0);
    assert_eq!(win.get_delete_armed_row(), 0);
    open_actions_menu(&app, 1, 400.0, 80.0);
    assert_eq!(win.get_selected(), 1, "菜单应选中发起行");
    assert_eq!(
        SELECTED_ID.with(|slot| slot.borrow().clone()),
        Some(summary("file", false).id)
    );
    assert_eq!(win.get_delete_armed_row(), -1, "打开菜单应解除删除待确认");
    assert!(ARMED_DELETE.with(|slot| slot.borrow().is_none()));
    assert_eq!(win.get_actions_menu_row(), 1);
    assert_eq!(win.get_actions_menu_highlight(), 0);
    assert_eq!(win.get_actions_menu_x(), 400.0);
    move_actions_menu(&app, 1);
    assert_eq!(win.get_actions_menu_highlight(), 1);
    move_actions_menu(&app, 1);
    assert_eq!(win.get_actions_menu_highlight(), 2);
    move_actions_menu(&app, 1);
    assert_eq!(win.get_actions_menu_highlight(), 3);
    move_actions_menu(&app, 1);
    assert_eq!(win.get_actions_menu_highlight(), 0, "高亮循环回主动作");
    move_actions_menu(&app, -1);
    assert_eq!(win.get_actions_menu_highlight(), 3, "向上移动循环");

    // 收起
    close_actions_menu(&app);
    assert_eq!(win.get_actions_menu_row(), -1);

    // 贴近窗口底边：菜单锚点向上翻（避免画出窗外）
    open_actions_menu(&app, 1, 10.0, 600.0);
    assert!(
        win.get_actions_menu_y() < 600.0 - 3.0 * 30.0,
        "底边附近的菜单应向上展开"
    );
    close_actions_menu(&app);

    // 从 A 的删除待确认态打开 B 菜单，再按 Delete：只让 B 进入待确认。
    wire(&app);
    set_selected(&app, 0);
    request_delete(&app, 0);
    win.invoke_action_menu_requested(1, 400.0, 80.0);
    win.invoke_blur_input();
    win.window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Delete.into(),
        });
    win.window()
        .dispatch_event(slint::platform::WindowEvent::KeyReleased {
            text: slint::platform::Key::Delete.into(),
        });
    assert_eq!(win.get_actions_menu_row(), -1, "Delete 应先收菜单");
    assert_eq!(win.get_delete_armed_row(), 1, "Delete 应作用于菜单发起行");
    assert_eq!(
        ARMED_DELETE.with(|slot| slot.borrow().clone()),
        Some(summary("file", false).id)
    );
    assert_eq!(
        app.state.search_items().len(),
        2,
        "首次 Delete 不删除任何行"
    );
    reset_delete_arm(&app);
    pointer_split_button(&app, &win);
    crate::text_file::contract_tests(&app);
    crate::text_file::foreground_settlement_contract_tests(&app);
}

fn verify_thumbnail_after_list_refresh(app: &App, win: &SearchWindow) {
    let storage = &app.core().image_storage;
    let image = storage
        .prepare_image(&[255, 0, 0, 255], 1, 1, None)
        .unwrap();
    let mut item = summary("image", false);
    item.image_path = Some(storage.store_prepared_image(&image).unwrap().image_path);
    thumbnails::evict(&item.id);
    app.state.set_search_items(vec![item.clone()]);
    build_rows(app);
    ensure_thumbnails(app, std::slice::from_ref(&item));
    build_rows(app); // 回调尚未消费时换过模型，完成后仍应补齐当前行。
    ensure_thumbnails(app, std::slice::from_ref(&item));
    assert!(!win.get_rows().row_data(0).unwrap().has_thumb);
    slint::Timer::single_shot(Duration::from_secs(1), || {
        slint::quit_event_loop().unwrap();
    });
    slint::run_event_loop_until_quit().unwrap();
    assert!(win.get_rows().row_data(0).unwrap().has_thumb);

    let mut next = item.clone();
    next.id.push_str("-next");
    thumbnails::evict(&next.id);
    app.state.set_search_items(vec![item.clone(), next.clone()]);
    build_rows(app);
    thumbnails::evict(&item.id); // 模拟另一批后台图片回填时淘汰已显示的缓存。
    ensure_thumbnails(app, std::slice::from_ref(&next));
    slint::Timer::single_shot(Duration::from_secs(1), || {
        slint::quit_event_loop().unwrap();
    });
    slint::run_event_loop_until_quit().unwrap();
    assert!(
        win.get_rows().row_data(0).unwrap().has_thumb,
        "回填另一张图片时保留已显示的缩略图"
    );
    assert!(win.get_rows().row_data(1).unwrap().has_thumb);
    thumbnails::evict(&item.id);
    thumbnails::evict(&next.id);
}

fn verify_query_queue(app: &App) {
    let mut state = QueryState::default();
    let request = |keyword, seq| SearchRequest {
        app: app.clone(),
        query: build_query(keyword, 0, 0, &[], 0, false),
        seq,
        cancel_epoch: seq,
        append: false,
        reload_filters: false,
    };
    assert!(state.enqueue(request("运行中", 1)).is_some());
    assert!(state.enqueue(request("已被替代", 2)).is_none());
    assert!(state.enqueue(request("最新", 3)).is_none());
    let next = state.finish_query().expect("仅派发最新的等待查询");
    assert_eq!(next.seq, 3);
    assert_eq!(next.query.keyword, "最新");

    assert!(state.enqueue(request("已关闭窗口", 4)).is_none());
    state.discard_pages();
    state.reset_session();
    assert!(state.enqueue(request("新会话", 5)).is_none());
    assert_eq!(state.finish_query().unwrap().seq, 5);

    assert!(state.enqueue(request("应被清掉", 6)).is_none());
    state.discard_pages();
    assert!(state.finish_query().is_none());
    assert!(state.enqueue(request("空闲时立即开始", 7)).is_some());
}

fn pointer_split_button(app: &App, win: &SearchWindow) {
    use slint::platform::{PointerEventButton, WindowEvent};

    let mut item = summary("file", false);
    item.content_preview = "D:\\文档\\项目设计说明.pdf".into();
    item.tags = vec!["工作".into(), "一个需要省略的长标签名称".into()];
    app.state
        .set_search_items(vec![summary("text", true), item]);
    build_rows(app);
    win.set_result_count(2);
    win.set_result_total(2);
    set_selected(app, 1);
    // 已构建的行目录和按钮悬浮提示也必须随保存更新，不能只更新 action-keys。
    let mut settings = app.state.current_settings();
    settings.session_keys.confirm = "Alt+Enter".into();
    settings.session_keys.confirm_as_file = "Shift+Enter".into();
    settings.session_keys.open_editor = "Ctrl+Shift+E".into();
    settings.session_keys.toggle_favorite = "Ctrl+Shift+D".into();
    settings.session_keys.delete_entry = "Ctrl+L".into();
    settings.session_keys.open_actions = "Ctrl+Shift+K".into();
    app.core().update_settings(settings).unwrap();
    refresh_copy(app);
    let row = win.get_rows().row_data(1).unwrap();
    assert_eq!(row.actions.row_data(0).unwrap().shortcut, "Alt+Enter");
    assert_eq!(row.actions.row_data(1).unwrap().shortcut, "Shift+Enter");
    let _ = win.window().take_snapshot().unwrap();

    let hint = Rc::new(RefCell::new(None));
    let hint_cb = hint.clone();
    win.on_button_hint(move |text, x, y| *hint_cb.borrow_mut() = Some((text.to_string(), x, y)));
    let hovered = Rc::new(Cell::new(-1));
    let hovered_cb = hovered.clone();
    win.on_row_hover(move |row, _, _| hovered_cb.set(row));
    let mut bounds = (i32::MAX, 0);
    for y in 100..380 {
        hovered.set(-1);
        win.window().dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(100.0, y as f32),
        });
        if hovered.get() == 1 {
            bounds.0 = bounds.0.min(y);
            bounds.1 = y;
        }
    }
    assert!(bounds.0 < bounds.1, "应找到文件行");
    let y = bounds.0 as f32 + 22.0;
    let (mut main, mut more) = (None, None);
    let mut hints = Vec::new();
    for x in 400..760 {
        win.window().dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(x as f32, y),
        });
        if let Some((text, x, y)) = hint.borrow_mut().take() {
            hints.push(text.clone());
            if text.starts_with("更多动作") {
                more = Some(slint::LogicalPosition::new(x, y - 17.0));
            } else if text.starts_with("粘贴为文件") {
                main = Some(slint::LogicalPosition::new(x, y - 17.0));
            }
        }
    }
    for expected in [
        "粘贴为文件（Alt+Enter）",
        "更多动作（Ctrl+Shift+K） · 粘贴为完整路径（Shift+Enter）",
        "编辑内容（Ctrl+Shift+E）",
        "收藏（Ctrl+Shift+D）",
        "删除条目（Ctrl+L）",
    ] {
        assert!(
            hints.iter().any(|hint| hint == expected),
            "缺少当前键位提示：{expected}；实际：{hints:?}"
        );
    }

    // 截获发布回调以避免写系统剪贴板，其余菜单路由使用真实 wire。
    let pasted = Rc::new(Cell::new(-1));
    let pasted_cb = pasted.clone();
    win.on_action_paste(move |row| pasted_cb.set(row));
    let clicked = Rc::new(Cell::new(false));
    let clicked_cb = clicked.clone();
    win.on_row_clicked(move |_| clicked_cb.set(true));
    for (position, dropdown) in [
        (main.expect("应找到直接粘贴区"), false),
        (more.expect("应找到下拉区"), true),
    ] {
        pasted.set(-1);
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
        assert!(!clicked.get(), "复合按钮不能触发行点击");
        assert_eq!(pasted.get(), if dropdown { -1 } else { 1 });
        assert_eq!(win.get_actions_menu_row(), if dropdown { 1 } else { -1 });
    }

    // 键盘呼出/收起更多动作菜单：绑定为 Ctrl+Shift+K；用真实按键派发验证
    close_actions_menu(app);
    win.set_action_keys(SearchActionKeys {
        open_actions: "K".into(),
        confirm: "Alt+Enter".into(),
        confirm_as_file: "Shift+Enter".into(),
        open_editor: "Ctrl+Shift+E".into(),
        toggle_favorite: "Ctrl+Shift+D".into(),
        dismiss: "Escape".into(),
        delete_entry: "Ctrl+L".into(),
    });
    let mut key_settings = app.state.current_settings();
    key_settings.session_keys.open_actions = "K".into();
    app.core().update_settings(key_settings).unwrap();
    set_selected(app, 1);
    win.invoke_blur_input();
    win.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "k".into() });
    win.window()
        .dispatch_event(WindowEvent::KeyReleased { text: "k".into() });
    assert_eq!(
        win.get_actions_menu_row(),
        1,
        "键盘按键应为当前选中行展开更多动作菜单"
    );
    win.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "k".into() });
    win.window()
        .dispatch_event(WindowEvent::KeyReleased { text: "k".into() });
    assert_eq!(win.get_actions_menu_row(), -1, "再按一次应收起更多动作菜单");

    // 暂停监听头部胶囊：同步 pause_monitoring，点击恢复监听立即落盘并更新搜索状态。
    let mut paused = app.state.current_settings();
    paused.pause_monitoring = true;
    app.core().update_settings(paused).unwrap();
    refresh_copy(app);
    assert!(win.get_monitoring_paused(), "暂停时搜索窗口应同步暂停状态");
    let _ = win.window().take_snapshot().unwrap();
    win.invoke_resume_monitoring_clicked();
    assert!(!win.get_monitoring_paused(), "点击恢复后暂停胶囊应隐藏");
    assert!(
        !app.core()
            .repository
            .load_settings()
            .unwrap()
            .pause_monitoring,
        "恢复监听须同步持久化"
    );
    // 还原自定义键位，避免影响后续测试期望
    let mut restore = app.state.current_settings();
    restore.session_keys.open_actions = "Ctrl+Shift+K".into();
    app.core().update_settings(restore).unwrap();
    refresh_copy(app);

    if std::env::var_os("FLOATPASTE_UI_SNAPSHOTS").is_some() {
        let dir = crate::ui_snapshot_dir();
        std::fs::create_dir_all(&dir).unwrap();
        for (name, theme) in [
            ("light", floatpaste_core::theme::ResolvedTheme::Light),
            ("dark", floatpaste_core::theme::ResolvedTheme::Dark),
        ] {
            let tokens = floatpaste_core::theme::derive_tokens("default", "", theme);
            crate::theme_bridge::reapply_theme(app, &tokens);
            for (state, menu) in [("split", false), ("menu", true), ("delete", false)] {
                close_actions_menu(app);
                reset_delete_arm(app);
                if state == "delete" {
                    request_delete(app, 1);
                }
                let _ = win.window().take_snapshot().unwrap();
                if menu {
                    slint::platform::update_timers_and_animations();
                    open_actions_menu(app, 1, 500.0, y + 22.0);
                    let _ = win.window().take_snapshot().unwrap();
                    std::thread::sleep(Duration::from_millis(180));
                    slint::platform::update_timers_and_animations();
                }
                let pixels = win.window().take_snapshot().unwrap();
                image::save_buffer(
                    dir.join(format!(
                        "paste-search-{state}-{name}-{}.png",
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
    reset_delete_arm(app);
    close_actions_menu(app);
    if std::env::var_os("FLOATPASTE_UI_SNAPSHOTS").is_some() {
        content_snapshots(app, win);
    }
}

fn content_snapshots(app: &App, win: &SearchWindow) {
    use floatpaste_core::domain::clip_item::TextKind;
    if let Ok(requested) = std::env::var("SLINT_SCALE_FACTOR") {
        let requested: f32 = requested.parse().unwrap();
        let actual = win.window().scale_factor();
        assert!(
            (actual - requested).abs() < 0.01,
            "快照缩放不符：请求 {requested}，实际 {actual}；需要逐档重新构建"
        );
        println!("搜索快照实际缩放：{actual}");
    }
    let mut items = Vec::new();
    for (kind, text, purpose) in [
        (
            "text",
            "发布检查完成，继续原来的输入任务 😀\n第二行保留在完整预览中。",
            TextKind::Plain,
        ),
        (
            "text",
            "FloatPaste — clipboard history, ready when you need it.",
            TextKind::Plain,
        ),
        (
            "text",
            "https://example.com/docs/floatpaste/very-long-path?language=zh-CN&view=preview",
            TextKind::Link,
        ),
        (
            "text",
            "C:\\Users\\设计师\\Documents\\FloatPaste\\release\\2026\\界面验收说明与交付清单.md",
            TextKind::Path,
        ),
        (
            "text",
            "fn main() {\n    println!(\"Hello, 浮贴 😀\");\n}",
            TextKind::Code,
        ),
        ("file", "SKILL.md\nreferences", TextKind::Plain),
        (
            "image",
            "FloatPaste 图标 · 512 × 512 · PNG",
            TextKind::Plain,
        ),
    ] {
        let mut item = summary(kind, false);
        item.id = format!("sample-{}", items.len());
        item.content_preview = floatpaste_core::services::clip_display::text_preview(text, purpose);
        item.text_kind = purpose;
        item.source_app = Some("一个很长的来源应用名称 Microsoft Visual Studio Code".into());
        item.created_at = "2026-10-24T08:00:00+08:00".into();
        item.tags = vec![
            "一个需要省略的长标签名称".into(),
            "工作".into(),
            "常用".into(),
            "验收".into(),
        ];
        item.is_favorited = items.len() == 2;
        if kind == "file" {
            item.file_count = 3;
            item.directory_count = 2;
        }
        items.push(item);
    }
    app.state.set_search_items(items);
    build_rows(app);
    let rows = win.get_rows();
    let mut image_row = rows.row_data(6).unwrap();
    image_row.has_thumb = true;
    let icon = image::load_from_memory(include_bytes!("../../assets/icon-512.png"))
        .unwrap()
        .into_rgba8();
    image_row.thumb = slint::Image::from_rgba8(slint::SharedPixelBuffer::clone_from_slice(
        icon.as_raw(),
        icon.width(),
        icon.height(),
    ));
    rows.set_row_data(6, image_row);
    win.set_result_count(7);
    win.set_result_total(7);
    win.window().set_size(slint::LogicalSize::new(780.0, 620.0));
    let dir = crate::ui_snapshot_dir();
    std::fs::create_dir_all(&dir).unwrap();
    for preset in floatpaste_core::theme::THEME_PRESET_IDS {
        for (name, mode) in [
            ("light", floatpaste_core::theme::ResolvedTheme::Light),
            ("dark", floatpaste_core::theme::ResolvedTheme::Dark),
        ] {
            crate::theme_bridge::reapply_theme(
                app,
                &floatpaste_core::theme::derive_tokens(preset, "", mode),
            );
            win.set_selected(2);
            let pixels = win.window().take_snapshot().unwrap();
            image::save_buffer(
                dir.join(format!(
                    "polish-search-{preset}-{name}-{}.png",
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

    // 彩色边框四边都应可见，实际渲染宽高比同时防止回退到 cover 裁切。
    let mut items = Vec::new();
    for (id, preview, width, height) in [
        ("landscape", "横图 · 四边完整，保持 2:1 比例", 160, 80),
        ("portrait", "竖图 · 四边完整，保持 1:2 比例", 80, 160),
    ] {
        let mut item = summary("image", false);
        item.id = id.into();
        item.content_preview = preview.into();
        item.image_width = Some(width);
        item.image_height = Some(height);
        items.push(item);
    }
    app.state.set_search_items(items);
    build_rows(app);
    let rows = win.get_rows();
    for (index, (width, height)) in [(160, 80), (80, 160)].into_iter().enumerate() {
        let pixels = image::RgbaImage::from_fn(width, height, |x, y| {
            if x < 8 || y < 8 || x >= width - 8 || y >= height - 8 {
                image::Rgba([230, 60, 70, 255])
            } else {
                image::Rgba([22, 142, 168, 255])
            }
        });
        let mut row = rows.row_data(index).unwrap();
        row.has_thumb = true;
        row.thumb = slint::Image::from_rgba8(slint::SharedPixelBuffer::clone_from_slice(
            pixels.as_raw(),
            width,
            height,
        ));
        rows.set_row_data(index, row);
    }
    win.set_result_count(2);
    win.set_result_total(2);
    win.set_selected(0);
    win.window().set_size(slint::LogicalSize::new(780.0, 270.0));
    for (name, mode) in [
        ("light", floatpaste_core::theme::ResolvedTheme::Light),
        ("dark", floatpaste_core::theme::ResolvedTheme::Dark),
    ] {
        crate::theme_bridge::reapply_theme(
            app,
            &floatpaste_core::theme::derive_tokens("default", "", mode),
        );
        let pixels = win.window().take_snapshot().unwrap();
        let mut bounds = Vec::new();
        for y in 0..pixels.height() {
            for x in 0..pixels.width() {
                let pixel = pixels.as_slice()[(y * pixels.width() + x) as usize];
                if pixel.r > 210 && pixel.g < 85 && pixel.b < 95 {
                    if bounds
                        .last()
                        .is_none_or(|b: &(u32, u32, u32, u32)| y > b.3 + 1)
                    {
                        bounds.push((x, y, x, y));
                    }
                    let b = bounds.last_mut().unwrap();
                    b.0 = b.0.min(x);
                    b.2 = b.2.max(x);
                    b.3 = y;
                }
            }
        }
        assert_eq!(bounds.len(), 2, "两张缩略图的边框应完整可见");
        for (index, (left, top, right, bottom)) in bounds.into_iter().enumerate() {
            let ratio = (right - left + 1) as f32 / (bottom - top + 1) as f32;
            let expected = if index == 0 { 2.0 } else { 0.5 };
            assert!(
                (ratio - expected).abs() < 0.2,
                "缩略图不能被裁为方形：{ratio}"
            );
        }
        image::save_buffer(
            dir.join(format!(
                "polish-search-images-{name}-{}.png",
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
