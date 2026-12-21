//! 搜索列表回顶契约（docs/testing.md L2 层）：深滚动位上发起任何
//! 新查询，视口必须回顶——Flickable 不随内容收缩钳制旧偏移，空
//! 态/短结果会整体落在视口外。使用临时 SQLite；只有沙盒中的换词
//! 防抖断言读取系统剪贴板。由 l2_headless_ui_contracts 单线程串行调用（独立挂
//! #[test] 会与其他 UI 测试抢 Slint 平台线程绑定）。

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

/// 单测试函数串行多段中的一段（见模块注释）
pub(crate) fn run() {
    // 临时库预置文本条目：图片筛选下恒为空 → 空态可稳定复现
    let _cleanup = TempDirGuard::new("floatpaste-scroll");
    let dir = _cleanup.0.clone();
    let db_path = dir.join("floatpaste.db");
    {
        let repository = SqliteRepository::new(&db_path).unwrap();
        for index in 0..10 {
            let item = NormalizeService::normalize_text(&format!("滚动行 {index}"), None).unwrap();
            repository.save_text_item(&item).unwrap();
        }
    }
    // 装配：真实 core（临时库）+ 仅搜索窗接线的 App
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

    // 手工注入行模型，等价一次查询落地后的满列表（60 行必超一屏）
    let rows: Vec<SearchRow> = (0..60)
        .map(|index| SearchRow {
            ordinal: 0,
            id: format!("row-{index}").into(),
            preview: format!("条目 {index}").into(),
            preview_two_lines: false,
            kind: 0,
            has_html: false,
            is_code: false,
            purpose_label: "".into(),
            source_app: "".into(),
            time_text: "".into(),
            meta: "".into(),
            favorited: false,
            has_thumb: false,
            thumb: Default::default(),
            tags: Default::default(),
            tag_more: 0,
            actions: Default::default(),
            secondary_label: "".into(),
        })
        .collect();
    win.set_rows(ModelRc::new(Rc::new(VecModel::from(rows))));
    win.set_loading(false);
    // 60 行（行高 ≥44px）内容远超 620px 视口，深滚动位真实可达。
    // 不在此断言 content-height：无事件循环时布局 pass 未跑，读数
    // 停留在注入前的空内容布局（陈旧读数坑见 docs/testing.md）

    // 深滚动位（等价滚动条拖到列表深处；Flickable 偏移赋值即生效）
    win.invoke_set_list_scroll_y(-1200.0);
    assert!(
        win.get_list_scroll_y() < 0.0,
        "程序性深滚动应生效，视口在内容深处"
    );

    // 发起筛选查询：回顶信号同步递增（changed 守卫由事件循环调度，
    // 生产环境循环常驻、一帧内生效）
    let generation_before = win.get_scroll_generation();
    filter_selected(&app, 3); // 图片筛选，库中全是文本 → 必空
    assert_eq!(
        win.get_scroll_generation(),
        generation_before + 1,
        "新查询发起应递增回顶信号"
    );

    // 泵事件循环：消费回顶守卫（content-y=0）与查询落地（行集清空、
    // 空态为「清除筛选」）
    pump_query();

    assert_eq!(win.get_rows().row_count(), 0, "图片筛选下应无结果");
    assert_eq!(win.get_empty_action(), 2, "空态动作应为「清除筛选」");
    assert_eq!(
        win.get_list_scroll_y(),
        0.0,
        "深滚动位上的空态视口必须回顶（bug 现场：清除筛选按钮不可见）"
    );

    let link = NormalizeService::normalize_text("https://example.com/favorite", None).unwrap();
    let link_id = app.core().repository.save_text_item(&link).unwrap().id;
    app.core().repository.set_favorited(&link_id, true).unwrap();
    filter_selected(&app, 2);
    text_kind_selected(&app, 2);
    filter_selected(&app, 1);
    pump_query();
    assert!(win.get_favorited_only());
    assert_eq!(win.get_active_filter(), 2);
    assert_eq!(win.get_active_text_kind(), 2);
    assert_eq!(win.get_rows().row_count(), 1);
    assert_eq!(win.get_rows().row_data(0).unwrap().id.as_str(), link_id);

    // 暂时移开隔离库中的标签关联表，让同条件刷新在已有可用行时真实读取失败。
    let fixture = rusqlite::Connection::open(&db_path).unwrap();
    fixture
        .execute_batch("ALTER TABLE clip_item_tags RENAME TO unavailable_clip_item_tags")
        .unwrap();
    run_query(&app);
    pump_query();
    assert!(win.get_load_failed(), "已有结果时读取失败也应呈现失败状态");
    assert!(!win.get_loading());
    assert_eq!(win.get_rows().row_count(), 0);
    assert!(
        app.state.search_item_at(0).is_none(),
        "旧行不得继续接受上屏"
    );

    fixture
        .execute_batch("ALTER TABLE unavailable_clip_item_tags RENAME TO clip_item_tags")
        .unwrap();
    wire(&app);
    win.invoke_retry_clicked();
    pump_query();
    assert!(!win.get_load_failed());
    assert_eq!(win.get_rows().row_data(0).unwrap().id.as_str(), link_id);

    if std::env::var("USERNAME").is_ok_and(|name| name.eq_ignore_ascii_case("WDAGUtilityAccount")) {
        verify_keyword_edit_does_not_publish_old_result(&app, &win);
        pump_query();
        assert!(!win.get_loading(), "防抖到期后应加载新关键词的结果");
        assert!(!win.get_load_failed());
        assert_eq!(win.get_rows().row_count(), 0, "新关键词没有匹配条目");
        clear_keyword(&app);
        pump_query();
        assert_eq!(win.get_rows().row_data(0).unwrap().id.as_str(), link_id);
    }
    let model = win.get_rows();
    toggle_favorite(&app, 0);
    assert_eq!(model.row_count(), 0, "收藏视图应原地移除");
    assert_eq!(
        win.get_rows().row_count(),
        0,
        "组合收藏视图中取消收藏应立即移除条目"
    );

    // 不泵循环，保证旧查询的回调还未消费，并让第二个请求进入等待位。
    win.set_keyword("旧请求".into());
    run_changed_query(&app);
    clear_keyword(&app);
    hide(&app, false);
    reset_session_state(&app);
    win.set_keyword("favorite".into());
    run_changed_query(&app);
    pump_query();
    assert!(!win.get_loading());
    assert!(!win.get_load_failed());
    assert_eq!(win.get_rows().row_count(), 1, "重开后只呈现新会话查询");
    assert_eq!(win.get_rows().row_data(0).unwrap().id.as_str(), link_id);
}

fn verify_keyword_edit_does_not_publish_old_result(app: &App, win: &SearchWindow) {
    use floatpaste_core::platform::windows::clipboard_formats::{
        clipboard_sequence, ClipboardSnapshot,
    };

    let restore = ClipboardSnapshot::capture(true).expect("沙盒剪贴板应可快照");
    app.core().set_session_locked(false).unwrap();
    let old_seq = QUERY.with(|state| state.borrow().seq);
    let old_item = app.state.search_item_at(0).expect("应已选中旧结果");
    let prior_sequence = clipboard_sequence();
    win.set_keyword("新关键词".into());
    win.invoke_keyword_edited("新关键词".into());
    // 在防抖期间交付仍在途的旧响应，覆盖旧行恢复后再按 Enter 的竞态。
    apply_page(
        app,
        SearchResult {
            items: vec![old_item],
            total: 1,
            offset: 0,
            limit: PAGE_SIZE,
        },
        old_seq,
        false,
    );
    // 两次回调之间不泵事件循环，锁定防抖期间的 Enter 路径。
    win.invoke_key_paste(false);
    let sequence_after = clipboard_sequence();
    let actual = ClipboardSnapshot::capture(true);
    restore.restore(None, None).expect("应恢复沙盒剪贴板");
    assert_eq!(
        sequence_after,
        prior_sequence,
        "换词期间不得发布旧条目，实际剪贴板 {:?}",
        actual.unwrap().text()
    );
    eprintln!("搜索换词防抖期间未发布旧结果");
}
