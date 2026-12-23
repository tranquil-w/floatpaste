use std::{sync::TryLockError, time::Duration};

use chrono::Utc;
use rusqlite::Connection;
use tracing::warn;

use crate::domain::error::AppError;

use super::{
    fts::delete_fts_rows, mapping::activity_order_clause, tags::prune_orphan_tags,
    SqliteRepository, MAIN_CONNECTION_MMAP_SIZE,
};

impl SqliteRepository {
    /// 物理删除软删除超过保留期的记录（含 FTS 行，标签关联随外键级联，
    /// 失去全部关联的标签行同步回收），返回被删记录的 image_path（可能为
    /// 空串）供调用方清理图片文件。
    ///
    /// 软删来自用户的显式删除操作，不豁免收藏；`history_limit` 溢出清理才豁免收藏。
    pub fn purge_soft_deleted(&self, retention_ms: i64) -> Result<Vec<String>, AppError> {
        let cutoff = Utc::now().timestamp_millis() - retention_ms;
        let connection = self.connection.lock()?;
        let transaction = connection.unchecked_transaction()?;
        let expired: Vec<(String, String)> = {
            let mut statement = transaction.prepare(
                "SELECT id, COALESCE(image_path, '') FROM clip_items
                 WHERE deleted_at IS NOT NULL AND deleted_at < ?1",
            )?;
            let rows = statement.query_map([cutoff], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        if expired.is_empty() {
            return Ok(Vec::new());
        }

        let image_paths: Vec<String> = expired.iter().map(|(_, path)| path.clone()).collect();
        for (id, path) in &expired {
            queue_image_deletion(&transaction, path)?;
            transaction.execute("DELETE FROM clip_items WHERE id = ?1", [id])?;
        }
        delete_fts_rows(&transaction, expired.iter().map(|(id, _)| id.as_str()))?;
        // 外键级联只清关联行，孤儿标签行在此一并回收
        prune_orphan_tags(&transaction)?;
        transaction.commit()?;
        self.bump_write_version();
        Ok(image_paths)
    }

    /// 将未删除的未收藏记录压缩到 `limit` 条以内：按活跃度保留最新的前 `limit` 条，
    /// 其余物理删除（收藏项始终豁免，失去全部关联的标签行同步回收）。
    /// 返回被删记录的 image_path 供图片文件清理。
    pub fn enforce_history_limit(&self, limit: u32) -> Result<Vec<String>, AppError> {
        let connection = self.connection.lock()?;
        let transaction = connection.unchecked_transaction()?;
        let overflow: Vec<(String, String)> = {
            let mut statement = transaction.prepare(&format!(
                "SELECT id, COALESCE(image_path, '') FROM clip_items ci
                 WHERE ci.deleted_at IS NULL AND ci.is_favorited = 0
                 ORDER BY {}
                 LIMIT -1 OFFSET ?1",
                activity_order_clause("ci"),
            ))?;
            let rows = statement.query_map([limit], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        if overflow.is_empty() {
            return Ok(Vec::new());
        }

        let image_paths: Vec<String> = overflow.iter().map(|(_, path)| path.clone()).collect();
        for (id, path) in &overflow {
            queue_image_deletion(&transaction, path)?;
            transaction.execute("DELETE FROM clip_items WHERE id = ?1", [id])?;
        }
        delete_fts_rows(&transaction, overflow.iter().map(|(id, _)| id.as_str()))?;
        // 外键级联只清关联行，孤儿标签行在此一并回收
        prune_orphan_tags(&transaction)?;
        transaction.commit()?;
        self.bump_write_version();
        Ok(image_paths)
    }

    /// 压缩数据库文件。大量物理删除后调用才有意义。
    ///
    /// VACUUM 是重写整个数据库的长操作，这里开独立连接执行而不持有主连接锁：
    /// 否则压缩期间采集写入、列表查询等全部命令都会在 Mutex 上排队。
    /// 与主连接的并发由 SQLite 层协调（busy_timeout 等待），失败只影响本次压缩。
    /// Windows 上其他连接的内存映射会阻止数据库文件截断，因此压缩前尝试解除主连接的
    /// 映射，压缩结束后恢复。压缩开始时主连接正被占用则本次不保证收缩文件。
    pub fn vacuum(&self) -> Result<(), AppError> {
        let connection = Connection::open(&self.path)?;
        // 主连接的写事务都是短事务，5 秒足以等到空档；自身超时则本轮清理放弃
        connection.busy_timeout(Duration::from_secs(5))?;

        let main_connection = match self.connection.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };
        let restore_mmap =
            main_connection.is_some_and(|guard| match guard.pragma_update(None, "mmap_size", 0) {
                Ok(()) => true,
                Err(error) => {
                    warn!(error = %error, "数据库压缩前解除主连接内存映射失败");
                    false
                }
            });
        let search_guard = self
            .search_connection
            .as_ref()
            .and_then(|conn| match conn.try_lock() {
                Ok(guard) => Some(guard),
                Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            });
        let restore_search_mmap =
            search_guard.is_some_and(|guard| match guard.pragma_update(None, "mmap_size", 0) {
                Ok(()) => true,
                Err(error) => {
                    warn!(error = %error, "数据库压缩前解除只读连接内存映射失败");
                    false
                }
            });

        let vacuum_result = connection.execute("VACUUM", []);
        // WAL 模式下压缩结果先写入 WAL，由检查点写回主库时才截断主库文件；
        // 截断要求主连接与只读连接都没有映射，检查点必须在恢复映射之前完成。
        if vacuum_result.is_ok() {
            if let Err(error) = connection.execute_batch("PRAGMA wal_checkpoint(PASSIVE)") {
                warn!(error = %error, "数据库压缩后写回主库失败");
            }
        }
        drop(connection);

        if restore_mmap {
            let guard = match self.connection.lock() {
                Ok(guard) => guard,
                Err(error) => error.into_inner(),
            };
            if let Err(error) = guard.pragma_update(None, "mmap_size", MAIN_CONNECTION_MMAP_SIZE) {
                warn!(error = %error, "数据库压缩后恢复主连接内存映射失败");
            }
        }
        if restore_search_mmap {
            if let Some(search_conn) = &self.search_connection {
                let guard = match search_conn.lock() {
                    Ok(guard) => guard,
                    Err(error) => error.into_inner(),
                };
                if let Err(error) =
                    guard.pragma_update(None, "mmap_size", MAIN_CONNECTION_MMAP_SIZE)
                {
                    warn!(error = %error, "数据库压缩后恢复只读连接内存映射失败");
                }
            }
        }
        vacuum_result?;
        // VACUUM 可能重排无 INTEGER PRIMARY KEY 的 clip_items.rowid，必须作废续页快照。
        self.bump_write_version();
        Ok(())
    }

    /// 按最后复制/上屏的活动时间清理未收藏历史；0 不启用时间限制。
    pub fn purge_expired_history(&self, days: u32) -> Result<usize, AppError> {
        if days == 0 {
            return Ok(0);
        }
        let cutoff = Utc::now().timestamp_millis() - i64::from(days) * 86_400_000;
        let connection = self.connection.lock()?;
        let transaction = connection.unchecked_transaction()?;
        transaction.execute("INSERT OR IGNORE INTO pending_image_deletions(image_path)
            SELECT image_path FROM clip_items WHERE deleted_at IS NULL AND is_favorited = 0
            AND COALESCE(last_used_at, created_at) <= ?1 AND image_path IS NOT NULL AND image_path != ''", [cutoff])?;
        let expired_ids = {
            let mut statement = transaction.prepare(
                "SELECT id FROM clip_items WHERE deleted_at IS NULL AND is_favorited = 0
                 AND COALESCE(last_used_at, created_at) <= ?1",
            )?;
            let rows = statement.query_map([cutoff], |row| row.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        delete_fts_rows(&transaction, expired_ids.iter().map(String::as_str))?;
        let removed = transaction.execute("DELETE FROM clip_items WHERE deleted_at IS NULL AND is_favorited = 0 AND COALESCE(last_used_at, created_at) <= ?1", [cutoff])?;
        prune_orphan_tags(&transaction)?;
        transaction.commit()?;
        self.bump_write_version();
        Ok(removed)
    }

    /// 显式清除包含收藏、软删的全部历史；只回收应用图片，文件条目仅移除引用。
    pub fn clear_history(&self) -> Result<(), AppError> {
        let connection = self.connection.lock()?;
        let transaction = connection.unchecked_transaction()?;
        transaction.execute(
            "INSERT OR IGNORE INTO pending_image_deletions(image_path)
            SELECT image_path FROM clip_items WHERE image_path IS NOT NULL AND image_path != ''",
            [],
        )?;
        transaction.execute("DELETE FROM clip_items_fts", [])?;
        transaction.execute("DELETE FROM clip_item_fts_map", [])?;
        transaction.execute("DELETE FROM clip_items", [])?;
        prune_orphan_tags(&transaction)?;
        transaction.commit()?;
        self.bump_write_version();
        Ok(())
    }

    pub fn queue_image_deletion(&self, path: &str) -> Result<(), AppError> {
        let connection = self.connection.lock()?;
        queue_image_deletion(&connection, path)
    }

    pub fn pending_image_deletions(&self) -> Result<Vec<String>, AppError> {
        let connection = self.connection.lock()?;
        let mut statement = connection
            .prepare("SELECT image_path FROM pending_image_deletions ORDER BY image_path")?;
        let rows = statement.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn finish_image_deletion(&self, path: &str) -> Result<(), AppError> {
        self.connection.lock()?.execute(
            "DELETE FROM pending_image_deletions WHERE image_path = ?1",
            [path],
        )?;
        Ok(())
    }
}

fn queue_image_deletion(connection: &Connection, path: &str) -> Result<(), AppError> {
    if !path.is_empty() {
        connection.execute(
            "INSERT OR IGNORE INTO pending_image_deletions(image_path) VALUES(?1)",
            [path],
        )?;
    }
    Ok(())
}
