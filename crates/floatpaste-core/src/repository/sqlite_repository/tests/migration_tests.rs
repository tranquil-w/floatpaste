use std::fs;

use rusqlite::{params, Connection};

use super::{
    assert_fts_map_matches_index, fts_search_ids, seed_fts_file, seed_fts_image, seed_text_item,
    temp_db_path, SqliteRepository, LEGACY_SCHEMA_SQL,
};
use crate::domain::clip_item::{ClipType, SearchFilters, SearchQuery, SearchSort, TextKind};
use crate::services::normalize_service::NormalizeService;

#[test]
fn new_upgrades_legacy_database_with_media_columns() {
    let path = temp_db_path();
    let connection = Connection::open(&path).unwrap();
    connection.execute_batch(LEGACY_SCHEMA_SQL).unwrap();
    // 预置一条旧格式记录：FTS 索引为未空格化的原文（旧行为）
    connection
        .execute_batch(
            "INSERT INTO clip_items(
                id, type, full_text, preview_text, search_text, source_app,
                is_favorited, hash, created_at, updated_at, last_used_at, deleted_at
            ) VALUES('legacy-item', 'text', '遗留记录包含测试关键词', '遗留记录包含测试关键词', '遗留记录包含测试关键词', NULL, 0, 'legacy-hash', 1, 1, NULL, NULL);
            INSERT INTO clip_items_fts(item_id, full_text, search_text, source_app)
            VALUES('legacy-item', '遗留记录包含测试关键词', '遗留记录包含测试关键词', NULL);"
        )
        .unwrap();
    drop(connection);

    let repository = SqliteRepository::new(&path).unwrap();
    let detail = repository
        .save_file_item(&crate::domain::clip_item::NewClipFileItem {
            normalized: crate::domain::clip_item::NormalizedClipFile {
                preview_text: "文件: demo.txt".to_string(),
                search_text: "demo.txt".to_string(),
                hash: "file-hash".to_string(),
                file_paths: vec!["C:\\Temp\\demo.txt".to_string()],
                file_count: 1,
                directory_count: 0,
                total_size: Some(42),
            },
            source_app: Some("资源管理器".to_string()),
        })
        .unwrap();

    assert_eq!(detail.r#type, "file");
    assert_eq!(detail.file_paths, vec!["C:\\Temp\\demo.txt".to_string()]);
    assert_eq!(detail.total_size, Some(42));

    let version = repository
        .connection
        .lock()
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
        .unwrap();
    assert_eq!(version, 13);

    // v6 迁移按原文回填用途并重算 hash：ID、标签、收藏保持不变
    let legacy_detail = repository.get_item_detail("legacy-item").unwrap();
    assert_eq!(legacy_detail.text_kind, TextKind::Plain);
    assert_eq!(
        legacy_detail.hash,
        crate::services::text_identity::text_content_hash("遗留记录包含测试关键词")
    );

    // v4 迁移重建了 FTS 索引：旧记录的中文关键词（位于连续中文串中部）应可命中
    let migrated_result = repository
        .search(SearchQuery {
            keyword: "测试".to_string(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();
    assert_eq!(migrated_result.total, 1);
    assert_eq!(migrated_result.items[0].id, "legacy-item");

    drop(repository);
    fs::remove_file(path).unwrap();
}

/// 迁移识别：旧库中保存的链接/路径/代码原文在升级后获得对应用途，
/// 且同载荷再次入库时按新 hash 命中既有条目（不重复录入）。
#[test]
fn migration_backfills_text_kind_and_new_captures_dedup_on_recomputed_hash() {
    let path = temp_db_path();
    let connection = Connection::open(&path).unwrap();
    connection.execute_batch(LEGACY_SCHEMA_SQL).unwrap();
    connection
        .execute_batch(
            "INSERT INTO clip_items(
                id, type, full_text, preview_text, search_text, source_app,
                is_favorited, hash, created_at, updated_at, last_used_at, deleted_at
            ) VALUES
             ('m-link', 'text', 'https://example.com/a?b=1', 'https://example.com/a?b=1', 'https://example.com/a?b=1', NULL, 0, 'old-hash-1', 1, 1, NULL, NULL),
             ('m-json', 'text', '{\"k\": [1, 2]}', '{\"k\": [1, 2]}', '{\"k\": [1, 2]}', NULL, 0, 'old-hash-2', 1, 1, NULL, NULL),
             ('m-plain', 'text', '一句普通的话', '一句普通的话', '一句普通的话', NULL, 0, 'old-hash-3', 1, 1, NULL, NULL);",
        )
        .unwrap();
    for (id, text) in [
        ("m-chinese", "第一行\n第二行"),
        ("m-emoji", "🙂第一行\n第二行"),
    ] {
        connection.execute(
            "INSERT INTO clip_items (id,type,full_text,preview_text,search_text,hash,created_at,updated_at) VALUES (?1,'text',?2,'preview','search','old-unicode-hash',1,1)",
            params![id, text],
        ).unwrap();
    }
    drop(connection);

    let repository = SqliteRepository::new(&path).unwrap();
    for (id, text) in [
        ("m-chinese", "第一行\n第二行"),
        ("m-emoji", "🙂第一行\n第二行"),
    ] {
        let detail = repository.get_item_detail(id).unwrap();
        assert_eq!(detail.full_text, text);
        assert_eq!(detail.text_kind, TextKind::Plain);
        assert_eq!(
            detail.hash,
            crate::services::text_identity::text_content_hash(text)
        );
    }
    assert_eq!(
        repository
            .get_item_detail("m-link")
            .unwrap()
            .content_preview,
        "https://example.com/a?b=1"
    );
    assert_eq!(
        repository.get_item_detail("m-link").unwrap().text_kind,
        TextKind::Link
    );
    assert_eq!(
        repository.get_item_detail("m-json").unwrap().text_kind,
        TextKind::Code
    );
    assert_eq!(
        repository.get_item_detail("m-plain").unwrap().text_kind,
        TextKind::Plain
    );

    // 重算后的 hash 与当前识别口径一致：再次复制同文命中既有条目
    let normalized = crate::services::normalize_service::NormalizeService::normalize_text(
        "https://example.com/a?b=1",
        None,
    )
    .unwrap();
    assert!(matches!(
        crate::services::dedup_service::DedupService::default()
            .decide(&repository, &normalized.normalized.hash)
            .unwrap(),
        crate::services::dedup_service::DedupDecision::BumpExisting(id) if id == "m-link"
    ));

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn v6_migration_refreshes_previews_and_invalid_links_without_losing_metadata() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let valid = NormalizeService::normalize_text("https://example.com/a", None).unwrap();
    let id = repository.save_text_item(&valid).unwrap().id;
    repository.set_item_tags(&id, &["工作".into()]).unwrap();
    repository.set_favorited(&id, true).unwrap();
    let invalid = NormalizeService::normalize_text("https://[not-an-ip]/path", None).unwrap();
    let invalid_id = repository.save_text_item(&invalid).unwrap().id;
    {
        let connection = repository.connection.lock().unwrap();
        connection
            .execute(
                "UPDATE clip_items SET preview_text = full_text, text_kind = 'link'",
                [],
            )
            .unwrap();
        connection.pragma_update(None, "user_version", 6).unwrap();
    }
    drop(repository);

    let repository = SqliteRepository::new(&path).unwrap();
    let detail = repository.get_item_detail(&id).unwrap();
    assert_eq!(detail.content_preview, "https://example.com/a");
    assert_eq!(detail.full_text, valid.normalized.full_text);
    assert_eq!(detail.hash, valid.normalized.hash);
    assert_eq!(detail.tags, vec!["工作"]);
    assert!(detail.is_favorited);
    assert_eq!(
        repository.get_item_detail(&invalid_id).unwrap().text_kind,
        TextKind::Plain
    );
    drop(repository);
    fs::remove_file(path).unwrap();
}

/// 回归：v10 升级把旧版本写入的重组摘要一次性刷新为原文直显，
/// 摘要按行内用途生成，用途与内容身份保持不变；软删行同口径刷新。
#[test]
fn v10_migration_refreshes_stale_text_previews() {
    let path = temp_db_path();
    {
        let repository = SqliteRepository::new(&path).unwrap();
        let connection = repository.connection.lock().unwrap();
        for (id, text, preview, kind, deleted_at) in [
            (
                "m-link",
                "https://example.com/a?b=1",
                "example.com · /a?b=1",
                TextKind::Link,
                None,
            ),
            (
                "m-path",
                "C:\\Temp\\a.txt\nD:\\b.txt",
                "a.txt · C:\\Temp （另 1 条路径）",
                TextKind::Path,
                None,
            ),
            ("m-plain", "普通一句话", "普通一句话", TextKind::Plain, None),
            (
                "m-deleted",
                "https://example.com/deleted",
                "example.com · /deleted",
                TextKind::Link,
                Some(1),
            ),
        ] {
            connection
                .execute(
                    "INSERT INTO clip_items (id,type,full_text,preview_text,search_text,hash,text_kind,created_at,updated_at,deleted_at) VALUES(?1,'text',?2,?3,?2,?4,?5,1,1,?6)",
                    params![id, text, preview, format!("hash-{id}"), kind.as_str(), deleted_at],
                )
                .unwrap();
        }
        connection.pragma_update(None, "user_version", 9).unwrap();
    }

    let repository = SqliteRepository::new(&path).unwrap();
    let link = repository.get_item_detail("m-link").unwrap();
    assert_eq!(link.content_preview, "https://example.com/a?b=1");
    assert_eq!(link.text_kind, TextKind::Link);
    assert_eq!(link.hash, "hash-m-link");
    let path_item = repository.get_item_detail("m-path").unwrap();
    assert_eq!(path_item.content_preview, "C:\\Temp\\a.txt （另 1 条路径）");
    assert_eq!(path_item.text_kind, TextKind::Path);
    // 普通文本摘要不变；v10 不重算用途与内容身份
    let plain = repository.get_item_detail("m-plain").unwrap();
    assert_eq!(plain.content_preview, "普通一句话");
    assert_eq!(plain.hash, "hash-m-plain");
    assert_eq!(plain.text_kind, TextKind::Plain);
    // 软删行刷新后保留期内恢复显示口径一致，详情查询仍不返回它
    assert!(repository.get_item_detail("m-deleted").is_err());
    let deleted: (String, String) = {
        let connection = repository.connection.lock().unwrap();
        connection
            .query_row(
                "SELECT preview_text, text_kind FROM clip_items WHERE id = 'm-deleted'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    };
    assert_eq!(deleted.0, "https://example.com/deleted");
    assert_eq!(deleted.1, TextKind::Link.as_str());
    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn v12_migration_backfills_fts_rowid_map_from_v11() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let text_id = seed_text_item(&repository, "migrationkeyword");
    let image_id = seed_fts_image(&repository);
    let file_id = seed_fts_file(&repository);
    let before = assert_fts_map_matches_index(&repository);
    assert_eq!(before.len(), 3);
    drop(repository);
    {
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch("DROP TABLE clip_item_fts_map; PRAGMA user_version = 11;")
            .unwrap();
    }

    let repository = SqliteRepository::new(&path).unwrap();
    let version: i32 = repository
        .connection
        .lock()
        .unwrap()
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 13);
    assert_eq!(assert_fts_map_matches_index(&repository), before);
    assert_eq!(
        fts_search_ids(&repository, "migrationkeyword"),
        [text_id.clone()]
    );
    repository.delete_item(&text_id).unwrap();
    assert_eq!(assert_fts_map_matches_index(&repository).len(), 2);
    assert!(fts_search_ids(&repository, "migrationkeyword").is_empty());
    assert_eq!(fts_search_ids(&repository, "imagekeyword"), [image_id]);
    assert_eq!(fts_search_ids(&repository, "filekeyword"), [file_id]);

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn schema_v12_upgrades_to_v13_with_filter_indexes() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let item = NormalizeService::normalize_text("https://example.com/v12", None).unwrap();
    let id = repository.save_text_item(&item).unwrap().id;
    repository.set_favorited(&id, true).unwrap();
    drop(repository);

    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_clip_items_live_favorited;
             DROP INDEX IF EXISTS idx_clip_items_live_type_kind;
             PRAGMA user_version = 12;",
        )
        .unwrap();
    }

    let upgraded = SqliteRepository::new(&path).unwrap();
    let conn = upgraded.connection.lock().unwrap();
    let version: i32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 13);
    let index_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'index' AND name IN ('idx_clip_items_live_favorited', 'idx_clip_items_live_type_kind')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(index_count, 2);
    drop(conn);

    let hits = upgraded
        .search(SearchQuery {
            keyword: String::new(),
            filters: SearchFilters {
                favorited_only: Some(true),
                clip_type: Some(ClipType::Text),
                text_kind: Some(TextKind::Link),
                ..SearchFilters::default()
            },
            offset: 0,
            limit: 10,
            sort: SearchSort::RecentDesc,
        })
        .unwrap();
    assert_eq!(hits.total, 1);
    assert_eq!(hits.items[0].id, id);

    drop(upgraded);
    fs::remove_file(path).unwrap();
}
