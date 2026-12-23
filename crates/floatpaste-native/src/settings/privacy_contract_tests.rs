use super::*;
pub(crate) fn run() {
    let dir = std::env::temp_dir().join(format!(
        "floatpaste-privacy-ui-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let core = floatpaste_core::state::CoreState::new(
        floatpaste_core::repository::sqlite_repository::SqliteRepository::new(
            &dir.join("history.db"),
        )
        .unwrap(),
        floatpaste_core::services::image_storage::ImageStorage::new(dir.clone()).unwrap(),
        UserSetting::default(),
    );
    let win = SettingsWindow::new().unwrap();
    let editor_win = crate::EditorWindow::new().unwrap();
    let app = App {
        state: std::sync::Arc::new(crate::app_state::SharedState::new(core)),
        picker: Default::default(),
        tooltip: Default::default(),
        tray_menu: Default::default(),
        search: Default::default(),
        editor: editor_win.as_weak(),
        settings: win.as_weak(),
    };
    wire(&app);
    hydrate(&app, &win);
    assert_eq!(current_draft(&win).log_level, LogLevel::Debug);
    win.invoke_log_level_selected(1);
    win.invoke_secondary_plain_selected(1);
    win.invoke_secondary_rich_selected(2);
    win.invoke_secondary_link_selected(1);
    win.invoke_secondary_path_selected(1);
    win.invoke_secondary_image_selected(2);
    win.invoke_secondary_file_selected(3);
    let expected = SecondaryPasteDefaults {
        plain_text: PasteMode::TextFile,
        rich_text: PasteMode::TextFile,
        link: Some(PasteMode::OpenInBrowser),
        path: Some(PasteMode::RevealInFolder),
        image: PasteMode::ImageFile,
        file: PasteMode::RevealInFolder,
    };
    assert_eq!(current_draft(&win).secondary_paste, expected);
    stop_save_timer();
    app.core().update_settings(current_draft(&win)).unwrap();
    assert_eq!(
        app.core().repository.load_settings().unwrap().log_level,
        LogLevel::Warn
    );
    assert_eq!(
        app.core()
            .repository
            .load_settings()
            .unwrap()
            .secondary_paste,
        expected
    );
    win.set_secondary_plain(0);
    win.set_secondary_rich(0);
    win.set_secondary_link(0);
    win.set_secondary_path(0);
    win.set_log_level(3);
    hydrate(&app, &win);
    assert_eq!(current_draft(&win).log_level, LogLevel::Warn);
    assert_eq!(current_draft(&win).secondary_paste, expected);
    let item = floatpaste_core::services::history_service::HistoryService::ingest_text(
        app.core(),
        "隐私清除测试",
        None,
    )
    .unwrap()
    .unwrap();
    // 暂停单独持久化，不能被其他设置的冲突阻塞，也不吞掉草稿。
    win.set_search_shortcut(win.get_shortcut());
    assert!(shortcut_conflict(&win));
    win.invoke_pause_monitoring_toggled(true);
    assert!(
        app.core()
            .repository
            .load_settings()
            .unwrap()
            .pause_monitoring
    );
    assert!(win.get_pause_monitoring());
    win.invoke_pause_for_minutes(5);
    let timed = app.core().repository.load_settings().unwrap();
    assert!(timed.pause_monitoring);
    assert!(timed.pause_until_unix.unwrap() > now_seconds());
    assert_eq!(current_draft(&win).pause_until_unix, timed.pause_until_unix);
    assert!(shortcut_conflict(&win), "定时暂停不能覆盖未保存的草稿");
    win.invoke_pause_for_minutes(30);
    assert!(app.state.current_settings().pause_until_unix > timed.pause_until_unix);
    win.invoke_pause_monitoring_toggled(false);
    assert_eq!(app.state.current_settings().pause_until_unix, None);
    assert!(PAUSE_TIMER.with(|slot| slot.borrow().is_none()));
    resume_pause_timer(&app);
    assert!(!win.get_pause_monitoring());
    // 从已过期的落盘设置启动，立即恢复并清除截止时间。
    let mut expired = timed;
    expired.pause_until_unix = Some(now_seconds().saturating_sub(1));
    app.core().update_settings(expired).unwrap();
    resume_pause_timer(&app);
    assert!(!app.state.current_settings().pause_monitoring);
    assert_eq!(
        app.core()
            .repository
            .load_settings()
            .unwrap()
            .pause_until_unix,
        None
    );
    // 用短截止时间走生产计时器，验证真实回调及隐私代际切换。
    save_monitoring_pause(&app, true, Some(now_seconds() + 1));
    let generation = app.core().privacy_generation();
    slint::Timer::single_shot(Duration::from_millis(1400), || {
        slint::quit_event_loop().unwrap()
    });
    slint::run_event_loop_until_quit().unwrap();
    assert!(!win.get_pause_monitoring());
    assert!(app.core().privacy_generation() > generation);
    assert!(PAUSE_TIMER.with(|slot| slot.borrow().is_none()));
    assert!(
        !app.core()
            .repository
            .load_settings()
            .unwrap()
            .pause_monitoring
    );
    hydrate(&app, &win);
    win.invoke_clear_history_requested();
    assert!(win.get_clear_history_dialog_open());
    assert_eq!(
        app.core().repository.list_recent(10).unwrap().len(),
        1,
        "只打开确认框不得清除数据"
    );
    win.set_clear_history_dialog_open(false);
    win.invoke_clear_history_confirmed();
    assert_eq!(
        app.core().repository.list_recent(10).unwrap().len(),
        1,
        "确认框关闭时回调不得清除数据"
    );
    app.state
        .set_editor_session(Some(crate::app_state::EditorSession {
            item_id: item.id,
            ..Default::default()
        }));
    editor_win.set_saved_text("原文".into());
    editor_win.set_draft_text("未保存草稿".into());
    win.invoke_clear_history_requested();
    assert!(!win.get_clear_history_dialog_open());
    assert_eq!(editor_win.get_draft_text(), "未保存草稿");
    app.state.set_editor_session(None);
    win.invoke_clear_history_requested();
    win.invoke_clear_history_confirmed();
    assert!(win.get_clear_history_busy());
    crate::editor::open_from_picker(&app, "清除期间不得开启编辑".into());
    assert!(
        app.state.editor_session().is_none(),
        "清除期间的新编辑请求必须取消"
    );
    let weak = win.as_weak();
    let timer = slint::Timer::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(20),
        move || {
            if std::time::Instant::now() >= deadline
                || weak
                    .upgrade()
                    .is_none_or(|win| !win.get_clear_history_busy())
            {
                let _ = slint::quit_event_loop();
            }
        },
    );
    let _ = slint::run_event_loop_until_quit();
    timer.stop();
    assert!(!win.get_clear_history_busy(), "清除结果应回到事件循环");
    assert!(app.core().repository.list_recent(10).unwrap().is_empty());
    assert!(win.get_privacy_notice().contains("历史已清除"));
    assert_eq!(editor_win.get_draft_text(), "");
    drop(app);
    drop(win);
    drop(editor_win);
    std::fs::remove_dir_all(dir).unwrap();
}
