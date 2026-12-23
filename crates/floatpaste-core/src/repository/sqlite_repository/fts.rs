use rusqlite::{params, Connection, OptionalExtension};

use crate::{domain::error::AppError, services::normalize_service::space_cjk_text};

use super::mapping::TAG_NAMES_SUBQUERY;

/// 删除一组条目的 FTS 行及映射。
///
/// 有效映射依赖「每个条目只有一条索引行」的写入契约；在此前提下，成功返回后
/// 这组 id 对应的索引行和映射行均已移除。映射缺失或失效的 id（如旧版本二进制
/// 写入的索引行）退回按 item_id 扫描删除；映射有效但另有多余索引行的条目
/// 不在此清理。
pub(super) fn delete_fts_rows<'a>(
    connection: &Connection,
    ids: impl IntoIterator<Item = &'a str>,
) -> Result<(), AppError> {
    // JSON 数组避开绑定参数数量上限。
    let ids: Vec<&str> = ids.into_iter().collect();
    if ids.is_empty() {
        return Ok(());
    }
    let ids_json = serde_json::to_string(&ids)?;

    // 在删除 FTS 行前识别缺失或失效的映射，否则刚删掉的有效映射也会进入回退集合。
    let fallback_ids = {
        let mut statement = connection.prepare(
            "SELECT j.value FROM json_each(?1) j
             LEFT JOIN clip_item_fts_map m ON m.item_id = j.value
             LEFT JOIN clip_items_fts f ON f.rowid = m.fts_rowid AND f.item_id = m.item_id
             WHERE f.rowid IS NULL",
        )?;
        let rows = statement.query_map([&ids_json], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    // FTS5 新行使用当前最大行号加一，删掉最大行后可复用该行号。旧版写入
    // 不更新映射，失效映射可能指向其他条目，因此按行号删除前必须核对条目 id。
    connection.execute(
        "DELETE FROM clip_items_fts WHERE rowid IN (
            SELECT f.rowid FROM clip_item_fts_map m
            JOIN clip_items_fts f ON f.rowid = m.fts_rowid
            WHERE m.item_id IN (SELECT value FROM json_each(?1)) AND f.item_id = m.item_id
        )",
        [&ids_json],
    )?;
    if !fallback_ids.is_empty() {
        connection.execute(
            "DELETE FROM clip_items_fts WHERE item_id IN (SELECT value FROM json_each(?1))",
            [serde_json::to_string(&fallback_ids)?],
        )?;
    }
    connection.execute(
        "DELETE FROM clip_item_fts_map WHERE item_id IN (SELECT value FROM json_each(?1))",
        [&ids_json],
    )?;
    Ok(())
}

/// 按数据库当前内容整行重写条目的 FTS 行（含 tags 列）。
/// 条目不存在或已软删时仅清理残留行。
pub(super) fn rewrite_item_fts_row(transaction: &Connection, id: &str) -> Result<(), AppError> {
    delete_fts_rows(transaction, [id])?;
    insert_item_fts_row(transaction, id)
}

/// 批量版 `rewrite_item_fts_row`：整组条目统一删除索引行，再逐条重插。
/// `ids` 须无重复——重复的 id 会插入两条索引行。
pub(super) fn rewrite_items_fts_rows(
    transaction: &Connection,
    ids: &[String],
) -> Result<(), AppError> {
    delete_fts_rows(transaction, ids.iter().map(String::as_str))?;
    for id in ids {
        insert_item_fts_row(transaction, id)?;
    }
    Ok(())
}

struct ItemFtsContent {
    full_text: String,
    search_text: String,
    source_app: Option<String>,
    tag_names: String,
}

fn read_item_fts_content(
    transaction: &Connection,
    id: &str,
) -> Result<Option<ItemFtsContent>, AppError> {
    Ok(transaction
        .query_row(
            &format!(
                "SELECT ci.full_text, ci.search_text, ci.source_app,
                        {TAG_NAMES_SUBQUERY} AS tag_names
                 FROM clip_items ci WHERE ci.id = ?1 AND ci.deleted_at IS NULL"
            ),
            [id],
            |row| {
                Ok(ItemFtsContent {
                    full_text: row.get(0)?,
                    search_text: row.get(1)?,
                    source_app: row.get(2)?,
                    tag_names: row.get(3)?,
                })
            },
        )
        .optional()?)
}

fn insert_item_fts_row(transaction: &Connection, id: &str) -> Result<(), AppError> {
    let Some(content) = read_item_fts_content(transaction, id)? else {
        return Ok(());
    };

    // 聚合后的标签逐个加空格后再拼接，与查询侧的逐词空格化保持对称。
    let tags_index_text = content
        .tag_names
        .split('\u{1f}')
        .map(space_cjk_text)
        .collect::<Vec<_>>()
        .join(" ");
    transaction.execute(
        "INSERT INTO clip_items_fts(item_id, full_text, search_text, source_app, tags)
         VALUES(?1, ?2, ?3, ?4, ?5)",
        params![
            id,
            space_cjk_text(&content.full_text),
            space_cjk_text(&content.search_text),
            content
                .source_app
                .as_deref()
                .map(space_cjk_text)
                .unwrap_or_default(),
            tags_index_text
        ],
    )?;
    record_fts_rowid(transaction, id)?;
    Ok(())
}

/// 必须紧跟 FTS 插入语句调用，使用同一连接的 last_insert_rowid() 记录映射。
pub(super) fn record_fts_rowid(connection: &Connection, id: &str) -> Result<(), AppError> {
    connection.execute(
        "INSERT OR REPLACE INTO clip_item_fts_map(item_id, fts_rowid)
         VALUES(?1, last_insert_rowid())",
        [id],
    )?;
    Ok(())
}
