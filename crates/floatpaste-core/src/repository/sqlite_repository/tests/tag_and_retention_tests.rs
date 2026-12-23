use std::fs;

use chrono::{Duration, Utc};

use super::{seed_item, seed_text_item, temp_db_path, SqliteRepository};
use crate::domain::{
    clip_item::{
        NewClipTextItem, NormalizedClipText, SearchFilters, SearchQuery, SearchSort, TextKind,
    },
    error::AppError,
};
use crate::services::normalize_service::NormalizeService;

#[test]
fn rename_tag_syncs_fts_and_merges_case_variants() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let id = seed_text_item(&repository, "重命名验证正文");
    repository
        .set_item_tags(&id, &["旧标签".to_string()])
        .unwrap();

    // 旧标签名可命中
    let before = repository
        .search(SearchQuery {
            keyword: "旧标签".to_string(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();
    assert_eq!(before.total, 1);

    repository.rename_tag("旧标签", "新标签").unwrap();

    // 旧名不再命中（无幽灵命中），新名可命中（FTS 已同步）
    let after_old = repository
        .search(SearchQuery {
            keyword: "旧标签".to_string(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();
    assert_eq!(after_old.total, 0);
    let after_new = repository
        .search(SearchQuery {
            keyword: "新标签".to_string(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();
    assert_eq!(after_new.total, 1);
    assert_eq!(after_new.items[0].tags, vec!["新标签".to_string()]);

    // 合并：新名已存在时关联取并集、旧标签消失
    let other = seed_text_item(&repository, "另一条内容");
    repository
        .set_item_tags(&other, &["目标".to_string()])
        .unwrap();
    repository.rename_tag("新标签", "目标").unwrap();
    let tags = repository.list_tags().unwrap();
    let names: Vec<String> = tags.iter().map(|tag| tag.name.clone()).collect();
    assert!(!names.contains(&"新标签".to_string()));
    let detail = repository.get_item_detail(&id).unwrap();
    assert_eq!(detail.tags, vec!["目标".to_string()]);

    // 大小写变体重命名不丢关联
    repository.rename_tag("目标", "Target").unwrap();
    repository.rename_tag("Target", "target").unwrap();
    let detail = repository.get_item_detail(&id).unwrap();
    assert_eq!(detail.tags, vec!["target".to_string()]);

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn renaming_and_deleting_shared_tag_updates_search_hits() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let first = seed_text_item(&repository, "first body");
    let second = seed_text_item(&repository, "second body");
    let deleted = seed_text_item(&repository, "retiredcontent");
    for (id, other_tag) in [(&first, "alpha"), (&second, "beta"), (&deleted, "gamma")] {
        repository
            .set_item_tags(id, &["旧分类".to_string(), other_tag.to_string()])
            .unwrap();
    }

    let search = |keyword: &str| {
        repository
            .search(SearchQuery {
                keyword: keyword.to_string(),
                filters: SearchFilters::default(),
                offset: 0,
                limit: 10,
                sort: SearchSort::RelevanceDesc,
            })
            .unwrap()
    };
    // 搜索会过滤软删条目，直接匹配 FTS 才能检出残留的索引内容。
    let matches_deleted_body_in_fts = || {
        repository
            .connection
            .lock()
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM clip_items_fts WHERE clip_items_fts MATCH 'retiredcontent')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    };
    assert!(matches_deleted_body_in_fts());
    repository.delete_item(&deleted).unwrap();
    assert_eq!(search("旧分类").total, 2);

    repository.rename_tag("旧分类", "新标签").unwrap();
    assert_eq!(search("旧分类").total, 0);
    let renamed = search("新标签");
    assert_eq!(renamed.total, 2);
    assert!(!matches_deleted_body_in_fts());
    for (id, other_tag) in [(&first, "alpha"), (&second, "beta")] {
        assert!(renamed.items.iter().any(|item| &item.id == id));
        let other = search(other_tag);
        assert_eq!(other.total, 1);
        assert_eq!(&other.items[0].id, id);
        assert_eq!(
            repository.get_item_detail(id).unwrap().tags,
            [other_tag, "新标签"]
        );
    }

    repository.delete_tag("新标签").unwrap();
    assert_eq!(search("新标签").total, 0);
    assert!(!matches_deleted_body_in_fts());
    for (id, other_tag) in [(&first, "alpha"), (&second, "beta")] {
        let other = search(other_tag);
        assert_eq!(other.total, 1);
        assert_eq!(&other.items[0].id, id);
        assert_eq!(repository.get_item_detail(id).unwrap().tags, [other_tag]);
    }

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn update_text_preserves_tag_fts_hits() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let id = seed_text_item(&repository, "编辑前内容");
    repository
        .set_item_tags(&id, &["重要".to_string()])
        .unwrap();

    let updated = repository
        .update_text(
            &id,
            &NewClipTextItem {
                normalized: NormalizedClipText {
                    html_bytes: None,
                    full_text: "编辑后内容".to_string(),
                    preview_text: "编辑后内容".to_string(),
                    search_text: "编辑后内容".to_string(),
                    hash: "hash-edited".to_string(),
                    text_kind: TextKind::Plain,
                },
                source_app: None,
            },
        )
        .unwrap();
    assert_eq!(updated.tags, vec!["重要".to_string()]);

    for (keyword, total) in [("重要", 1), ("编辑前内容", 0), ("编辑后内容", 1)] {
        let result = repository
            .search(SearchQuery {
                keyword: keyword.to_string(),
                filters: SearchFilters::default(),
                offset: 0,
                limit: 10,
                sort: SearchSort::RelevanceDesc,
            })
            .unwrap();
        assert_eq!(result.total, total, "搜索词：{keyword}");
    }

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn update_text_returns_item_not_found_for_missing_and_soft_deleted_items() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let deleted = seed_text_item(&repository, "待删除正文");
    repository.delete_item(&deleted).unwrap();
    let edited = NormalizeService::normalize_text("编辑后的正文", None).unwrap();

    for id in ["missing", deleted.as_str()] {
        assert!(matches!(
            repository.update_text(id, &edited),
            Err(AppError::ItemNotFound)
        ));
    }

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn physical_delete_paths_prune_tags_left_orphaned() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let now = Utc::now();
    let day = Duration::days(1);

    // purge 口：到期标签只挂在过期软删条目上；
    // limit 口：溢出标签只挂在将被压缩的条目上；
    // 共享标签同时挂在保留条目上，任何清理路径都必须存活
    seed_item(
        &repository,
        "expired",
        "到期内容",
        (now - day * 40).timestamp_millis(),
        None,
        false,
    );
    seed_item(
        &repository,
        "overflow",
        "溢出内容",
        (now - day * 5).timestamp_millis(),
        None,
        false,
    );
    seed_item(
        &repository,
        "kept",
        "保留内容",
        (now - day).timestamp_millis(),
        None,
        false,
    );
    repository
        .set_item_tags("expired", &["到期标".to_string()])
        .unwrap();
    repository
        .set_item_tags("overflow", &["共享标".to_string(), "溢出标".to_string()])
        .unwrap();
    repository
        .set_item_tags("kept", &["共享标".to_string()])
        .unwrap();

    repository.delete_item("expired").unwrap();
    {
        let connection = repository.connection.lock().unwrap();
        connection
            .execute(
                "UPDATE clip_items SET deleted_at = ?1 WHERE id = 'expired'",
                [(now - day * 40).timestamp_millis()],
            )
            .unwrap();
    }
    repository
        .purge_soft_deleted(30 * 24 * 60 * 60 * 1000)
        .unwrap();
    repository.enforce_history_limit(1).unwrap();

    let names: Vec<String> = repository
        .list_tags()
        .unwrap()
        .into_iter()
        .map(|tag| tag.name)
        .collect();
    assert_eq!(names, vec!["共享标".to_string()]);

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn tags_referenced_by_soft_deleted_items_survive_pruning() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let id = seed_text_item(&repository, "软删保留验证");
    repository
        .set_item_tags(&id, &["待恢复".to_string()])
        .unwrap();

    // 软删保留关联：条目在保留期内标签不清理（恢复语义）
    repository.delete_item(&id).unwrap();
    let names: Vec<String> = repository
        .list_tags()
        .unwrap()
        .into_iter()
        .map(|tag| tag.name)
        .collect();
    assert_eq!(names, vec!["待恢复".to_string()]);

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn delete_tag_removes_associations_and_list_tags_excludes_deleted_items() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let kept = seed_text_item(&repository, "保留的条目");
    let removed = seed_text_item(&repository, "待删除的条目");
    repository
        .set_item_tags(&kept, &["共享".to_string()])
        .unwrap();
    repository
        .set_item_tags(&removed, &["共享".to_string()])
        .unwrap();

    // 软删一个条目后，计数只统计未删除条目
    repository.delete_item(&removed).unwrap();
    let tags = repository.list_tags().unwrap();
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0].name, "共享");
    assert_eq!(tags[0].item_count, 1);

    repository.delete_tag("共享").unwrap();
    let tags = repository.list_tags().unwrap();
    assert!(tags.is_empty());
    let detail = repository.get_item_detail(&kept).unwrap();
    assert!(detail.tags.is_empty());
    // 关联行已随级联清理
    let connection = repository.connection.lock().unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM clip_item_tags", [], |r| r.get(0))
        .unwrap();
    drop(connection);
    assert_eq!(rows, 0);

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn purge_soft_deleted_removes_only_expired_rows() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let now = Utc::now();
    seed_item(
        &repository,
        "expired",
        "expired content",
        (now - Duration::days(40)).timestamp_millis(),
        None,
        false,
    );
    seed_item(
        &repository,
        "recent-soft-deleted",
        "kept content",
        (now - Duration::days(1)).timestamp_millis(),
        None,
        false,
    );
    repository.delete_item("expired").unwrap();
    repository.delete_item("recent-soft-deleted").unwrap();
    // delete_item 写入的 deleted_at 是"刚刚"，把 expired 回拨到保留期之外
    {
        let connection = repository.connection.lock().unwrap();
        connection
            .execute(
                "UPDATE clip_items SET deleted_at = ?1 WHERE id = 'expired'",
                [(now - Duration::days(40)).timestamp_millis()],
            )
            .unwrap();
    }

    let removed = repository
        .purge_soft_deleted(30 * 24 * 60 * 60 * 1000)
        .unwrap();
    assert_eq!(removed, vec![String::new()]); // 文本条目无 image_path

    let connection = repository.connection.lock().unwrap();
    let remaining: i64 = connection
        .query_row("SELECT COUNT(*) FROM clip_items", [], |row| row.get(0))
        .unwrap();
    let fts_rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM clip_items_fts", [], |row| row.get(0))
        .unwrap();
    drop(connection);
    assert_eq!(remaining, 1, "未过保留期的软删行应保留");
    assert_eq!(fts_rows, 0, "软删时 FTS 行已清，物理删除后不应有残留");

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn enforce_history_limit_keeps_favorites_and_most_active() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let now = Utc::now();
    let day = Duration::days(1);
    // 未收藏从新到旧共 4 条，外加 1 条最旧的收藏
    seed_item(
        &repository,
        "oldest-favorited",
        "oldest favorite",
        (now - day * 10).timestamp_millis(),
        None,
        true,
    );
    seed_item(
        &repository,
        "oldest",
        "oldest",
        (now - day * 5).timestamp_millis(),
        None,
        false,
    );
    seed_item(
        &repository,
        "older",
        "older",
        (now - day * 4).timestamp_millis(),
        None,
        false,
    );
    seed_item(
        &repository,
        "newer",
        "newer",
        (now - day * 3).timestamp_millis(),
        None,
        false,
    );
    seed_item(
        &repository,
        "newest",
        "newest",
        (now - day * 2).timestamp_millis(),
        None,
        false,
    );

    let removed = repository.enforce_history_limit(2).unwrap();
    // 未收藏共 4 条，保留最新 2 条（newest/newer），older 与 oldest 溢出被删（收藏豁免）
    assert_eq!(removed, vec![String::new(), String::new()]);

    let connection = repository.connection.lock().unwrap();
    let remaining_ids: Vec<String> = connection
        .prepare("SELECT id FROM clip_items ORDER BY created_at DESC")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let indexed_ids: Vec<String> = connection
        .prepare("SELECT item_id FROM clip_items_fts ORDER BY item_id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    drop(connection);
    assert_eq!(remaining_ids, vec!["newest", "newer", "oldest-favorited"]);
    assert_eq!(indexed_ids, vec!["newer", "newest", "oldest-favorited"]);

    drop(repository);
    fs::remove_file(path).unwrap();
}
