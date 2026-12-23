use std::{fs, path::PathBuf};

use chrono::{Duration, Utc};
use rusqlite::params;

use super::super::settings::PICKER_WINDOW_STATE_KEY;
use super::mapping::bool_to_i64;
use super::SqliteRepository;
use crate::domain::{
    clip_item::{
        NewClipFileItem, NewClipImageItem, NewClipTextItem, NormalizedClipFile,
        NormalizedClipImage, NormalizedClipText, SearchFilters, SearchQuery, SearchSort, TextKind,
    },
    settings::StoredWindowPosition,
};
use crate::services::normalize_service::{space_cjk_text, NormalizeService};

mod fts_tests;
mod migration_tests;
mod search_tests;
mod tag_and_retention_tests;

const LEGACY_SCHEMA_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS clip_items (
  id TEXT PRIMARY KEY,
  type TEXT NOT NULL,
  full_text TEXT NOT NULL,
  preview_text TEXT NOT NULL,
  search_text TEXT NOT NULL,
  source_app TEXT NULL,
  is_favorited INTEGER NOT NULL DEFAULT 0,
  hash TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  last_used_at INTEGER NULL,
  deleted_at INTEGER NULL
);

CREATE INDEX IF NOT EXISTS idx_clip_items_created_at ON clip_items(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_clip_items_last_used_at ON clip_items(last_used_at DESC);
CREATE INDEX IF NOT EXISTS idx_clip_items_hash ON clip_items(hash);
CREATE INDEX IF NOT EXISTS idx_clip_items_source_app ON clip_items(source_app);

CREATE VIRTUAL TABLE IF NOT EXISTS clip_items_fts USING fts5(
  item_id UNINDEXED,
  full_text,
  search_text,
  source_app
);

CREATE TABLE IF NOT EXISTS settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS excluded_apps (
  executable_name TEXT PRIMARY KEY
);
"#;

fn temp_db_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "floatpaste-repository-test-{}.db",
        uuid::Uuid::new_v4()
    ))
}

fn seed_item(
    repository: &SqliteRepository,
    id: &str,
    preview: &str,
    created_at: i64,
    last_used_at: Option<i64>,
    is_favorited: bool,
) {
    let connection = repository.connection.lock().unwrap();
    connection
        .execute(
            "INSERT INTO clip_items(
                id, type, full_text, preview_text, search_text, source_app,
                is_favorited, hash, created_at, updated_at, last_used_at, deleted_at
            ) VALUES(?1, 'text', ?2, ?2, ?2, NULL, ?3, ?4, ?5, ?5, ?6, NULL)",
            rusqlite::params![
                id,
                preview,
                bool_to_i64(is_favorited),
                format!("hash-{id}"),
                created_at,
                last_used_at
            ],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO clip_items_fts(item_id, full_text, search_text, source_app)
             VALUES(?1, ?2, ?2, NULL)",
            rusqlite::params![id, space_cjk_text(preview)],
        )
        .unwrap();
}

fn seed_typed_item(
    repository: &SqliteRepository,
    id: &str,
    clip_type: &str,
    preview: &str,
    created_at: i64,
    last_used_at: Option<i64>,
    is_favorited: bool,
) {
    let connection = repository.connection.lock().unwrap();
    connection
        .execute(
            "INSERT INTO clip_items(
                id, type, full_text, preview_text, search_text, source_app,
                is_favorited, hash, created_at, updated_at, last_used_at, deleted_at
            ) VALUES(?1, ?2, ?3, ?3, ?3, NULL, ?4, ?5, ?6, ?6, ?7, NULL)",
            rusqlite::params![
                id,
                clip_type,
                if clip_type == "text" { preview } else { "" },
                bool_to_i64(is_favorited),
                format!("hash-{id}"),
                created_at,
                last_used_at
            ],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO clip_items_fts(item_id, full_text, search_text, source_app)
             VALUES(?1, ?2, ?3, NULL)",
            rusqlite::params![
                id,
                space_cjk_text(if clip_type == "text" { preview } else { "" }),
                space_cjk_text(preview),
            ],
        )
        .unwrap();
}

fn test_text_item(full_text: &str) -> NewClipTextItem {
    NewClipTextItem {
        normalized: NormalizedClipText {
            html_bytes: None,
            full_text: full_text.to_string(),
            preview_text: full_text.to_string(),
            search_text: full_text.to_string(),
            hash: format!("hash-{full_text}"),
            text_kind: TextKind::Plain,
        },
        source_app: None,
    }
}

fn seed_text_item(repository: &SqliteRepository, full_text: &str) -> String {
    repository
        .save_text_item(&test_text_item(full_text))
        .unwrap()
        .id
}

fn seed_fts_image(repository: &SqliteRepository) -> String {
    repository
        .save_image_item(&NewClipImageItem {
            normalized: NormalizedClipImage {
                preview_text: "索引测试图片".into(),
                search_text: "imagekeyword".into(),
                hash: "fts-image".into(),
                image_path: Some("images/fts-test.png".into()),
                image_width: Some(16),
                image_height: Some(16),
                image_format: Some("png".into()),
                file_size: Some(92),
            },
            source_app: None,
        })
        .unwrap()
        .id
}

fn seed_fts_file(repository: &SqliteRepository) -> String {
    repository
        .save_file_item(&NewClipFileItem {
            normalized: NormalizedClipFile {
                preview_text: "索引测试文件".into(),
                search_text: "filekeyword.txt".into(),
                hash: "fts-file".into(),
                file_count: 1,
                directory_count: 0,
                total_size: Some(42),
                file_paths: vec![r"C:\Temp\filekeyword.txt".into()],
            },
            source_app: None,
        })
        .unwrap()
        .id
}

fn assert_fts_map_matches_index(repository: &SqliteRepository) -> Vec<(String, i64)> {
    let connection = repository.connection.lock().unwrap();
    let read_pairs = |sql: &str| -> Vec<(String, i64)> {
        connection
            .prepare(sql)
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let indexed = read_pairs("SELECT item_id, rowid FROM clip_items_fts ORDER BY item_id, rowid");
    let mapped =
        read_pairs("SELECT item_id, fts_rowid FROM clip_item_fts_map ORDER BY item_id, fts_rowid");
    assert_eq!(mapped, indexed, "映射表与全文索引的条目和行号应一致");
    indexed
}

fn fts_search_ids(repository: &SqliteRepository, keyword: &str) -> Vec<String> {
    let result = repository
        .search(SearchQuery {
            keyword: keyword.into(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();
    assert_eq!(result.total as usize, result.items.len());
    result.items.into_iter().map(|item| item.id).collect()
}

#[test]
fn existing_file_rows_show_names_in_recent_and_search_results() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let paths = vec![r"C:\资料\report.txt".into(), r"\\server\share\文档\".into()];
    let item = repository
        .save_file_item(&crate::domain::clip_item::NewClipFileItem {
            normalized: crate::domain::clip_item::NormalizedClipFile {
                preview_text: "1 个文件，1 个文件夹".into(),
                search_text: "report.txt 文档".into(),
                hash: "legacy-file-summary".into(),
                file_count: 2,
                directory_count: 1,
                total_size: None,
                file_paths: paths.clone(),
            },
            source_app: None,
        })
        .unwrap();
    drop(repository);

    let repository = SqliteRepository::new(&path).unwrap();
    let recent = repository.list_recent(10).unwrap();
    let results = repository
        .search(SearchQuery {
            keyword: "report".into(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RecentDesc,
        })
        .unwrap();
    for summary in [&recent[0], &results.items[0]] {
        assert_eq!(summary.id, item.id);
        assert_eq!(summary.content_preview, "report.txt\n文档");
    }
    let detail = repository.get_item_detail(&item.id).unwrap();
    assert_eq!(detail.file_paths, paths);
    drop(repository);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn vacuum_runs_on_separate_connection_and_keeps_data() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    seed_item(&repository, "kept-item", "vacuum 保留记录", 1, None, false);

    // 持有主连接锁模拟其他命令正在使用数据库；VACUUM 必须走独立连接，
    // 若回退为锁主连接执行，同线程重锁会在此处挂起
    {
        let _main_guard = repository.connection.lock().unwrap();
        repository.vacuum().unwrap();
    }

    let items = repository.list_recent(10).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, "kept-item");

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn vacuum_shrinks_database_with_mapped_main_connection() {
    const ITEM_COUNT: u32 = 1536;
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    {
        let mut connection = repository.connection.lock().unwrap();
        let transaction = connection.transaction().unwrap();
        {
            let mut insert = transaction
                .prepare(
                    "INSERT INTO clip_items(
                        id, type, full_text, preview_text, search_text, hash, created_at, updated_at
                    ) VALUES(?1, 'text', ?2, ?1, ?1, ?1, ?3, ?3)",
                )
                .unwrap();
            let content = "用于验证数据库压缩的正文。".repeat(48);
            for index in 0..ITEM_COUNT {
                insert
                    .execute(params![format!("text-{index}"), content, index])
                    .unwrap();
            }
        }
        transaction.commit().unwrap();
        // 先将写入同步到主库文件，再通过主连接读取主库中的页面。
        let busy: i64 = connection
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
            .unwrap();
        assert_eq!(busy, 0);
    }
    assert_eq!(
        repository.list_recent(ITEM_COUNT).unwrap().len(),
        ITEM_COUNT as usize
    );
    let mmap_size: i64 = repository
        .connection
        .lock()
        .unwrap()
        .pragma_query_value(None, "mmap_size", |row| row.get(0))
        .unwrap();
    assert!(mmap_size > 0, "主连接应已启用内存映射");

    let size_before = fs::metadata(&path).unwrap().len();
    assert!(size_before >= 2 * 1024 * 1024);
    repository.clear_history().unwrap();
    repository.vacuum().unwrap();
    let size_after = fs::metadata(&path).unwrap().len();
    let restored_mmap_size: i64 = repository
        .connection
        .lock()
        .unwrap()
        .pragma_query_value(None, "mmap_size", |row| row.get(0))
        .unwrap();

    drop(repository);
    fs::remove_file(path).unwrap();
    assert!(
        size_after < size_before / 4,
        "压缩后文件应小于原大小的四分之一，实际从 {size_before} 字节变为 {size_after} 字节"
    );
    assert!(restored_mmap_size > 0, "压缩后应恢复主连接的内存映射");
}

#[test]
fn mark_used_moves_item_to_top_until_newer_capture_arrives() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let now = Utc::now();

    seed_item(
        &repository,
        "older-created",
        "older created",
        (now - Duration::minutes(5)).timestamp_millis(),
        None,
        false,
    );
    seed_item(
        &repository,
        "new-created",
        "new created",
        (now - Duration::minutes(1)).timestamp_millis(),
        None,
        false,
    );

    repository.mark_used("older-created").unwrap();
    let after_mark_used = repository.list_recent(10).unwrap();
    assert_eq!(after_mark_used[0].id, "older-created");

    let latest_created_at = Utc::now().timestamp_millis() + 1_000;
    seed_item(
        &repository,
        "latest-created",
        "latest created",
        latest_created_at,
        None,
        false,
    );
    let after_new_capture = repository.list_recent(10).unwrap();
    assert_eq!(after_new_capture[0].id, "latest-created");

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn save_image_item_round_trips_image_path_and_metadata() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let item = crate::domain::clip_item::NewClipImageItem {
        normalized: crate::domain::clip_item::NormalizedClipImage {
            preview_text: "图片 (16 x 16, 92.0 B)".to_string(),
            search_text: "图片 16 x 16 png 92.0 b".to_string(),
            hash: "image-hash".to_string(),
            image_path: Some("images/test.png".to_string()),
            image_width: Some(16),
            image_height: Some(16),
            image_format: Some("png".to_string()),
            file_size: Some(92),
        },
        source_app: Some("画图".to_string()),
    };

    let detail = repository.save_image_item(&item).unwrap();

    assert_eq!(detail.r#type, "image");
    assert_eq!(detail.image_path.as_deref(), Some("images/test.png"));
    assert_eq!(detail.image_width, Some(16));
    assert_eq!(detail.image_height, Some(16));
    assert_eq!(detail.image_format.as_deref(), Some("png"));
    assert_eq!(detail.file_size, Some(92));

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn save_and_load_picker_window_state() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    assert_eq!(repository.load_picker_window_state().unwrap(), None);

    let position = StoredWindowPosition {
        x: 320,
        y: 180,
        width: Some(520),
        height: Some(640),
    };
    repository.save_picker_window_state(&position).unwrap();
    let loaded = repository.load_picker_window_state().unwrap();
    assert_eq!(loaded, Some(position.clone()));

    let updated = StoredWindowPosition {
        x: 400,
        y: 220,
        width: Some(480),
        height: Some(560),
    };
    repository.save_picker_window_state(&updated).unwrap();
    // 验证缓存即时生效（即使 DB 锁被其他线程持有也能读取最新几何）
    let guard = repository.connection.lock().unwrap();
    assert_eq!(
        repository.load_picker_window_state().unwrap(),
        Some(updated)
    );
    drop(guard);

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn load_picker_window_state_is_backward_compatible_with_position_only_payload() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let connection = repository.connection.lock().unwrap();
    connection
        .execute(
            "INSERT INTO settings(key, value) VALUES(?1, ?2)",
            params![PICKER_WINDOW_STATE_KEY, r#"{"x":320,"y":180}"#],
        )
        .unwrap();
    drop(connection);

    let loaded = repository.load_picker_window_state().unwrap();

    assert_eq!(
        loaded,
        Some(StoredWindowPosition {
            x: 320,
            y: 180,
            width: None,
            height: None,
        })
    );

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn last_text_file_extension_survives_reopening() {
    let path = temp_db_path();
    {
        let repository = SqliteRepository::new(&path).unwrap();
        assert_eq!(repository.load_last_text_file_extension().unwrap(), None);
        repository.save_last_text_file_extension("md").unwrap();
        repository.save_last_text_file_extension("rs").unwrap();
        repository
            .save_settings(&crate::domain::settings::UserSetting::default())
            .unwrap();
    }
    let repository = SqliteRepository::new(&path).unwrap();
    assert_eq!(
        repository
            .load_last_text_file_extension()
            .unwrap()
            .as_deref(),
        Some("rs")
    );
    drop(repository);
    fs::remove_file(path).unwrap();
}

/// 编辑文本后用途与 hash 同步重算：链接改为普通文本后按新用途筛选
/// 不再命中，且同文再入库按新 hash 去重。
#[test]
fn update_text_recomputes_kind_and_hash() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let seeded = NormalizeService::normalize_text("https://example.com/old", None).unwrap();
    let id = repository.save_text_item(&seeded).unwrap().id;
    assert_eq!(
        repository.get_item_detail(&id).unwrap().text_kind,
        TextKind::Link
    );

    let edited = NormalizeService::normalize_text("编辑后的普通文本", None).unwrap();
    let detail = repository.update_text(&id, &edited).unwrap();
    assert_eq!(detail.text_kind, TextKind::Plain);
    assert_eq!(detail.hash, edited.normalized.hash);

    let kind_query = SearchQuery {
        keyword: "编辑后的普通文本".to_string(),
        filters: SearchFilters {
            text_kind: Some(TextKind::Link),
            ..SearchFilters::default()
        },
        offset: 0,
        limit: 10,
        sort: SearchSort::RelevanceDesc,
    };
    assert_eq!(repository.search(kind_query).unwrap().total, 0);

    drop(repository);
    fs::remove_file(path).unwrap();
}
