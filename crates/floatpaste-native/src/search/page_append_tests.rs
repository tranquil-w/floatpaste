//! 搜索分页契约（docs/testing.md L2 层）：原地追加、模型不匹配时重建、
//! 选中按 id 恢复与回落，以及末页停止加载。整体替换模型会让 Slint 销毁
//! 并重建所有行卡片，模型指针不变是此项性能机制的自动化检查。
//! 由 l2_headless_ui_contracts 在同一线程串行调用。

use super::*;
use std::sync::Arc;

use floatpaste_core::repository::sqlite_repository::SqliteRepository;
use floatpaste_core::services::image_storage::ImageStorage;
use floatpaste_core::services::normalize_service::NormalizeService;
use floatpaste_core::state::CoreState;

use crate::app_state::SharedState;

fn pump_query() {
    let closer = thread::spawn(|| {
        thread::sleep(Duration::from_secs(1));
        slint::quit_event_loop().unwrap();
    });
    let _ = slint::run_event_loop_until_quit();
    closer.join().unwrap();
}

fn verify_batch_publication(app: &App, win: &SearchWindow, ids: [String; 2]) {
    use floatpaste_core::platform::windows::clipboard_formats::ClipboardSnapshot;
    let previous = ActiveAppResolver::current_foreground_hwnd();
    let target = SearchWindow::new().unwrap();
    for window in [&target, win] {
        window
            .window()
            .set_position(PhysicalPosition::new(-32000, -32000));
        window.show().unwrap();
    }
    pump_query();
    let owner = win32_ext::window_hwnd(win).unwrap();
    let receiver = win32_ext::window_hwnd(&target).unwrap();
    app.state.search_hwnd.store(owner, Ordering::SeqCst);
    app.core().set_session_locked(false).unwrap();
    let restore = ClipboardSnapshot::capture(true).unwrap();
    let texts = ids.map(|id| {
        app.core()
            .repository
            .get_item_detail(&id)
            .unwrap()
            .full_text
    });
    // 目标缺失时仍可验证真实发布与失败保留，再向独立的屏外输入控件注入。
    win.invoke_batch_toggle();
    win.invoke_row_clicked(1);
    win.invoke_row_clicked(0);
    assert_eq!(win.get_batch_count(), 2);
    if ActiveAppResolver::force_foreground_window(owner) {
        win.invoke_batch_paste(true);
        pump_query();
        let merged = ClipboardSnapshot::capture(true).unwrap().text();
        assert_eq!(merged, Some(format!("{}\r\n{}", texts[1], texts[0])));
        assert_eq!(win.get_batch_count(), 2);
        assert!(!win.get_batch_busy());
        for (i, text) in texts.iter().rev().enumerate() {
            target.set_keyword("".into());
            target.invoke_focus_input();
            assert!(ActiveAppResolver::force_foreground_window(owner));
            app.state.begin_search_activation();
            app.state
                .set_search_session(crate::app_state::SearchSession {
                    session_id: crate::app_state::next_session_id(),
                    target_window_hwnd: Some(receiver),
                });
            win.invoke_batch_paste(false);
            win.invoke_batch_paste(false);
            pump_query();
            assert_eq!(target.get_keyword().as_str(), text);
            assert_eq!(win.get_batch_count(), 1 - i as i32);
        }
        assert!(!win.get_batching());
        eprintln!("多选合并发布、失败保留与连续两次目标输入通过");
    } else {
        crate::batch::clear(app);
        eprintln!("无可控交互前台，跳过多选发布与连续输入");
    }
    restore.restore(None, None).unwrap();
    if let Some(hwnd) = previous {
        let _ = ActiveAppResolver::restore_foreground_window(hwnd);
    }
}

fn assert_rows_match_cache(app: &App, win: &SearchWindow) {
    let rows = win.get_rows();
    let items = app.state.search_items();
    assert_eq!(rows.row_count(), items.len());
    for (index, (row, item)) in rows.iter().zip(&items).enumerate() {
        assert_eq!(row.id.as_str(), item.id, "第 {index} 行应与缓存对应");
    }
    assert_eq!(win.get_result_count(), items.len() as i32);
}

fn assert_same_model(win: &SearchWindow, before: ModelRc<SearchRow>) {
    let before: Rc<dyn Model<Data = SearchRow>> = before.try_into().unwrap();
    let after: Rc<dyn Model<Data = SearchRow>> = win.get_rows().try_into().unwrap();
    assert!(
        std::ptr::eq(Rc::as_ptr(&before), Rc::as_ptr(&after)),
        "追加应保留窗口现有的行模型"
    );
}

pub(crate) fn run() {
    let cleanup = TempDirGuard::new("floatpaste-page-append");
    let dir = cleanup.0.clone();
    let db_path = dir.join("floatpaste.db");
    {
        let repository = SqliteRepository::new(&db_path).unwrap();
        for index in 0..250 {
            let item = NormalizeService::normalize_text(
                &format!("分页行 {index}"),
                Some(
                    if index % 2 == 0 {
                        "alpha.exe"
                    } else {
                        "beta.exe"
                    }
                    .into(),
                ),
            )
            .unwrap();
            repository.save_text_item(&item).unwrap();
        }
    }
    let win = SearchWindow::new().expect("实例化搜索窗失败");
    win.window().set_size(slint::LogicalSize::new(780.0, 620.0));
    let repository = SqliteRepository::new(&db_path).unwrap();
    let core = CoreState::new(
        repository,
        ImageStorage::new(dir).unwrap(),
        UserSetting::default(),
    );
    let app = App {
        state: Arc::new(SharedState::new(core)),
        picker: Default::default(),
        tooltip: Default::default(),
        tray_menu: Default::default(),
        search: win.as_weak(),
        editor: Default::default(),
        settings: Default::default(),
    };

    reset_session_state(&app);
    run_query(&app);
    pump_query();
    assert_eq!(win.get_rows().row_count(), 50);
    assert!(win.get_has_next_page());

    set_selected(&app, 7);
    let model = win.get_rows();
    let first_page_ids: Vec<_> = model.iter().map(|row| row.id).collect();
    wire(&app);
    let fixture = rusqlite::Connection::open(&db_path).unwrap();
    fixture
        .execute_batch("ALTER TABLE clip_item_tags RENAME TO missing_links")
        .unwrap();
    fetch_next(&app);
    pump_query();
    assert!(win.get_page_failed());
    assert!(!win.get_load_failed());
    assert_eq!(win.get_selected(), 7);
    assert_eq!(win.get_rows().row_count(), 50);
    win.invoke_near_bottom();
    assert!(!win.get_fetching_next());
    fixture
        .execute_batch("ALTER TABLE missing_links RENAME TO clip_item_tags")
        .unwrap();
    win.invoke_retry_clicked();
    assert!(!win.get_page_failed());
    assert!(win.get_fetching_next());
    pump_query();
    assert_same_model(&win, model);
    assert_eq!(win.get_rows().row_count(), 100);
    let retained_ids: Vec<_> = win.get_rows().iter().take(50).map(|row| row.id).collect();
    assert_eq!(retained_ids, first_page_ids);
    assert_rows_match_cache(&app, &win);
    assert_eq!(win.get_result_count(), 100);
    assert_eq!(win.get_selected(), 7);
    assert!(!win.get_fetching_next());

    let fake_rows: Vec<_> = (0..3)
        .map(|index| SearchRow {
            ordinal: 0,
            id: format!("fake-row-{index}").into(),
            ..SearchRow::default()
        })
        .collect();
    win.set_rows(ModelRc::new(VecModel::from(fake_rows)));
    fetch_next(&app);
    pump_query();
    assert_eq!(win.get_rows().row_count(), 150);
    assert_rows_match_cache(&app, &win);
    for row in win.get_rows().iter().take(3) {
        assert!(!row.id.as_str().starts_with("fake-row-"));
    }

    win.set_rows(ModelRc::default());
    fetch_next(&app);
    pump_query();
    assert_eq!(win.get_rows().row_count(), 200);
    assert_rows_match_cache(&app, &win);

    let model = win.get_rows();
    SELECTED_ID.with(|slot| *slot.borrow_mut() = Some("missing-page-append-id".into()));
    fetch_next(&app);
    pump_query();
    assert_same_model(&win, model.clone());
    assert_eq!(win.get_rows().row_count(), 250);
    assert_eq!(win.get_selected(), 0);
    let selected_id = SELECTED_ID.with(|slot| slot.borrow().clone());
    assert_eq!(selected_id, app.state.search_item_at(0).map(|item| item.id));
    assert!(!win.get_has_next_page());

    fetch_next(&app);
    assert!(!win.get_fetching_next());
    assert_eq!(win.get_rows().row_count(), 250);

    win.invoke_batch_toggle();
    assert!(win.get_batching());
    for i in [202, 1, 7, 1] {
        assert!(crate::batch::select(&app, i));
    }
    assert_same_model(&win, model.clone());
    assert_eq!(win.get_batch_count(), 2);
    assert_eq!(model.row_data(202).unwrap().ordinal, 1);
    assert_eq!(model.row_data(7).unwrap().ordinal, 2);
    let ids = [202, 7].map(|i| app.state.search_item_at(i).unwrap().id);
    let repo = &app.core().repository;
    let merged = crate::batch::merge_text(repo, &ids, || true).unwrap();
    assert_eq!(
        merged.full_text,
        ids.each_ref()
            .map(|id| repo.get_item_detail(id).unwrap().full_text)
            .join("\r\n")
    );
    assert!(matches!(
        crate::batch::merge_text(repo, &ids, || false),
        Err(floatpaste_core::domain::error::AppError::OperationCancelled)
    ));
    build_rows(&app);
    assert_eq!(win.get_rows().row_data(202).unwrap().ordinal, 1);
    crate::batch::remove(&app, &ids[0]);
    assert_eq!(win.get_rows().row_data(7).unwrap().ordinal, 1);
    win.invoke_batch_toggle();
    assert_eq!(win.get_batch_count(), 0);

    // 末行图片未经过首页预取，进入视口后应由 Slint 行主动请求。
    let storage = &app.core().image_storage;
    let image = storage
        .prepare_image(&[255, 0, 0, 255], 1, 1, None)
        .unwrap();
    let mut items = app.state.search_items();
    let last = items.last_mut().unwrap();
    last.r#type = "image".into();
    last.image_path = Some(storage.store_prepared_image(&image).unwrap().image_path);
    app.state.begin_search_activation();
    app.state.set_search_items(items);
    build_rows(&app);
    let model = win.get_rows();
    let _ = win.window().take_snapshot().unwrap();
    assert!(!model.row_data(249).unwrap().has_thumb);
    win.invoke_set_list_scroll_y(-win.get_list_content_height() + 320.0);
    let _ = win.window().take_snapshot().unwrap();
    pump_query();
    assert!(model.row_data(249).unwrap().has_thumb);
    assert_same_model(&win, model);
    app.state.end_search_activation();

    // 把末页的条目提到首页，取消收藏后应重新划分页边界。
    win.set_keyword("分页行".into());
    run_changed_query(&app);
    pump_query();
    let mut query = build_query("分页行", 0, 0, &[], 200, false);
    let id = app.core().repository.search(query.clone()).unwrap().items[0]
        .id
        .clone();
    app.core().repository.set_favorited(&id, true).unwrap();
    run_query(&app);
    pump_query();
    assert_eq!(app.state.search_item_at(0).unwrap().id, id);
    set_selected(&app, 2);
    let anchor = app.state.search_item_at(2).unwrap().id;
    toggle_favorite(&app, 0);
    pump_query();
    assert_eq!(
        app.state
            .search_item_at(win.get_selected() as usize)
            .unwrap()
            .id,
        anchor
    );
    fetch_next(&app);
    pump_query();
    query.offset = 0;
    query.limit = 100;
    let expected = app.core().repository.search(query).unwrap().items;
    assert_eq!(
        app.state
            .search_items()
            .iter()
            .map(|item| &item.id)
            .collect::<Vec<_>>(),
        expected.iter().map(|item| &item.id).collect::<Vec<_>>()
    );

    app.core()
        .repository
        .set_item_tags(&id, &["目标".into()])
        .unwrap();
    fixture
        .execute_batch("ALTER TABLE tags RENAME TO missing_tags")
        .unwrap();
    apply_preset_filter(&app, vec!["目标".into()]);
    assert!(win.get_loading());
    assert!(!win.get_load_failed());
    pump_query();
    assert!(win.get_load_failed());
    assert!(win.get_load_error_text().contains("标签"));
    assert_eq!(app.state.search_item_count(), 0);
    fixture
        .execute_batch("ALTER TABLE missing_tags RENAME TO tags")
        .unwrap();
    win.invoke_retry_clicked();
    pump_query();
    assert_eq!(win.get_active_tag_count(), 1);
    assert_eq!(app.state.search_item_count(), 1);
    assert_eq!(app.state.search_item_at(0).unwrap().id, id);
    // 两次预置间不泵事件，第一份词汇及筛选均不得写回。
    apply_preset_filter(&app, vec!["目标".into()]);
    apply_preset_filter(&app, vec!["已删除".into()]);
    pump_query();
    assert_eq!(win.get_active_tag_count(), 0);
    assert_eq!(win.get_result_total(), 250);

    let model = win.get_rows();
    set_selected(&app, 3);
    let anchor = app.state.search_item_at(3).unwrap().id;
    let first = app.state.search_item_at(0).unwrap();
    toggle_favorite(&app, 0);
    assert_same_model(&win, model.clone());
    assert_eq!(model.row_data(0).unwrap().favorited, !first.is_favorited);
    assert_eq!(
        app.state.search_item_at(0).unwrap().is_favorited,
        !first.is_favorited
    );
    perform_delete(&app, &first.id);
    assert_same_model(&win, model);
    assert_rows_match_cache(&app, &win);
    assert_eq!(win.get_result_total(), 249);
    assert_eq!(win.get_selected(), 2);
    assert_eq!(app.state.search_item_at(2).unwrap().id, anchor);
    perform_delete(&app, &anchor);
    assert_eq!(win.get_selected(), 0);
    assert_eq!(win.get_rows().row_count(), 48);
    assert_rows_match_cache(&app, &win);
    app.state.begin_search_activation();
    assert!(win.get_can_undo_delete());
    win.invoke_undo_delete();
    pump_query();
    assert!(!win.get_can_undo_delete());
    assert_eq!(win.get_result_total(), 249);
    assert!(app.core().repository.item_exists(&anchor).unwrap());
    assert!(!app.core().repository.item_exists(&first.id).unwrap());
    assert_eq!(win.get_source_apps().row_count(), 2);
    win.invoke_source_toggled("alpha.exe".into());
    pump_query();
    let expected = 125 - i32::from(first.source_app.as_deref() == Some("alpha.exe"));
    assert_eq!(win.get_result_total(), expected);
    fetch_next(&app);
    pump_query();
    assert_eq!(app.state.search_item_count(), 100);
    assert!(app
        .state
        .search_items()
        .iter()
        .all(|item| item.source_app.as_deref() == Some("alpha.exe")));
    win.set_keyword("分页行".into());
    filter_selected(&app, 2);
    pump_query();
    assert_eq!(win.get_result_total(), expected);
    win.invoke_clear_filters();
    pump_query();
    assert!(win.get_active_source().is_empty());
    assert_eq!(win.get_result_total(), 249);
    assert_eq!(win.get_keyword(), "分页行");
    let ids = [0, 1].map(|i| app.state.search_item_at(i).unwrap().id);
    let paths = vec![r"C:\测试 1.txt".to_string(), r"C:\测试 2.txt".to_string()];
    let files = repo
        .save_file_item(&NormalizeService::normalize_files(paths.clone(), 0, None, None).unwrap())
        .unwrap();
    let mixed =
        crate::batch::merge_text(repo, &[files.id.clone(), ids[1].clone()], || true).unwrap();
    assert_eq!(mixed.r#type, "text");
    assert_eq!(
        mixed.full_text,
        format!(
            "{}\r\n{}",
            paths.join("\r\n"),
            repo.get_item_detail(&ids[1]).unwrap().full_text
        )
    );
    assert!(mixed.file_paths.is_empty() && mixed.html_bytes.is_none());
    verify_batch_publication(&app, &win, ids);
    app.state.end_search_activation();
}
