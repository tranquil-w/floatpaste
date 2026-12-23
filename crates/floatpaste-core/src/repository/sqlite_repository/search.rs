use std::{
    collections::{HashMap, HashSet},
    sync::atomic::Ordering,
};

use rusqlite::{types::Value, Connection};

use crate::{
    domain::{
        clip_item::{ClipItemSummary, SearchFilters, SearchQuery, SearchResult, SearchSort},
        error::AppError,
    },
    services::normalize_service::space_cjk_text,
};

use super::{
    mapping::{activity_order_clause, map_summary_row, prefix, summary_select_columns},
    SqliteRepository,
};

const ROWID_FETCH_CHUNK_SIZE: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
struct KeywordCacheKey {
    keyword: String,
    filters: SearchFilters,
    sort: SearchSort,
}

impl KeywordCacheKey {
    fn from_query(query: &SearchQuery) -> Self {
        Self {
            keyword: query.keyword.trim().to_string(),
            filters: query.filters.clone(),
            sort: query.sort,
        }
    }
}

pub(super) struct KeywordPageSnapshot {
    write_version: u64,
    sqlite_data_version: i64,
    key: KeywordCacheKey,
    sorted_rowids: Vec<i64>,
}

struct RankedHit {
    rowid: i64,
    priority: u8,
    exact_miss: u8,
    bm25: f64,
    activity_at: i64,
    created_at: i64,
}

impl SqliteRepository {
    /// 只提供当前可见历史中能够识别的来源，大小写规则与搜索一致。
    pub fn list_source_apps(&self) -> Result<Vec<String>, AppError> {
        let connection = self.lock_read_connection()?;
        let mut statement = connection.prepare(
            "SELECT MIN(source_app) FROM clip_items
             WHERE deleted_at IS NULL AND source_app IS NOT NULL AND trim(source_app) <> ''
             GROUP BY source_app COLLATE NOCASE ORDER BY COUNT(*) DESC, source_app COLLATE NOCASE",
        )?;
        let rows = statement.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn search(&self, query: SearchQuery) -> Result<SearchResult, AppError> {
        self.search_inner(query, None)
    }

    pub fn search_cancellable(
        &self,
        query: SearchQuery,
        cancel_epoch: u64,
    ) -> Result<SearchResult, AppError> {
        for attempt in 0..2 {
            if self.search_cancel_epoch.load(Ordering::SeqCst) != cancel_epoch {
                return Err(AppError::OperationCancelled);
            }
            match self.search_inner(query.clone(), Some(cancel_epoch)) {
                Err(AppError::Sqlite(rusqlite::Error::SqliteFailure(err, _)))
                    if err.code == rusqlite::ErrorCode::OperationInterrupted =>
                {
                    if self.search_cancel_epoch.load(Ordering::SeqCst) != cancel_epoch {
                        return Err(AppError::OperationCancelled);
                    }
                    // 极少数竞态下上一代中断可能落在当前查询刚开始后；同代际重试一次。
                    if attempt == 0 {
                        continue;
                    }
                    return Err(AppError::OperationCancelled);
                }
                result => return result,
            }
        }
        Err(AppError::OperationCancelled)
    }

    fn search_inner(
        &self,
        query: SearchQuery,
        cancel_epoch: Option<u64>,
    ) -> Result<SearchResult, AppError> {
        let normalized = query.normalized();
        let keyword = normalized.keyword.trim().to_string();
        if keyword.is_empty() {
            return self.search_recent(normalized);
        }
        self.search_with_keyword(normalized, cancel_epoch)
    }

    fn search_recent(&self, query: SearchQuery) -> Result<SearchResult, AppError> {
        let (where_clause, mut values) = build_filters_clause(&query);
        let connection = self.lock_read_connection()?;
        let count_sql = format!("SELECT COUNT(*) FROM clip_items ci WHERE {where_clause}");
        let total = connection.query_row(
            &count_sql,
            rusqlite::params_from_iter(values.clone()),
            |row| row.get::<_, u32>(0),
        )?;

        values.push(Value::Integer(i64::from(query.limit)));
        values.push(Value::Integer(i64::from(query.offset)));
        let sql = format!(
            "SELECT {}
             FROM clip_items ci
             WHERE {where_clause}
             ORDER BY {}
             LIMIT ? OFFSET ?",
            summary_select_columns(),
            activity_order_clause("ci"),
        );

        let mut statement = connection.prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(values), map_summary_row)?;
        Ok(SearchResult {
            items: rows.collect::<Result<Vec<_>, _>>()?,
            total,
            offset: query.offset,
            limit: query.limit,
        })
    }

    fn search_with_keyword(
        &self,
        query: SearchQuery,
        cancel_epoch: Option<u64>,
    ) -> Result<SearchResult, AppError> {
        let fts_query = build_fts_query(&query.keyword);
        if fts_query.is_empty() {
            return self.search_recent(query);
        }

        let cache_key = KeywordCacheKey::from_query(&query);
        let connection = self.lock_read_connection()?;
        let write_version = self.write_version.load(Ordering::Acquire);
        let sqlite_data_version = read_data_version(&connection)?;

        // 仅在翻页（offset > 0）时复用单槽快照；首页查询始终冷查以保持实时性。
        if query.offset > 0 {
            let cached_page = self
                .keyword_page_cache
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
                .filter(|snapshot| {
                    snapshot.write_version == write_version
                        && snapshot.sqlite_data_version == sqlite_data_version
                        && snapshot.key == cache_key
                })
                .map(|snapshot| {
                    let total = snapshot.sorted_rowids.len() as u32;
                    let start = (query.offset as usize).min(snapshot.sorted_rowids.len());
                    let end = start
                        .saturating_add(query.limit as usize)
                        .min(snapshot.sorted_rowids.len());
                    (total, snapshot.sorted_rowids[start..end].to_vec())
                });
            if let Some((total, page_rowids)) = cached_page {
                let items = fetch_summaries_by_rowids(&connection, &page_rowids)?;
                return Ok(SearchResult {
                    items,
                    total,
                    offset: query.offset,
                    limit: query.limit,
                });
            }
        }

        let (filter_clause, filter_values) = build_filters_clause_with_alias(&query, "ci");
        let is_relevance = matches!(query.sort, SearchSort::RelevanceDesc);
        let tagged_rowids = if is_relevance {
            load_tagged_rowids(&connection)?
        } else {
            HashSet::new()
        };

        let mut data_values = Vec::with_capacity(filter_values.len() + 2);
        let sql = if is_relevance {
            // 保留 LIKE 以与文件条目原大小写 search_text 保持 ASCII 大小写不敏感匹配语义。
            let like_pattern = format!("%{}%", escape_like(&query.keyword.trim().to_lowercase()));
            data_values.push(Value::Text(like_pattern));
            data_values.push(Value::Text(fts_query));
            data_values.extend(filter_values);
            format!(
                "SELECT ci.rowid,
                        ci.is_favorited,
                        CASE WHEN ci.search_text LIKE ? ESCAPE '\\' THEN 0 ELSE 1 END,
                        bm25(clip_items_fts),
                        COALESCE(ci.last_used_at, ci.created_at),
                        ci.created_at
                 FROM clip_items_fts
                 JOIN clip_items ci ON ci.id = clip_items_fts.item_id
                 WHERE clip_items_fts MATCH ? AND {filter_clause}"
            )
        } else {
            data_values.push(Value::Text(fts_query));
            data_values.extend(filter_values);
            format!(
                "SELECT ci.rowid,
                        COALESCE(ci.last_used_at, ci.created_at),
                        ci.created_at
                 FROM clip_items_fts
                 JOIN clip_items ci ON ci.id = clip_items_fts.item_id
                 WHERE clip_items_fts MATCH ? AND {filter_clause}"
            )
        };

        let mut statement = connection.prepare(&sql)?;
        let mut hits = Vec::new();
        let rows = statement.query_map(rusqlite::params_from_iter(data_values), |row| {
            if is_relevance {
                let rowid: i64 = row.get(0)?;
                let is_favorited: i64 = row.get(1)?;
                let exact_miss: i64 = row.get(2)?;
                let bm25: f64 = row.get(3)?;
                let activity_at: i64 = row.get(4)?;
                let created_at: i64 = row.get(5)?;
                Ok(RankedHit {
                    rowid,
                    priority: u8::from(is_favorited != 0),
                    exact_miss: u8::from(exact_miss != 0),
                    bm25,
                    activity_at,
                    created_at,
                })
            } else {
                Ok(RankedHit {
                    rowid: row.get(0)?,
                    priority: 0,
                    exact_miss: 0,
                    bm25: 0.0,
                    activity_at: row.get(1)?,
                    created_at: row.get(2)?,
                })
            }
        })?;
        for row in rows {
            let mut hit = row?;
            if is_relevance && tagged_rowids.contains(&hit.rowid) {
                hit.priority += 1;
            }
            hits.push(hit);
        }
        drop(statement);

        if cancel_epoch
            .is_some_and(|epoch| self.search_cancel_epoch.load(Ordering::SeqCst) != epoch)
        {
            return Err(AppError::OperationCancelled);
        }

        let total = hits.len() as u32;
        let cmp_hit = |a: &RankedHit, b: &RankedHit| {
            if is_relevance {
                b.priority
                    .cmp(&a.priority)
                    .then_with(|| a.exact_miss.cmp(&b.exact_miss))
                    .then_with(|| a.bm25.total_cmp(&b.bm25))
                    .then_with(|| b.activity_at.cmp(&a.activity_at))
                    .then_with(|| b.created_at.cmp(&a.created_at))
                    .then_with(|| b.rowid.cmp(&a.rowid))
            } else {
                b.activity_at
                    .cmp(&a.activity_at)
                    .then_with(|| b.created_at.cmp(&a.created_at))
                    .then_with(|| b.rowid.cmp(&a.rowid))
            }
        };

        let start = (query.offset as usize).min(hits.len());
        let end = start.saturating_add(query.limit as usize).min(hits.len());
        let page_rowids: Vec<i64> = if query.offset == 0 {
            hits.sort_unstable_by(cmp_hit);
            let page_ids = hits[..end].iter().map(|hit| hit.rowid).collect();
            if hits.len() > query.limit as usize
                && self.write_version.load(Ordering::Acquire) == write_version
            {
                let sorted_rowids = hits.into_iter().map(|hit| hit.rowid).collect();
                *self
                    .keyword_page_cache
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(KeywordPageSnapshot {
                    write_version,
                    sqlite_data_version,
                    key: cache_key,
                    sorted_rowids,
                });
            } else {
                self.clear_search_cache();
            }
            page_ids
        } else if start < end {
            // 未命中快照的深分页：O(N) 选出目标页区间，避免完整排序开销。
            let (_, _, rest) = hits.select_nth_unstable_by(start, cmp_hit);
            let slice = if start + 1 < end {
                // select_nth_unstable_by 把 start 位置放到中间，目标区间为 [start..end]。
                hits[start..].select_nth_unstable_by(end - start - 1, cmp_hit);
                hits[start..end].sort_unstable_by(cmp_hit);
                &hits[start..end]
            } else {
                let _ = rest;
                &hits[start..end]
            };
            slice.iter().map(|hit| hit.rowid).collect()
        } else {
            Vec::new()
        };

        let items = fetch_summaries_by_rowids(&connection, &page_rowids)?;
        Ok(SearchResult {
            items,
            total,
            offset: query.offset,
            limit: query.limit,
        })
    }
}

fn read_data_version(connection: &Connection) -> Result<i64, AppError> {
    Ok(connection.pragma_query_value(None, "data_version", |row| row.get(0))?)
}

fn load_tagged_rowids(connection: &Connection) -> Result<HashSet<i64>, AppError> {
    let has_tags: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM clip_item_tags LIMIT 1)",
        [],
        |row| row.get(0),
    )?;
    if !has_tags {
        return Ok(HashSet::new());
    }
    let mut statement = connection.prepare(
        "SELECT DISTINCT ci.rowid
         FROM clip_item_tags t
         JOIN clip_items ci ON ci.id = t.item_id
         WHERE ci.deleted_at IS NULL",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, i64>(0))?;
    Ok(rows.collect::<Result<HashSet<_>, _>>()?)
}

fn fetch_summaries_by_rowids(
    connection: &Connection,
    rowids: &[i64],
) -> Result<Vec<ClipItemSummary>, AppError> {
    if rowids.is_empty() {
        return Ok(Vec::new());
    }
    let columns = summary_select_columns();
    let mut by_rowid = HashMap::with_capacity(rowids.len());
    for chunk in rowids.chunks(ROWID_FETCH_CHUNK_SIZE) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT {columns}, ci.rowid AS _row_id
             FROM clip_items ci
             WHERE ci.rowid IN ({placeholders}) AND ci.deleted_at IS NULL"
        );
        let mut statement = connection.prepare(&sql)?;
        let rows =
            statement.query_map(rusqlite::params_from_iter(chunk.iter().copied()), |row| {
                let rowid: i64 = row.get("_row_id")?;
                let summary = map_summary_row(row)?;
                Ok((rowid, summary))
            })?;
        for row in rows {
            let (rowid, summary) = row?;
            by_rowid.insert(rowid, summary);
        }
    }
    let mut items = Vec::with_capacity(rowids.len());
    for rowid in rowids {
        if let Some(summary) = by_rowid.remove(rowid) {
            items.push(summary);
        }
    }
    Ok(items)
}

fn build_filters_clause(query: &SearchQuery) -> (String, Vec<Value>) {
    build_filters_clause_with_alias(query, "ci")
}

fn build_filters_clause_with_alias(query: &SearchQuery, alias: &str) -> (String, Vec<Value>) {
    let mut clauses = vec![format!("{}deleted_at IS NULL", prefix(alias))];
    let mut values = Vec::new();

    if query.filters.favorited_only.unwrap_or(false) {
        clauses.push(format!("{}is_favorited = 1", prefix(alias)));
    }

    if let Some(clip_type) = query.filters.clip_type.as_ref() {
        clauses.push(format!("{}type = ?", prefix(alias)));
        values.push(Value::Text(clip_type.as_str().to_string()));
    }

    if let Some(source_app) = query
        .filters
        .source_app
        .as_ref()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        clauses.push(format!("{}source_app = ? COLLATE NOCASE", prefix(alias)));
        values.push(Value::Text(source_app.to_string()));
    }

    // 文本用途筛选为 AND 语义；"文本"不筛选用途时仍包含全部文本用途
    if let Some(text_kind) = query.filters.text_kind {
        clauses.push(format!("{}text_kind = ?", prefix(alias)));
        values.push(Value::Text(text_kind.as_str().to_string()));
    }

    // 标签筛选为 AND 语义：每个标签一条 EXISTS；空列表等价于未筛选
    if let Some(tag_names) = query.filters.tag_names.as_ref() {
        for tag_name in tag_names
            .iter()
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            clauses.push(format!(
                "EXISTS (SELECT 1 FROM clip_item_tags t WHERE t.item_id = {}id AND t.tag_name = ?)",
                prefix(alias)
            ));
            values.push(Value::Text(tag_name.to_string()));
        }
    }

    (clauses.join(" AND "), values)
}

fn build_fts_query(keyword: &str) -> String {
    keyword
        .split_whitespace()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        // 对每个原始词做 CJK 逐字空格化：中文"测试"变为短语"测 试"，
        // 与索引侧的 space_cjk_text 对称，可命中任意位置的连续中文串。
        .map(space_cjk_text)
        .map(|token| format!("\"{}\"*", token.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// 转义 LIKE 模式中的通配符，使关键词按字面匹配。
fn escape_like(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}
