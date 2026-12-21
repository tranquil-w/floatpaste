//! 编辑后刷新契约（docs/testing.md L2 层）：编辑器内改标签经
//! refresh_after_editor 落到搜索窗——列表行与标签筛选 chips 都必须
//! 反映库中最新标签（bug 现场：chips 仅在会话打开时加载，新增标签
//! 要重开搜索窗才可见）。临时 SQLite 预置数据，不经系统剪贴板。由
//! l2_headless_ui_contracts 单线程串行调用（独立挂 #[test] 会与其他
//! UI 测试抢 Slint 平台线程绑定）。

use super::*;
use std::sync::Arc;

use floatpaste_core::repository::sqlite_repository::SqliteRepository;
use floatpaste_core::services::image_storage::ImageStorage;
use floatpaste_core::services::normalize_service::NormalizeService;
use floatpaste_core::services::tag_service::TagService;
use floatpaste_core::state::CoreState;

use crate::app_state::SharedState;

/// 单测试函数串行多段中的一段（见模块注释）
pub(crate) fn run() {
    let _cleanup = TempDirGuard::new("floatpaste-editor-refresh");
    let dir = _cleanup.0.clone();
    let db_path = dir.join("floatpaste.db");
    let item_id = {
        let repository = SqliteRepository::new(&db_path).unwrap();
        let item = NormalizeService::normalize_text("编辑后刷新用条目", None).unwrap();
        repository.save_text_item(&item).unwrap().id
    };
    let win = SearchWindow::new().expect("实例化搜索窗失败");
    win.window().set_size(slint::LogicalSize::new(780.0, 620.0));
    let editor_win = crate::EditorWindow::new().expect("实例化编辑窗失败");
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
        editor: editor_win.as_weak(),
        settings: Default::default(),
    };

    // 串行前段（scroll_reset_tests）在 thread_local QUERY 留下筛选
    // 状态；等价新会话打开前的重置，保证本段从干净查询态起步
    assert_eq!(
        app.core().repository.list_recent(10).unwrap().len(),
        1,
        "编辑刷新测试必须使用全新隔离库：{}",
        db_path.display()
    );
    reset_session_state(&app);

    // 提示随设置更新，不能继续显示编译时的默认键位。
    let mut settings = app.state.current_settings();
    settings.session_keys.confirm = "Alt+Enter".into();
    settings.session_keys.dismiss = "Ctrl+Escape".into();
    settings.session_keys.open_editor = "Ctrl+Shift+E".into();
    app.core().update_settings(settings).unwrap();
    refresh_copy(&app);
    assert_eq!(win.get_action_keys().confirm, "Alt+Enter");
    assert_eq!(win.get_action_keys().dismiss, "Ctrl+Escape");
    crate::editor::refresh_copy(&app);
    assert_eq!(
        editor_win
            .get_edit_key_parts()
            .iter()
            .map(|part| part.to_string())
            .collect::<Vec<_>>(),
        ["Ctrl", "Shift", "E"]
    );

    // 前置等价 bug 现场：搜索窗已建而 chips 未加载（编辑器路径不
    // 经过会话打开，无从加载）
    assert_eq!(win.get_tag_chips().row_count(), 0, "前置：chips 为空");

    // 编辑器内给条目加标签（生产路径：commit_tags → refresh_lists）
    TagService::set_item_tags(&app.core(), &item_id, &["新标签".to_string()]).unwrap();
    refresh_after_editor(&app);

    // 泵事件循环消费查询落地：行卡同步带出新标签
    let closer = thread::spawn(|| {
        thread::sleep(Duration::from_millis(1000));
        if let Err(error) = slint::quit_event_loop() {
            eprintln!("quit_event_loop 失败: {error:?}");
        }
    });
    let _ = slint::run_event_loop_until_quit();
    closer.join().unwrap();

    // 标签随同一请求落地，新标签无需重开窗口即可见
    let chips: Vec<String> = win
        .get_tag_chips()
        .iter()
        .map(|chip| chip.name.to_string())
        .collect();
    assert_eq!(
        chips,
        vec!["新标签".to_string()],
        "编辑后新标签应出现在筛选 chips"
    );

    assert_eq!(win.get_rows().row_count(), 1, "列表应重查到该条目");
    let row = win.get_rows().row_data(0).expect("首行应存在");
    assert_eq!(
        row.tags
            .iter()
            .map(|tag| tag.to_string())
            .collect::<Vec<_>>(),
        vec!["新标签".to_string()],
        "行卡应显示新标签"
    );
    // 旧分页失败不得清除新分页的加载态；当前请求失败则应正常结束加载。
    let seq = QUERY.with(|state| {
        let mut state = state.borrow_mut();
        state.fetching_next = true;
        state.seq
    });
    win.set_fetching_next(true);
    apply_page_error(&app, seq - 1);
    assert!(win.get_fetching_next());
    assert!(QUERY.with(|state| state.borrow().fetching_next));
    apply_page_error(&app, seq);
    assert!(!win.get_fetching_next());
    assert!(!QUERY.with(|state| state.borrow().fetching_next));
    crate::editor::load_error_tests::run(&app, &editor_win, &db_path, &item_id);
}
