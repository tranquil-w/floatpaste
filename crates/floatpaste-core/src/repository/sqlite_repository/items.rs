use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use uuid::Uuid;

use crate::{
    domain::{
        clip_item::{
            ClipItemDetail, ClipItemSummary, NewClipFileItem, NewClipImageItem, NewClipTextItem,
        },
        error::AppError,
    },
    services::normalize_service::space_cjk_text,
};

use super::{
    fts::{delete_fts_rows, record_fts_rowid, rewrite_item_fts_row},
    mapping::{
        activity_order_clause, bool_to_i64, map_detail_row, map_summary_row,
        summary_select_columns, TAG_NAMES_SUBQUERY,
    },
    SqliteRepository,
};

impl SqliteRepository {
    pub fn save_text_item(&self, item: &NewClipTextItem) -> Result<ClipItemDetail, AppError> {
        let now = Utc::now().timestamp_millis();
        let id = Uuid::new_v4().to_string();
        {
            let connection = self.connection.lock()?;
            let transaction = connection.unchecked_transaction()?;
            transaction.execute(
                "INSERT INTO clip_items(
                    id, type, full_text, preview_text, search_text, source_app,
                    is_favorited, hash, created_at, updated_at, last_used_at, deleted_at,
                    image_path, image_width, image_height, image_format, file_size, file_paths, file_count, total_size, directory_count, text_kind
                ) VALUES(?1, 'text', ?2, ?3, ?4, ?5, 0, ?6, ?7, ?7, NULL, NULL, NULL, NULL, NULL, NULL, NULL, '[]', 0, NULL, 0, ?8)",
                params![
                    id,
                    item.normalized.full_text,
                    item.normalized.preview_text,
                    item.normalized.search_text,
                    item.source_app,
                    item.normalized.hash,
                    now,
                    item.normalized.text_kind.as_str()
                ],
            )?;
            transaction.execute(
                "INSERT INTO clip_items_fts(item_id, full_text, search_text, source_app, tags)
                 VALUES(?1, ?2, ?3, ?4, '')",
                params![
                    id,
                    space_cjk_text(&item.normalized.full_text),
                    space_cjk_text(&item.normalized.search_text),
                    item.source_app.as_deref().map(space_cjk_text),
                ],
            )?;
            record_fts_rowid(&transaction, &id)?;
            if let Some(html) = &item.normalized.html_bytes {
                transaction.execute(
                    "INSERT INTO clip_text_formats(item_id, html_bytes) VALUES(?1, ?2)",
                    params![id, html],
                )?;
            }
            transaction.commit()?;
        }
        self.bump_write_version();
        self.get_item_detail(&id)
    }

    pub fn save_image_item(&self, item: &NewClipImageItem) -> Result<ClipItemDetail, AppError> {
        let now = Utc::now().timestamp_millis();
        let id = Uuid::new_v4().to_string();
        {
            let connection = self.connection.lock()?;
            let transaction = connection.unchecked_transaction()?;
            transaction.execute(
                "INSERT INTO clip_items(
                    id, type, full_text, preview_text, search_text, source_app,
                    is_favorited, hash, created_at, updated_at, last_used_at, deleted_at,
                    image_path, image_width, image_height, image_format, file_size, file_paths, file_count, total_size, directory_count
                ) VALUES(?1, 'image', '', ?2, ?3, ?4, 0, ?5, ?6, ?6, NULL, NULL, ?7, ?8, ?9, ?10, ?11, '[]', 0, NULL, 0)",
                params![
                    id,
                    item.normalized.preview_text,
                    item.normalized.search_text,
                    item.source_app,
                    item.normalized.hash,
                    now,
                    item.normalized.image_path,
                    item.normalized.image_width,
                    item.normalized.image_height,
                    item.normalized.image_format,
                    item.normalized.file_size
                ],
            )?;
            transaction.execute(
                "INSERT INTO clip_items_fts(item_id, full_text, search_text, source_app, tags)
                 VALUES(?1, '', ?2, ?3, '')",
                params![
                    id,
                    space_cjk_text(&item.normalized.search_text),
                    item.source_app.as_deref().map(space_cjk_text),
                ],
            )?;
            record_fts_rowid(&transaction, &id)?;
            transaction.commit()?;
        }
        self.bump_write_version();
        self.get_item_detail(&id)
    }

    pub fn save_file_item(&self, item: &NewClipFileItem) -> Result<ClipItemDetail, AppError> {
        let now = Utc::now().timestamp_millis();
        let id = Uuid::new_v4().to_string();
        let file_paths_json = serde_json::to_string(&item.normalized.file_paths)?;
        {
            let connection = self.connection.lock()?;
            let transaction = connection.unchecked_transaction()?;
            transaction.execute(
                "INSERT INTO clip_items(
                    id, type, full_text, preview_text, search_text, source_app,
                    is_favorited, hash, created_at, updated_at, last_used_at, deleted_at,
                    image_path, image_width, image_height, image_format, file_size, file_paths, file_count, total_size, directory_count
                ) VALUES(?1, 'file', '', ?2, ?3, ?4, 0, ?5, ?6, ?6, NULL, NULL, NULL, NULL, NULL, NULL, NULL, ?7, ?8, ?9, ?10)",
                params![
                    id,
                    item.normalized.preview_text,
                    item.normalized.search_text,
                    item.source_app,
                    item.normalized.hash,
                    now,
                    file_paths_json,
                    item.normalized.file_count,
                    item.normalized.total_size,
                    item.normalized.directory_count
                ],
            )?;
            transaction.execute(
                "INSERT INTO clip_items_fts(item_id, full_text, search_text, source_app, tags)
                 VALUES(?1, '', ?2, ?3, '')",
                params![
                    id,
                    space_cjk_text(&item.normalized.search_text),
                    item.source_app.as_deref().map(space_cjk_text),
                ],
            )?;
            record_fts_rowid(&transaction, &id)?;
            transaction.commit()?;
        }
        self.bump_write_version();
        self.get_item_detail(&id)
    }

    pub fn list_recent(&self, limit: u32) -> Result<Vec<ClipItemSummary>, AppError> {
        let connection = self.connection.lock()?;
        let sql = format!(
            "SELECT {}
             FROM clip_items ci
             WHERE ci.deleted_at IS NULL
             ORDER BY {}
             LIMIT ?1",
            summary_select_columns(),
            activity_order_clause("ci"),
        );
        let mut statement = connection.prepare(&sql)?;
        let rows = statement.query_map([limit], map_summary_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn list_favorites(&self, limit: u32) -> Result<Vec<ClipItemSummary>, AppError> {
        let connection = self.connection.lock()?;
        let sql = format!(
            "SELECT {}
             FROM clip_items ci
             WHERE ci.deleted_at IS NULL AND ci.is_favorited = 1
             ORDER BY {}
             LIMIT ?1",
            summary_select_columns(),
            activity_order_clause("ci"),
        );
        let mut statement = connection.prepare(&sql)?;
        let rows = statement.query_map([limit], map_summary_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// 按 id 读取单条 Summary，供事件载荷在变更后取最新快照。
    pub fn get_item_summary(&self, id: &str) -> Result<ClipItemSummary, AppError> {
        let connection = self.connection.lock()?;
        connection
            .query_row(
                &format!(
                    "SELECT {}
                     FROM clip_items ci
                     WHERE ci.id = ?1 AND ci.deleted_at IS NULL",
                    summary_select_columns()
                ),
                [id],
                map_summary_row,
            )
            .map_err(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => AppError::ItemNotFound,
                other => AppError::Sqlite(other),
            })
    }

    pub fn get_item_detail(&self, id: &str) -> Result<ClipItemDetail, AppError> {
        self.get_item_detail_with_formats(id, false)
    }

    pub fn get_item_for_paste(&self, id: &str) -> Result<ClipItemDetail, AppError> {
        self.get_item_detail_with_formats(id, true)
    }

    fn get_item_detail_with_formats(
        &self,
        id: &str,
        include_html: bool,
    ) -> Result<ClipItemDetail, AppError> {
        let html_column = if include_html {
            "(SELECT f.html_bytes FROM clip_text_formats f WHERE f.item_id = ci.id)"
        } else {
            "NULL"
        };
        let connection = self.connection.lock()?;
        let mut statement = connection.prepare(&format!(
            "SELECT ci.id, ci.type, ci.preview_text, ci.full_text, ci.search_text, ci.source_app,
                    ci.is_favorited, ci.created_at, ci.updated_at, ci.last_used_at, ci.hash,
                    ci.image_path, ci.image_width, ci.image_height, ci.image_format, ci.file_size,
                    ci.file_paths, ci.file_count, ci.total_size, ci.directory_count,
                    {TAG_NAMES_SUBQUERY} AS tag_names, ci.text_kind, EXISTS(SELECT 1 FROM clip_text_formats f WHERE f.item_id = ci.id), {html_column}
             FROM clip_items ci
             WHERE ci.id = ?1 AND ci.deleted_at IS NULL"
        ))?;

        statement
            .query_row([id], map_detail_row)
            .map_err(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => AppError::ItemNotFound,
                other => AppError::Sqlite(other),
            })
    }

    pub fn update_text(
        &self,
        id: &str,
        text: &NewClipTextItem,
    ) -> Result<ClipItemDetail, AppError> {
        let now = Utc::now().timestamp_millis();
        {
            let connection = self.connection.lock()?;
            let transaction = connection.unchecked_transaction()?;
            transaction.execute(
                "UPDATE clip_items
                 SET full_text = ?2, preview_text = ?3, search_text = ?4, source_app = COALESCE(source_app, ?5),
                     hash = ?6, text_kind = ?7, updated_at = ?8
                 WHERE id = ?1 AND deleted_at IS NULL",
                params![
                    id,
                    text.normalized.full_text,
                    text.normalized.preview_text,
                    text.normalized.search_text,
                    text.source_app,
                    text.normalized.hash,
                    text.normalized.text_kind.as_str(),
                    now
                ],
            )?;
            transaction.execute("DELETE FROM clip_text_formats WHERE item_id = ?1", [id])?;
            rewrite_item_fts_row(&transaction, id)?;
            transaction.commit()?;
        }
        self.bump_write_version();
        self.get_item_detail(id)
    }

    /// 判断条目是否存在且未软删。
    pub fn item_exists(&self, id: &str) -> Result<bool, AppError> {
        let connection = self.connection.lock()?;
        Ok(connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM clip_items WHERE id = ?1 AND deleted_at IS NULL)",
            [id],
            |row| row.get(0),
        )?)
    }

    pub fn delete_item(&self, id: &str) -> Result<(), AppError> {
        let now = Utc::now().timestamp_millis();
        let connection = self.connection.lock()?;
        let transaction = connection.unchecked_transaction()?;
        let changed = transaction.execute(
            "UPDATE clip_items SET deleted_at = ?2, updated_at = ?2 WHERE id = ?1 AND deleted_at IS NULL",
            params![id, now],
        )?;
        if changed == 0 {
            return Err(AppError::ItemNotFound);
        }
        delete_fts_rows(&transaction, [id])?;
        transaction.commit()?;
        self.bump_write_version();
        Ok(())
    }

    /// 恢复旧行及其索引，不覆盖删除后重新复制的同内容条目。
    pub(crate) fn restore_item(&self, id: &str) -> Result<(), AppError> {
        let connection = self.connection.lock()?;
        let transaction = connection.unchecked_transaction()?;
        let changed = transaction.execute(
            "UPDATE clip_items SET deleted_at = NULL, updated_at = ?2
             WHERE id = ?1 AND deleted_at IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM clip_items live
                               WHERE live.hash = clip_items.hash AND live.deleted_at IS NULL)",
            params![id, Utc::now().timestamp_millis()],
        )?;
        if changed == 0 {
            return Err(AppError::Message("条目已清理、已恢复或存在相同内容".into()));
        }
        rewrite_item_fts_row(&transaction, id)?;
        transaction.commit()?;
        self.bump_write_version();
        Ok(())
    }

    pub fn set_favorited(&self, id: &str, value: bool) -> Result<(), AppError> {
        let connection = self.connection.lock()?;
        connection.execute(
            "UPDATE clip_items SET is_favorited = ?2, updated_at = ?3 WHERE id = ?1 AND deleted_at IS NULL",
            params![id, bool_to_i64(value), Utc::now().timestamp_millis()],
        )?;
        drop(connection);
        self.bump_write_version();
        Ok(())
    }

    pub fn mark_used(&self, id: &str) -> Result<(), AppError> {
        let now = Utc::now().timestamp_millis();
        let connection = self.connection.lock()?;
        connection.execute(
            "UPDATE clip_items SET last_used_at = ?2, updated_at = ?2 WHERE id = ?1 AND deleted_at IS NULL",
            params![id, now],
        )?;
        drop(connection);
        self.bump_write_version();
        Ok(())
    }

    /// 查找（未删除的）具有相同 hash 的现有记录，返回其 id
    pub fn find_existing_by_hash(&self, hash: &str) -> Result<Option<String>, AppError> {
        let connection = self.connection.lock()?;
        let id = connection
            .query_row(
                "SELECT id FROM clip_items WHERE hash = ?1 AND deleted_at IS NULL LIMIT 1",
                params![hash],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(id)
    }

    /// 刷新指定记录的 created_at、updated_at 和 last_used_at 到当前时间，使其排到列表顶部。
    ///
    /// 调用场景：用户重新复制了与历史记录中某项完全相同的内容，去重命中后置顶已有项。
    /// 列表排序为 `COALESCE(last_used_at, created_at) DESC`：
    /// - 若仅刷新 created_at，曾被 mark_used 的记录（last_used_at 已设旧值）排序键
    ///   仍指向旧的 last_used_at，无法置顶。
    /// - 因此这里同时刷新 last_used_at。语义上，"重新复制相同内容"本身就是一次
    ///   活跃互动（与粘贴同类），将其计入 last_used_at 与用户对"最近使用"的直觉一致。
    pub fn bump_item(&self, id: &str) -> Result<ClipItemDetail, AppError> {
        let now = Utc::now().timestamp_millis();
        {
            let connection = self.connection.lock()?;
            connection.execute(
                "UPDATE clip_items SET created_at = ?2, updated_at = ?2, last_used_at = ?2 WHERE id = ?1 AND deleted_at IS NULL",
                params![id, now],
            )?;
        }
        self.bump_write_version();
        self.get_item_detail(id)
    }
}
