use chrono::Utc;
use rusqlite::{params, Connection};
use uuid::Uuid;

use crate::domain::{
    clip_item::{ClipItemDetail, TagInfo},
    error::AppError,
};

use super::{
    fts::{rewrite_item_fts_row, rewrite_items_fts_rows},
    mapping::timestamp_to_iso,
    SqliteRepository,
};

impl SqliteRepository {
    /// 全部标签及使用次数（计数只统计未删除条目），按使用次数降序、同数按名称升序。
    pub fn list_tags(&self) -> Result<Vec<TagInfo>, AppError> {
        let connection = self.lock_read_connection()?;
        let mut statement = connection.prepare(
            "SELECT t.name, t.created_at, COUNT(ci.id) AS item_count
             FROM tags t
             LEFT JOIN clip_item_tags cit ON cit.tag_name = t.name
             LEFT JOIN clip_items ci ON ci.id = cit.item_id AND ci.deleted_at IS NULL
             GROUP BY t.name
             ORDER BY item_count DESC, t.name COLLATE NOCASE ASC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(TagInfo {
                name: row.get(0)?,
                item_count: row.get::<_, i64>(2)? as u32,
                created_at: timestamp_to_iso(row.get_ref(1)?),
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// 全量替换条目标签并同步 FTS 的 tags 列。调用方负责归一化与去重。
    pub fn set_item_tags(
        &self,
        id: &str,
        tag_names: &[String],
    ) -> Result<ClipItemDetail, AppError> {
        let now = Utc::now().timestamp_millis();
        {
            let connection = self.connection.lock()?;
            let transaction = connection.unchecked_transaction()?;
            let exists = transaction.query_row(
                "SELECT COUNT(*) FROM clip_items WHERE id = ?1 AND deleted_at IS NULL",
                [id],
                |row| row.get::<_, i64>(0),
            )? > 0;
            if !exists {
                return Err(AppError::ItemNotFound);
            }

            transaction.execute("DELETE FROM clip_item_tags WHERE item_id = ?1", [id])?;
            for tag_name in tag_names {
                transaction.execute(
                    "INSERT OR IGNORE INTO tags(name, created_at) VALUES(?1, ?2)",
                    params![tag_name, now],
                )?;
                transaction.execute(
                    "INSERT OR IGNORE INTO clip_item_tags(item_id, tag_name) VALUES(?1, ?2)",
                    params![id, tag_name],
                )?;
            }
            rewrite_item_fts_row(&transaction, id)?;
            // 全量替换可能摘掉条目上的最后一个关联，孤儿标签行就地回收
            prune_orphan_tags(&transaction)?;
            transaction.commit()?;
        }
        self.bump_write_version();
        self.get_item_detail(id)
    }

    /// 重命名标签；新名已存在时合并（关联取并集，删旧标签）。
    ///
    /// 外键即时检查下无法直接 UPDATE 主键，统一走"先插后删"四步；
    /// 大小写变体重命名（如 work → Work）在 NOCASE 下新旧名是同一标签，
    /// 需经临时名中转，否则中间的 DELETE 会把关联一并删掉。
    pub fn rename_tag(&self, old_name: &str, new_name: &str) -> Result<(), AppError> {
        let connection = self.connection.lock()?;
        let transaction = connection.unchecked_transaction()?;
        let affected_ids = tag_affected_item_ids(&transaction, old_name)?;
        if affected_ids.is_empty() {
            let exists = transaction.query_row(
                "SELECT COUNT(*) FROM tags WHERE name = ?1",
                [old_name],
                |row| row.get::<_, i64>(0),
            )? > 0;
            if !exists {
                return Err(AppError::Message("标签不存在".to_string()));
            }
        }

        if old_name.eq_ignore_ascii_case(new_name) {
            if old_name == new_name {
                return Ok(());
            }
            let temp_name = format!("__rename_temp__{}", Uuid::new_v4());
            apply_rename_steps(&transaction, old_name, &temp_name)?;
            apply_rename_steps(&transaction, &temp_name, new_name)?;
        } else {
            apply_rename_steps(&transaction, old_name, new_name)?;
        }

        rewrite_items_fts_rows(&transaction, &affected_ids)?;
        // 四步法净关联数不变，新写入路径不会在此产生孤儿；清理针对
        // 存量库遗留的孤儿行——否则改名会给它们续期
        prune_orphan_tags(&transaction)?;
        transaction.commit()?;
        self.bump_write_version();
        Ok(())
    }

    /// 删除标签及其全部关联（依赖外键级联），并同步受影响条目的 FTS 行。
    pub fn delete_tag(&self, name: &str) -> Result<(), AppError> {
        let connection = self.connection.lock()?;
        let transaction = connection.unchecked_transaction()?;
        let affected_ids = tag_affected_item_ids(&transaction, name)?;
        transaction.execute("DELETE FROM tags WHERE name = ?1", [name])?;
        rewrite_items_fts_rows(&transaction, &affected_ids)?;
        transaction.commit()?;
        self.bump_write_version();
        Ok(())
    }
}

/// 重命名的"先插后删"四步。`?new` 不存在时为纯重命名，已存在时自然演变为合并。
/// 禁止用 UPDATE OR REPLACE 改 tags.name：合并场景下 REPLACE 会触发级联删光新名关联。
fn apply_rename_steps(
    transaction: &Connection,
    old_name: &str,
    new_name: &str,
) -> Result<(), AppError> {
    let now = Utc::now().timestamp_millis();
    transaction.execute(
        "INSERT OR IGNORE INTO tags(name, created_at) VALUES(?1, ?2)",
        params![new_name, now],
    )?;
    transaction.execute(
        "INSERT OR IGNORE INTO clip_item_tags(item_id, tag_name)
         SELECT item_id, ?2 FROM clip_item_tags WHERE tag_name = ?1",
        params![old_name, new_name],
    )?;
    transaction.execute(
        "DELETE FROM clip_item_tags WHERE tag_name = ?1",
        params![old_name],
    )?;
    transaction.execute("DELETE FROM tags WHERE name = ?1", params![old_name])?;
    Ok(())
}

/// 收集引用某标签的条目 id，供级联/删行后批量重建 FTS 使用。
fn tag_affected_item_ids(
    transaction: &Connection,
    tag_name: &str,
) -> Result<Vec<String>, AppError> {
    let mut statement =
        transaction.prepare("SELECT DISTINCT item_id FROM clip_item_tags WHERE tag_name = ?1")?;
    let rows = statement.query_map([tag_name], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// 清理不再被任何关联引用的标签行（孤儿标签）。
///
/// 软删条目的 `clip_item_tags` 关联保留（保留期即误删缓冲），因此仅被
/// 软删条目引用的标签不会被清——勿改成 join clip_items 过滤，那会破坏
/// 恢复语义。
pub(super) fn prune_orphan_tags(transaction: &Connection) -> Result<(), AppError> {
    transaction.execute(
        "DELETE FROM tags WHERE NOT EXISTS (
            SELECT 1 FROM clip_item_tags WHERE clip_item_tags.tag_name = tags.name
        )",
        [],
    )?;
    Ok(())
}
