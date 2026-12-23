use std::fs;

use chrono::{Duration, Utc};

use super::{seed_item, seed_text_item, seed_typed_item, temp_db_path, SqliteRepository};
use crate::domain::{
    clip_item::{
        ClipType, NewClipFileItem, NormalizedClipFile, SearchFilters, SearchQuery, SearchSort,
        TextKind,
    },
    error::AppError,
};
use crate::services::normalize_service::NormalizeService;

#[test]
fn search_filters_by_clip_type_for_recent_and_keyword_results() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let now = Utc::now();

    seed_typed_item(
        &repository,
        "text-item",
        "text",
        "shared text keyword",
        (now - Duration::minutes(3)).timestamp_millis(),
        None,
        false,
    );
    seed_typed_item(
        &repository,
        "image-item",
        "image",
        "shared image keyword",
        (now - Duration::minutes(2)).timestamp_millis(),
        None,
        false,
    );
    seed_typed_item(
        &repository,
        "file-item",
        "file",
        "shared file keyword",
        (now - Duration::minutes(1)).timestamp_millis(),
        None,
        false,
    );

    let recent_result = repository
        .search(SearchQuery {
            keyword: String::new(),
            filters: SearchFilters {
                clip_type: Some(ClipType::Image),
                ..SearchFilters::default()
            },
            offset: 0,
            limit: 10,
            sort: SearchSort::RecentDesc,
        })
        .unwrap();

    assert_eq!(recent_result.total, 1);
    assert_eq!(recent_result.items.len(), 1);
    assert_eq!(recent_result.items[0].id, "image-item");

    for sort in [SearchSort::RelevanceDesc, SearchSort::RecentDesc] {
        let keyword_result = repository
            .search(SearchQuery {
                keyword: "shared".to_string(),
                filters: SearchFilters {
                    clip_type: Some(ClipType::File),
                    ..SearchFilters::default()
                },
                offset: 0,
                limit: 10,
                sort,
            })
            .unwrap();

        assert_eq!(keyword_result.total, 1);
        assert_eq!(keyword_result.items.len(), 1);
        assert_eq!(keyword_result.items[0].id, "file-item");
    }
    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn search_chinese_keyword_matches_mid_string() {
    // 中文关键词应命中连续中文串中部的匹配（旧实现会漏掉此类记录）
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let mid_id = seed_text_item(&repository, "这是一段测试代码");
    let prefix_id = seed_text_item(&repository, "测试功能说明");

    let result = repository
        .search(SearchQuery {
            keyword: "测试".to_string(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();

    assert_eq!(result.total, 2);
    let ids: Vec<&str> = result.items.iter().map(|item| item.id.as_str()).collect();
    assert!(ids.contains(&mid_id.as_str()));
    assert!(ids.contains(&prefix_id.as_str()));

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn search_chinese_keyword_requires_contiguous_chars() {
    // 短语语义：只命中连续出现的"测试"，"测一个试"不应命中
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let contiguous_id = seed_text_item(&repository, "这是一个测试场景");
    seed_text_item(&repository, "测一个试");

    let result = repository
        .search(SearchQuery {
            keyword: "测试".to_string(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();

    assert_eq!(result.total, 1);
    assert_eq!(result.items[0].id, contiguous_id);

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn search_chinese_multi_keyword_uses_and() {
    // 多关键词 AND 语义：每个词都要命中
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let both_id = seed_text_item(&repository, "测试功能说明");
    seed_text_item(&repository, "普通测试记录");

    let result = repository
        .search(SearchQuery {
            keyword: "测试 功能".to_string(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();

    assert_eq!(result.total, 1);
    assert_eq!(result.items[0].id, both_id);

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn search_english_prefix_behavior_preserved() {
    // 英文前缀匹配行为保持不变：test 命中 testing
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    seed_text_item(&repository, "contest testing");
    seed_text_item(&repository, "a test of the system");

    let result = repository
        .search(SearchQuery {
            keyword: "test".to_string(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();

    assert_eq!(result.total, 2);

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn search_ranks_contiguous_phrase_above_scattered_tokens() {
    // 排序：多关键词中连续短语命中（search_text 字面包含）排在分散命中之前
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let now = Utc::now();
    seed_item(
        &repository,
        "recent-scattered",
        "world of hello",
        (now - Duration::minutes(1)).timestamp_millis(),
        None,
        false,
    );
    seed_item(
        &repository,
        "older-contiguous",
        "hello world",
        (now - Duration::minutes(5)).timestamp_millis(),
        None,
        false,
    );

    let result = repository
        .search(SearchQuery {
            keyword: "hello world".to_string(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();

    // 尽管 recent-scattered 更近，连续短语命中应排在前面
    assert_eq!(result.items[0].id, "older-contiguous");

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn search_relevance_ranks_favorited_and_tagged_items_first() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let now = Utc::now();
    // plain：最新且标题命中；tagged：带标签；favorited：收藏。优先级应压过时间与短语命中
    seed_item(
        &repository,
        "plain-recent",
        "hello world",
        (now - Duration::minutes(1)).timestamp_millis(),
        None,
        false,
    );
    seed_item(
        &repository,
        "tagged-older",
        "hello world",
        (now - Duration::minutes(5)).timestamp_millis(),
        None,
        false,
    );
    repository
        .set_item_tags("tagged-older", &["工作".to_string()])
        .unwrap();
    seed_item(
        &repository,
        "favorited-oldest",
        "world of hello",
        (now - Duration::minutes(10)).timestamp_millis(),
        None,
        true,
    );

    let result = repository
        .search(SearchQuery {
            keyword: "hello world".to_string(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();

    // favorited 与 tagged 优先级同为 1 分，其内部再按标题精确命中排序
    let ids: Vec<&str> = result.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["tagged-older", "favorited-oldest", "plain-recent"]
    );

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn search_filters_by_tags_with_and_semantics() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let both = seed_text_item(&repository, "两个标签的条目");
    let single = seed_text_item(&repository, "单个标签的条目");
    repository
        .set_item_tags(&both, &["工作".to_string(), "资料".to_string()])
        .unwrap();
    repository
        .set_item_tags(&single, &["工作".to_string()])
        .unwrap();

    let filters = |tag_names: Option<Vec<String>>| SearchFilters {
        tag_names,
        ..SearchFilters::default()
    };

    let single_tag = repository
        .search(SearchQuery {
            keyword: String::new(),
            filters: filters(Some(vec!["工作".to_string()])),
            offset: 0,
            limit: 10,
            sort: SearchSort::RecentDesc,
        })
        .unwrap();
    assert_eq!(single_tag.total, 2);

    let both_tags = repository
        .search(SearchQuery {
            keyword: String::new(),
            filters: filters(Some(vec!["工作".to_string(), "资料".to_string()])),
            offset: 0,
            limit: 10,
            sort: SearchSort::RecentDesc,
        })
        .unwrap();
    assert_eq!(both_tags.total, 1);
    assert_eq!(both_tags.items[0].id, both);

    // 空数组等价于未筛选；None 同样
    let empty = repository
        .search(SearchQuery {
            keyword: String::new(),
            filters: filters(Some(Vec::new())),
            offset: 0,
            limit: 10,
            sort: SearchSort::RecentDesc,
        })
        .unwrap();
    assert_eq!(empty.total, 2);
    let none = repository
        .search(SearchQuery {
            keyword: String::new(),
            filters: filters(None),
            offset: 0,
            limit: 10,
            sort: SearchSort::RecentDesc,
        })
        .unwrap();
    assert_eq!(none.total, 2);

    // 大小写不敏感
    let english = seed_text_item(&repository, "english tagged item");
    repository
        .set_item_tags(&english, &["Work".to_string()])
        .unwrap();
    let ci = repository
        .search(SearchQuery {
            keyword: String::new(),
            filters: filters(Some(vec!["WORK".to_string()])),
            offset: 0,
            limit: 10,
            sort: SearchSort::RecentDesc,
        })
        .unwrap();
    assert_eq!(ci.total, 1);
    assert_eq!(ci.items[0].id, english);

    drop(repository);
    fs::remove_file(path).unwrap();
}

/// 用途筛选与标签、收藏按 AND 组合；不筛选用途时"文本"包含全部用途。
#[test]
fn search_combines_text_kind_filter_with_other_filters() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();

    let link = NormalizeService::normalize_text("https://example.com/link", None).unwrap();
    let link_id = repository.save_text_item(&link).unwrap().id;
    let code = NormalizeService::normalize_text("{\"a\": [1]}", None).unwrap();
    repository.save_text_item(&code).unwrap();
    let plain = NormalizeService::normalize_text("一句普通的话", None).unwrap();
    repository.save_text_item(&plain).unwrap();
    repository
        .set_item_tags(&link_id, &["工作".to_string()])
        .unwrap();
    repository.set_favorited(&link_id, true).unwrap();

    let query_with_kind = |text_kind: Option<TextKind>| SearchQuery {
        keyword: String::new(),
        filters: SearchFilters {
            text_kind,
            ..SearchFilters::default()
        },
        offset: 0,
        limit: 10,
        sort: SearchSort::RecentDesc,
    };

    // 不筛选用途：文本包含全部用途
    assert_eq!(repository.search(query_with_kind(None)).unwrap().total, 3);
    let links = repository
        .search(query_with_kind(Some(TextKind::Link)))
        .unwrap();
    assert_eq!(links.total, 1);
    assert_eq!(links.items[0].id, link_id);
    assert_eq!(links.items[0].text_kind, TextKind::Link);
    assert_eq!(
        repository
            .search(query_with_kind(Some(TextKind::Code)))
            .unwrap()
            .total,
        1
    );
    assert_eq!(
        repository
            .search(query_with_kind(Some(TextKind::Plain)))
            .unwrap()
            .total,
        1
    );

    // 与标签 AND 组合：链接 + 标签命中；链接 + 其他标签为空
    let link_and_tag = SearchQuery {
        keyword: String::new(),
        filters: SearchFilters {
            text_kind: Some(TextKind::Link),
            tag_names: Some(vec!["工作".to_string()]),
            ..SearchFilters::default()
        },
        offset: 0,
        limit: 10,
        sort: SearchSort::RecentDesc,
    };
    assert_eq!(repository.search(link_and_tag.clone()).unwrap().total, 1);
    let link_and_other_tag = SearchQuery {
        filters: SearchFilters {
            text_kind: Some(TextKind::Link),
            tag_names: Some(vec!["生活".to_string()]),
            ..SearchFilters::default()
        },
        ..link_and_tag
    };
    assert_eq!(repository.search(link_and_other_tag).unwrap().total, 0);

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn search_keyword_single_pass_matches_ranking_and_pagination_determinism() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();

    let save = |text: &str| {
        let item = NormalizeService::normalize_text(text, None).unwrap();
        repository.save_text_item(&item).unwrap().id
    };
    let fav_tagged = save("核心方案 详细说明");
    repository.set_favorited(&fav_tagged, true).unwrap();
    repository
        .set_item_tags(&fav_tagged, &["工作".to_string()])
        .unwrap();
    let fav_only = save("核心方案 仅收藏");
    repository.set_favorited(&fav_only, true).unwrap();
    let mut plain_ids = Vec::new();
    for index in 0..5 {
        plain_ids.push(save(&format!("核心方案 普通条目 {index}")));
    }

    // 统一时间戳以检验确定性平局键（rowid DESC）。
    {
        let conn = repository.connection.lock().unwrap();
        conn.execute(
            "UPDATE clip_items SET created_at = 1700000000000, updated_at = 1700000000000, last_used_at = NULL",
            [],
        )
        .unwrap();
    }
    repository.bump_write_version();

    let page0 = repository
        .search(SearchQuery {
            keyword: "核心方案".to_string(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 3,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();
    assert_eq!(page0.total, 7);
    assert_eq!(page0.items.len(), 3);
    assert_eq!(page0.items[0].id, fav_tagged);
    assert_eq!(page0.items[1].id, fav_only);

    // 续页命中单槽快照，与全量顺序逐项一致且无重复无遗漏。
    let page1 = repository
        .search(SearchQuery {
            keyword: "核心方案".to_string(),
            filters: SearchFilters::default(),
            offset: 3,
            limit: 3,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();
    let page2 = repository
        .search(SearchQuery {
            keyword: "核心方案".to_string(),
            filters: SearchFilters::default(),
            offset: 6,
            limit: 3,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();
    let mut paged_ids: Vec<_> = page0
        .items
        .into_iter()
        .chain(page1.items)
        .chain(page2.items)
        .map(|item| item.id)
        .collect();
    let full = repository
        .search(SearchQuery {
            keyword: "核心方案".to_string(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 20,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();
    let full_ids: Vec<_> = full.items.into_iter().map(|item| item.id).collect();
    assert_eq!(paged_ids, full_ids);

    // 冷查深分页（清空快照后 offset > 0）必须与首页+续页完全一致。
    repository.clear_search_cache();
    let cold_page1 = repository
        .search(SearchQuery {
            keyword: "核心方案".to_string(),
            filters: SearchFilters::default(),
            offset: 3,
            limit: 3,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();
    let cold_ids: Vec<_> = cold_page1.items.into_iter().map(|item| item.id).collect();
    assert_eq!(cold_ids, full_ids[3..6]);

    paged_ids.sort();
    paged_ids.dedup();
    assert_eq!(paged_ids.len(), 7);

    // 文件条目原大小写 search_text 精确子串匹配仍保持大小写不敏感。
    let file_id = repository
        .save_file_item(&NewClipFileItem {
            normalized: NormalizedClipFile {
                preview_text: "Report.PDF".into(),
                search_text: "Report.PDF".into(),
                hash: "case-insensitive-file".into(),
                file_paths: vec![r"C:\docs\Report.PDF".into()],
                file_count: 1,
                directory_count: 0,
                total_size: Some(12),
            },
            source_app: None,
        })
        .unwrap()
        .id;
    let file_hit = repository
        .search(SearchQuery {
            keyword: "report".into(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RelevanceDesc,
        })
        .unwrap();
    assert_eq!(
        file_hit.items.first().map(|i| i.id.as_str()),
        Some(file_id.as_str())
    );

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn search_page_cache_invalidates_on_mutations() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    let mut ids = Vec::new();
    for index in 0..6 {
        let item =
            NormalizeService::normalize_text(&format!("缓存校验条目 {index}"), None).unwrap();
        ids.push(repository.save_text_item(&item).unwrap().id);
    }
    let query = |offset| SearchQuery {
        keyword: "缓存校验".into(),
        filters: SearchFilters::default(),
        offset,
        limit: 2,
        sort: SearchSort::RelevanceDesc,
    };

    let first = repository.search(query(0)).unwrap();
    assert_eq!(first.total, 6);
    assert!(repository.keyword_page_cache.lock().unwrap().is_some());

    repository.delete_item(&ids[0]).unwrap();
    assert!(repository.keyword_page_cache.lock().unwrap().is_none());
    assert_eq!(repository.search(query(2)).unwrap().total, 5);

    repository.search(query(0)).unwrap();
    assert!(repository.keyword_page_cache.lock().unwrap().is_some());
    repository.set_favorited(&ids[1], true).unwrap();
    assert!(repository.keyword_page_cache.lock().unwrap().is_none());

    repository.search(query(0)).unwrap();
    assert!(repository.keyword_page_cache.lock().unwrap().is_some());
    repository.restore_item(&ids[0]).unwrap();
    assert!(repository.keyword_page_cache.lock().unwrap().is_none());

    repository.search(query(0)).unwrap();
    assert!(repository.keyword_page_cache.lock().unwrap().is_some());
    repository.set_item_tags(&ids[1], &["标签".into()]).unwrap();
    assert!(repository.keyword_page_cache.lock().unwrap().is_none());

    repository.search(query(0)).unwrap();
    assert!(repository.keyword_page_cache.lock().unwrap().is_some());
    repository.rename_tag("标签", "新标签").unwrap();
    assert!(repository.keyword_page_cache.lock().unwrap().is_none());

    repository.search(query(0)).unwrap();
    assert!(repository.keyword_page_cache.lock().unwrap().is_some());
    repository.delete_tag("新标签").unwrap();
    assert!(repository.keyword_page_cache.lock().unwrap().is_none());

    repository.search(query(0)).unwrap();
    assert!(repository.keyword_page_cache.lock().unwrap().is_some());
    repository.clear_history().unwrap();
    assert!(repository.keyword_page_cache.lock().unwrap().is_none());

    drop(repository);
    fs::remove_file(path).unwrap();
}

#[test]
fn search_uses_read_only_connection_and_supports_interrupt() {
    let path = temp_db_path();
    let repository = SqliteRepository::new(&path).unwrap();
    assert!(
        repository.search_connection.is_some(),
        "磁盘数据库应创建独立只读搜索连接"
    );
    let item = NormalizeService::normalize_text("只读连接校验文本", None).unwrap();
    repository.save_text_item(&item).unwrap();

    // 主连接持有锁时，只读搜索连接仍可独立查询而不死锁/阻塞。
    let _main_guard = repository.connection.lock().unwrap();
    let epoch = repository.begin_search_epoch();
    let res = repository
        .search_cancellable(
            SearchQuery {
                keyword: "只读连接".into(),
                filters: SearchFilters::default(),
                offset: 0,
                limit: 10,
                sort: SearchSort::RelevanceDesc,
            },
            epoch,
        )
        .unwrap();
    assert_eq!(res.total, 1);

    repository.interrupt_search();
    assert!(!repository.is_search_epoch_current(epoch));
    let cancelled = repository.search_cancellable(
        SearchQuery {
            keyword: "只读连接".into(),
            filters: SearchFilters::default(),
            offset: 0,
            limit: 10,
            sort: SearchSort::RelevanceDesc,
        },
        epoch,
    );
    assert!(matches!(cancelled, Err(AppError::OperationCancelled)));

    drop(_main_guard);
    drop(repository);
    fs::remove_file(path).unwrap();
}
