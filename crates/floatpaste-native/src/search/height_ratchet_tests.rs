//! 高度同步契约（docs/testing.md L2 层）：换词进入加载态时保持高度，
//! 每次读数消费收缩许可，结构性变化仍可收缩，首页落地同步读到终值。
//! 布局派生读数须先跑一次布局；未 show 的窗口在泵循环时不渲染，测试用
//! take_snapshot 强制布局。窗口未注册 on_heights_changed，非落地读数
//! 由测试显式调用 heights_changed，落地读数由产品代码完成。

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

fn applied_height() -> f32 {
    LAST_HEIGHT.with(Cell::get)
}

fn snapshot_content_height(win: &SearchWindow) -> f32 {
    let _ = win.window().take_snapshot().unwrap();
    win.get_list_content_height()
}

fn expected_height(win: &SearchWindow) -> f32 {
    let geo = win.global::<SearchGeometry>();
    let logical =
        (geo.get_height_slack() + win.get_chrome_height() + win.get_list_content_height())
            .min(geo.get_window_max_height());
    (logical * win.window().scale_factor()).round()
}

pub(crate) fn run() {
    let previous_last_height = applied_height();
    let previous_open_base_height = OPEN_BASE_HEIGHT.with(Cell::get);
    let previous_allow_shrink = ALLOW_SHRINK.with(Cell::get);

    let cleanup = TempDirGuard::new("floatpaste-height-ratchet");
    let dir = cleanup.0.clone();
    let db_path = dir.join("floatpaste.db");
    {
        let repository = SqliteRepository::new(&db_path).unwrap();
        for index in 0..80 {
            let item = NormalizeService::normalize_text(&format!("高度行 测试条目 {index}"), None)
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

    let max_height = win.global::<SearchGeometry>().get_window_max_height();
    let start_height = (max_height * win.window().scale_factor()).round();
    LAST_HEIGHT.with(|height| height.set(start_height));
    ALLOW_SHRINK.with(|flag| flag.set(false));

    reset_session_state(&app);
    run_query(&app);
    pump_query();
    assert!(!win.get_loading());
    assert!(snapshot_content_height(&win) > max_height);
    assert_eq!(applied_height(), start_height);

    win.set_keyword("高度行".into());
    run_changed_query(&app);
    assert!(win.get_loading());
    let loading_content_height = snapshot_content_height(&win);
    assert!(loading_content_height < max_height);
    heights_changed(&app);
    assert_eq!(applied_height(), start_height, "换词加载时保持高度");
    pump_query();
    assert!(!win.get_loading());
    assert!(win.get_rows().row_count() > 0);
    assert_eq!(applied_height(), start_height);

    // 模拟结构性变更已置许可、布局尚未读数时立即换词。
    sync_height();
    win.set_keyword("测试条目".into());
    run_changed_query(&app);
    assert!(win.get_loading());
    assert_eq!(snapshot_content_height(&win), loading_content_height);
    heights_changed(&app);
    assert_eq!(applied_height(), start_height, "加载态不沿用上一次许可");
    pump_query();
    assert!(!win.get_loading());
    assert!(win.get_rows().row_count() > 0);
    assert_eq!(applied_height(), start_height);

    // 目标仍在上限时也要消费许可。直接替换模型以绕开换词清许可。
    let rows = win.get_rows();
    sync_height();
    heights_changed(&app);
    win.set_rows(ModelRc::default());
    assert_eq!(snapshot_content_height(&win), loading_content_height);
    heights_changed(&app);
    assert_eq!(applied_height(), start_height, "等高读数已消费许可");

    sync_height();
    snapshot_content_height(&win);
    heights_changed(&app);
    assert_eq!(applied_height(), expected_height(&win));
    assert!(applied_height() < start_height, "结构性收缩应放行");
    win.set_rows(rows);
    assert!(snapshot_content_height(&win) > max_height);
    heights_changed(&app);
    assert_eq!(applied_height(), start_height, "增高无需收缩许可");

    // 空结果与加载占位同高。记录落地高度后再补布局读期望值。
    win.set_keyword("没有匹配的词".into());
    run_changed_query(&app);
    let empty_query_loading_height = snapshot_content_height(&win);
    heights_changed(&app);
    assert_eq!(applied_height(), start_height);
    pump_query();
    assert!(!win.get_loading());
    assert!(!win.get_load_failed());
    assert_eq!(win.get_rows().row_count(), 0);
    let empty_height = applied_height();
    assert!(empty_height < start_height, "空结果应在落地时收缩");
    assert_eq!(snapshot_content_height(&win), empty_query_loading_height);
    assert_eq!(empty_height, expected_height(&win));

    // 从空态高度起步，读到占位缓存会停在原处。先断言已应用高度。
    win.set_keyword("高度行".into());
    run_changed_query(&app);
    pump_query();
    assert!(!win.get_loading());
    assert!(win.get_rows().row_count() > 0);
    assert_eq!(applied_height(), start_height, "多行落地应读到终值");
    assert!(snapshot_content_height(&win) > max_height);

    invalidate_results(&app);
    let error_query_loading_height = snapshot_content_height(&win);
    heights_changed(&app);
    assert_eq!(applied_height(), start_height);
    let seq = QUERY.with(|state| state.borrow().seq);
    apply_first_page_error(&app, seq, "数据读取失败，请重试");
    assert!(win.get_load_failed());
    assert!(!win.get_loading());
    let error_height = applied_height();
    assert!(error_height < start_height, "失败态应在落地时收缩");
    assert_eq!(snapshot_content_height(&win), error_query_loading_height);
    assert_eq!(error_height, expected_height(&win));

    LAST_HEIGHT.with(|height| height.set(previous_last_height));
    OPEN_BASE_HEIGHT.with(|height| height.set(previous_open_base_height));
    ALLOW_SHRINK.with(|flag| flag.set(previous_allow_shrink));
}
