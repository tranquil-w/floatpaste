use std::fs;

use rusqlite::{params, Connection};

use super::{
    assert_fts_map_matches_index, fts_search_ids, seed_fts_file, seed_fts_image, seed_item,
    seed_text_item, temp_db_path, test_text_item, SqliteRepository,
};
use crate::domain::clip_item::{SearchFilters, SearchQuery, SearchSort};

#[test]
fn fts_rowid_map_tracks_writes_rewrites_and_history_cleanup() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let text_id = seed_text_item(&repository, "originalkeyword");
    assert_eq!(assert_fts_map_matches_index(&repository).len(), 1);
    let image_id = seed_fts_image(&repository);
    assert_eq!(assert_fts_map_matches_index(&repository).len(), 2);
    let file_id = seed_fts_file(&repository);
    assert_eq!(assert_fts_map_matches_index(&repository).len(), 3);

    repository
        .set_item_tags(&text_id, &["tagkeyword".into()])
        .unwrap();
    assert_eq!(assert_fts_map_matches_index(&repository).len(), 3);
    assert_eq!(fts_search_ids(&repository, "tagkeyword"), [text_id.clone()]);
    repository
        .update_text(&text_id, &test_text_item("updatedkeyword"))
        .unwrap();
    assert_eq!(assert_fts_map_matches_index(&repository).len(), 3);
    assert_eq!(
        fts_search_ids(&repository, "updatedkeyword"),
        [text_id.clone()]
    );
    assert!(fts_search_ids(&repository, "originalkeyword").is_empty());

    repository.delete_item(&image_id).unwrap();
    assert_eq!(assert_fts_map_matches_index(&repository).len(), 2);
    assert!(fts_search_ids(&repository, "imagekeyword").is_empty());
    {
        let connection = repository.connection.lock().unwrap();
        connection
            .execute(
                "UPDATE clip_items SET created_at = 0 WHERE id = ?1",
                [&file_id],
            )
            .unwrap();
    }
    assert_eq!(
        repository.enforce_history_limit(1).unwrap(),
        [String::new()]
    );
    let remaining = assert_fts_map_matches_index(&repository);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].0, text_id);
    {
        let connection = repository.connection.lock().unwrap();
        connection
            .execute(
                "UPDATE clip_items SET created_at = 0 WHERE id = ?1",
                [&text_id],
            )
            .unwrap();
    }
    assert_eq!(repository.purge_expired_history(1).unwrap(), 1);
    assert!(assert_fts_map_matches_index(&repository).is_empty());

    seed_text_item(&repository, "clearedkeyword");
    repository.clear_history().unwrap();
    assert!(assert_fts_map_matches_index(&repository).is_empty());

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn fts_rowid_map_stale_mapping_preserves_other_items_index_row() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let a = seed_text_item(&repository, "removedkeyword");
    let b = seed_text_item(&repository, "retainedkeyword");
    {
        let connection = repository.connection.lock().unwrap();
        connection
            .execute(
                "UPDATE clip_item_fts_map SET fts_rowid =
                     (SELECT fts_rowid FROM clip_item_fts_map WHERE item_id = ?2)
                 WHERE item_id = ?1",
                params![a, b],
            )
            .unwrap();
    }

    repository.delete_item(&a).unwrap();
    assert_eq!(fts_search_ids(&repository, "retainedkeyword"), [b.clone()]);
    let remaining = assert_fts_map_matches_index(&repository);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].0, b);

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn fts_rowid_map_rewrite_cleans_unmapped_legacy_rows() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let id = "legacy-item";
    seed_item(&repository, id, "legacykeyword", 1, None, false);
    {
        let connection = Connection::open(&path).unwrap();
        // 再插入一条未登记的旧版索引行，验证回退会清理该条目的所有残留行。
        connection
            .execute(
                "INSERT INTO clip_items_fts(item_id, full_text, search_text)
                 VALUES(?1, 'legacykeyword', 'legacykeyword')",
                [id],
            )
            .unwrap();
    }

    repository
        .set_item_tags(id, &["rewrittenkeyword".into()])
        .unwrap();
    let remaining = assert_fts_map_matches_index(&repository);
    assert_eq!(remaining.len(), 1, "重写后该条目只应有一行索引");
    assert_eq!(remaining[0].0, id);
    assert_eq!(fts_search_ids(&repository, "legacykeyword"), [id]);
    repository.delete_item(id).unwrap();
    assert!(assert_fts_map_matches_index(&repository).is_empty());

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn fts_rowid_map_survives_vacuum() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let deleted = seed_text_item(&repository, "firstkeyword");
    let retained = seed_text_item(&repository, "survivorkeyword");
    let other = seed_text_item(&repository, "otherkeyword");
    repository.delete_item(&deleted).unwrap();
    let before = assert_fts_map_matches_index(&repository);
    assert_eq!(before.len(), 2);

    repository.vacuum().unwrap();
    assert_eq!(assert_fts_map_matches_index(&repository), before);
    repository.delete_item(&other).unwrap();
    let remaining = assert_fts_map_matches_index(&repository);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].0, retained);
    assert!(fts_search_ids(&repository, "otherkeyword").is_empty());
    assert_eq!(fts_search_ids(&repository, "survivorkeyword"), [retained]);

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn keyword_hits_cjk_tag_name_via_fts() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let id = seed_text_item(&repository, "完全无关的正文内容");
    repository
        .set_item_tags(&id, &["设计稿".to_string()])
        .unwrap();

    let result = repository
        .search(SearchQuery {
            keyword: "设计".to_string(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();
    assert_eq!(result.total, 1);
    assert_eq!(result.items[0].id, id);

    drop(repository);
    fs::remove_file(path).unwrap();
}
