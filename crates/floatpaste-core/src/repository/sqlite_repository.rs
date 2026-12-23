use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, RwLock, TryLockError,
    },
    time::Duration,
};

use chrono::{DateTime, Utc};
use rusqlite::{
    params,
    types::{Value, ValueRef},
    Connection, InterruptHandle, OpenFlags, OptionalExtension, Row,
};
use tracing::warn;
use uuid::Uuid;

use crate::{
    domain::{
        clip_item::{
            ClipItemDetail, ClipItemSummary, NewClipFileItem, NewClipImageItem, NewClipTextItem,
            SearchFilters, SearchQuery, SearchResult, SearchSort, TagInfo, TextKind,
        },
        error::AppError,
        settings::StoredWindowPosition,
    },
    services::normalize_service::{build_file_preview, space_cjk_text},
};

/// SQLite 在 Windows 上的默认内存映射大小上限，单位为字节。
const MAIN_CONNECTION_MMAP_SIZE: i64 = 2_147_418_112;
const SEARCH_CACHE_SIZE_KIB: i64 = -2000;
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

struct KeywordPageSnapshot {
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

/// 列表/详情查询统一的标签聚合子查询：按 NOCASE 排序保证输出顺序确定，
/// 分隔符用 char(31)（SQLite 字符串字面量没有 \x 转义）。
const TAG_NAMES_SUBQUERY: &str = "COALESCE((
    SELECT GROUP_CONCAT(tag_name, char(31)) FROM (
      SELECT tag_name FROM clip_item_tags WHERE item_id = ci.id
      ORDER BY tag_name COLLATE NOCASE
    )
  ), '')";

/// Summary 查询统一的列清单。不再携带 `substr(full_text, 1, 3000)` 一类的
/// 全文截断载荷：列表只展示 preview，长文本由前端在悬停时按需请求 detail。
fn summary_select_columns() -> String {
    format!(
        "ci.id, ci.type, ci.preview_text, ci.source_app, ci.is_favorited,
       ci.image_path, ci.image_width, ci.image_height, ci.image_format, ci.file_size,
       ci.file_paths, ci.file_count, ci.total_size, ci.directory_count,
       ci.created_at, ci.updated_at, ci.last_used_at,
       {TAG_NAMES_SUBQUERY} AS tag_names, ci.text_kind, EXISTS(SELECT 1 FROM clip_text_formats f WHERE f.item_id = ci.id)"
    )
}

#[derive(Clone)]
pub struct SqliteRepository {
    pub(super) connection: Arc<Mutex<Connection>>,
    /// 磁盘库专用的独立只读连接，避免后台搜索与剪贴板写入互斥。
    search_connection: Option<Arc<Mutex<Connection>>>,
    search_interrupt: Option<Arc<InterruptHandle>>,
    search_cancel_epoch: Arc<AtomicU64>,
    write_version: Arc<AtomicU64>,
    keyword_page_cache: Arc<Mutex<Option<KeywordPageSnapshot>>>,
    /// 速贴窗口几何缓存：None 表示尚未从库加载，避免呼出热路径重复竞争 SQLite 锁
    pub(super) picker_window_state_cache: Arc<RwLock<Option<Option<StoredWindowPosition>>>>,
    /// 数据库文件路径，供 VACUUM 等独占型维护操作开独立连接使用
    path: PathBuf,
}

impl SqliteRepository {
    pub fn new(path: &Path) -> Result<Self, AppError> {
        let connection = Connection::open(path)?;
        // 残留进程或外部工具短暂持锁时等待重试，而不是立即 SQLITE_BUSY 失败
        connection.busy_timeout(Duration::from_secs(5))?;
        // 单用户低频读写，默认 2MB 页缓存收紧到 1MB
        connection.pragma_update(None, "cache_size", -1000)?;
        super::schema::initialize_database(&connection, path)?;
        connection.pragma_update(None, "mmap_size", MAIN_CONNECTION_MMAP_SIZE)?;
        let (search_connection, search_interrupt) = open_search_connection(path);
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            search_connection,
            search_interrupt,
            search_cancel_epoch: Arc::new(AtomicU64::new(0)),
            write_version: Arc::new(AtomicU64::new(0)),
            keyword_page_cache: Arc::new(Mutex::new(None)),
            picker_window_state_cache: Arc::new(RwLock::new(None)),
            path: path.to_path_buf(),
        })
    }

    fn bump_write_version(&self) {
        self.write_version.fetch_add(1, Ordering::Release);
        *self
            .keyword_page_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    fn lock_read_connection(&self) -> Result<MutexGuard<'_, Connection>, AppError> {
        if let Some(search_conn) = &self.search_connection {
            Ok(search_conn.lock()?)
        } else {
            Ok(self.connection.lock()?)
        }
    }

    pub fn begin_search_epoch(&self) -> u64 {
        let epoch = self.search_cancel_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(handle) = &self.search_interrupt {
            handle.interrupt();
        }
        epoch
    }

    pub fn interrupt_search(&self) {
        self.search_cancel_epoch.fetch_add(1, Ordering::SeqCst);
        if let Some(handle) = &self.search_interrupt {
            handle.interrupt();
        }
    }

    pub fn is_search_epoch_current(&self, cancel_epoch: u64) -> bool {
        self.search_cancel_epoch.load(Ordering::SeqCst) == cancel_epoch
    }

    pub fn clear_search_cache(&self) {
        *self
            .keyword_page_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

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

fn open_search_connection(
    path: &Path,
) -> (Option<Arc<Mutex<Connection>>>, Option<Arc<InterruptHandle>>) {
    if path.as_os_str().is_empty() || path == Path::new(":memory:") {
        return (None, None);
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = match Connection::open_with_flags(path, flags) {
        Ok(connection) => connection,
        Err(error) => {
            warn!(error = %error, "打开独立只读搜索连接失败，回退主连接");
            return (None, None);
        }
    };
    if let Err(error) = connection
        .busy_timeout(Duration::from_secs(5))
        .and_then(|()| connection.pragma_update(None, "query_only", true))
        .and_then(|()| connection.pragma_update(None, "cache_size", SEARCH_CACHE_SIZE_KIB))
        .and_then(|()| connection.pragma_update(None, "mmap_size", MAIN_CONNECTION_MMAP_SIZE))
    {
        warn!(error = %error, "配置独立只读搜索连接失败，回退主连接");
        return (None, None);
    }
    let handle = Arc::new(connection.get_interrupt_handle());
    (Some(Arc::new(Mutex::new(connection))), Some(handle))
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

/// 删除一组条目的 FTS 行及映射。
///
/// 有效映射依赖「每个条目只有一条索引行」的写入契约；在此前提下，成功返回后
/// 这组 id 对应的索引行和映射行均已移除。映射缺失或失效的 id（如旧版本二进制
/// 写入的索引行）退回按 item_id 扫描删除；映射有效但另有多余索引行的条目
/// 不在此清理。
fn delete_fts_rows<'a>(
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

fn queue_image_deletion(connection: &Connection, path: &str) -> Result<(), AppError> {
    if !path.is_empty() {
        connection.execute(
            "INSERT OR IGNORE INTO pending_image_deletions(image_path) VALUES(?1)",
            [path],
        )?;
    }
    Ok(())
}

/// 清理不再被任何关联引用的标签行（孤儿标签）。
///
/// 软删条目的 `clip_item_tags` 关联保留（保留期即误删缓冲），因此仅被
/// 软删条目引用的标签不会被清——勿改成 join clip_items 过滤，那会破坏
/// 恢复语义。
fn prune_orphan_tags(transaction: &Connection) -> Result<(), AppError> {
    transaction.execute(
        "DELETE FROM tags WHERE NOT EXISTS (
            SELECT 1 FROM clip_item_tags WHERE clip_item_tags.tag_name = tags.name
        )",
        [],
    )?;
    Ok(())
}

/// 按数据库当前内容整行重写条目的 FTS 行（含 tags 列）。
/// 条目不存在或已软删时仅清理残留行。
fn rewrite_item_fts_row(transaction: &Connection, id: &str) -> Result<(), AppError> {
    delete_fts_rows(transaction, [id])?;
    insert_item_fts_row(transaction, id)
}

/// 批量版 `rewrite_item_fts_row`：整组条目统一删除索引行，再逐条重插。
/// `ids` 须无重复——重复的 id 会插入两条索引行。
fn rewrite_items_fts_rows(transaction: &Connection, ids: &[String]) -> Result<(), AppError> {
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
fn record_fts_rowid(connection: &Connection, id: &str) -> Result<(), AppError> {
    connection.execute(
        "INSERT OR REPLACE INTO clip_item_fts_map(item_id, fts_rowid)
         VALUES(?1, last_insert_rowid())",
        [id],
    )?;
    Ok(())
}

/// 把 char(31) 拼接的标签聚合结果拆为字符串数组。
fn parse_tags(tag_names: String) -> Vec<String> {
    if tag_names.is_empty() {
        Vec::new()
    } else {
        tag_names.split('\u{1f}').map(str::to_string).collect()
    }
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

fn prefix(alias: &str) -> String {
    if alias.is_empty() {
        String::new()
    } else {
        format!("{alias}.")
    }
}

fn activity_order_clause(alias: &str) -> String {
    format!(
        "COALESCE({0}last_used_at, {0}created_at) DESC,
         {0}created_at DESC,
         {0}rowid DESC",
        prefix(alias)
    )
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

fn map_summary_row(row: &Row<'_>) -> rusqlite::Result<ClipItemSummary> {
    let r#type: String = row.get(1)?;
    let preview_text: String = row.get(2)?;
    let file_paths = parse_file_paths(row.get::<_, String>(10)?);
    let file_count: i32 = row.get(11)?;
    let stored_total_size: Option<i64> = row.get(12)?;
    let stored_directory_count: i32 = row.get(13)?;
    let resolved_file_fields = resolve_file_clip_fields(
        &r#type,
        &file_paths,
        file_count,
        stored_directory_count,
        stored_total_size,
    );

    Ok(ClipItemSummary {
        has_html: row.get(19)?,
        id: row.get(0)?,
        r#type,
        content_preview: resolved_file_fields.content_preview.unwrap_or(preview_text),
        source_app: row.get(3)?,
        is_favorited: row.get::<_, i64>(4)? == 1,
        file_count: resolved_file_fields.file_count,
        directory_count: resolved_file_fields.directory_count,
        created_at: timestamp_to_iso(row.get_ref(14)?),
        updated_at: timestamp_to_iso(row.get_ref(15)?),
        last_used_at: optional_timestamp_to_iso(row.get_ref(16)?),
        image_path: row.get(5)?,
        image_width: row.get(6)?,
        image_height: row.get(7)?,
        image_format: row.get(8)?,
        file_size: row.get(9)?,
        tags: parse_tags(row.get::<_, String>(17)?),
        text_kind: TextKind::parse(&row.get::<_, String>(18)?),
    })
}

fn map_detail_row(row: &Row<'_>) -> rusqlite::Result<ClipItemDetail> {
    let r#type: String = row.get(1)?;
    let preview_text: String = row.get(2)?;
    let file_paths = parse_file_paths(row.get::<_, String>(16)?);
    let file_count: i32 = row.get(17)?;
    let stored_total_size: Option<i64> = row.get(18)?;
    let stored_directory_count: i32 = row.get(19)?;
    let resolved_file_fields = resolve_file_clip_fields(
        &r#type,
        &file_paths,
        file_count,
        stored_directory_count,
        stored_total_size,
    );

    Ok(ClipItemDetail {
        has_html: row.get(22)?,
        html_bytes: row.get(23)?,
        id: row.get(0)?,
        r#type,
        content_preview: resolved_file_fields.content_preview.unwrap_or(preview_text),
        full_text: row.get(3)?,
        search_text: row.get(4)?,
        source_app: row.get(5)?,
        is_favorited: row.get::<_, i64>(6)? == 1,
        created_at: timestamp_to_iso(row.get_ref(7)?),
        updated_at: timestamp_to_iso(row.get_ref(8)?),
        last_used_at: optional_timestamp_to_iso(row.get_ref(9)?),
        hash: row.get(10)?,
        image_path: row.get(11)?,
        image_width: row.get(12)?,
        image_height: row.get(13)?,
        image_format: row.get(14)?,
        file_size: row.get(15)?,
        file_paths,
        file_count: resolved_file_fields.file_count,
        directory_count: resolved_file_fields.directory_count,
        total_size: resolved_file_fields.total_size,
        tags: parse_tags(row.get::<_, String>(20)?),
        text_kind: TextKind::parse(&row.get::<_, String>(21)?),
    })
}

fn parse_file_paths(file_paths_str: String) -> Vec<String> {
    serde_json::from_str(&file_paths_str).unwrap_or_else(|error| {
        warn!("解析 file_paths JSON 失败: {error}");
        Vec::new()
    })
}

#[derive(Debug, Clone)]
struct ResolvedFileClipFields {
    content_preview: Option<String>,
    file_count: i32,
    directory_count: i32,
    total_size: Option<i64>,
}

/// 解析文件条目的展示字段。统计值在录入时已随 `save_file_item` 落库，
/// 读取时不再对每个路径做文件系统探测——剪贴板文件清单在复制时刻就已固定，
/// 事后重算既昂贵（每行多次 stat）也不会产生不同结果。
fn resolve_file_clip_fields(
    clip_type: &str,
    file_paths: &[String],
    stored_file_count: i32,
    stored_directory_count: i32,
    stored_total_size: Option<i64>,
) -> ResolvedFileClipFields {
    if clip_type != "file" {
        return ResolvedFileClipFields {
            content_preview: None,
            file_count: stored_file_count,
            directory_count: stored_directory_count,
            total_size: stored_total_size,
        };
    }

    // 兜底：早期版本入库的行可能缺统计值，用路径清单长度补齐 file_count。
    let file_count = if stored_file_count > 0 {
        stored_file_count
    } else {
        file_paths.len() as i32
    };
    let directory_count = stored_directory_count.clamp(0, file_count);
    let total_size = if directory_count > 0 {
        None
    } else {
        stored_total_size
    };

    ResolvedFileClipFields {
        content_preview: (!file_paths.is_empty()).then(|| build_file_preview(file_paths)),
        file_count,
        directory_count,
        total_size,
    }
}

fn timestamp_to_iso(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Integer(timestamp) => {
            if let Some(date) = DateTime::<Utc>::from_timestamp_millis(timestamp) {
                return date.to_rfc3339();
            }
            warn!("遇到非法时间戳: {timestamp}");
            Utc::now().to_rfc3339()
        }
        other => {
            warn!("时间戳字段类型异常: {:?}", other.data_type());
            Utc::now().to_rfc3339()
        }
    }
}

fn optional_timestamp_to_iso(value: ValueRef<'_>) -> Option<String> {
    match value {
        ValueRef::Null => None,
        _ => Some(timestamp_to_iso(value)),
    }
}

fn bool_to_i64(value: bool) -> i64 {
    if value {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use chrono::{Duration, Utc};
    use rusqlite::{params, Connection};

    use super::super::settings::PICKER_WINDOW_STATE_KEY;
    use super::{bool_to_i64, space_cjk_text, SqliteRepository};
    use crate::domain::{
        clip_item::{
            ClipType, NewClipFileItem, NewClipImageItem, NewClipTextItem, NormalizedClipFile,
            NormalizedClipImage, NormalizedClipText, SearchFilters, SearchQuery, SearchSort,
            TextKind,
        },
        error::AppError,
        settings::StoredWindowPosition,
    };
    use crate::services::normalize_service::NormalizeService;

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
        let indexed =
            read_pairs("SELECT item_id, rowid FROM clip_items_fts ORDER BY item_id, rowid");
        let mapped = read_pairs(
            "SELECT item_id, fts_rowid FROM clip_item_fts_map ORDER BY item_id, fts_rowid",
        );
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

    /// 回归测试：当用户重新复制与历史记录中已有项完全相同的内容时，
    /// 该已有项应被置顶，即便它之前曾被粘贴使用过（last_used_at 非空）。
    ///
    /// 复现条件：列表排序键为 `COALESCE(last_used_at, created_at) DESC`。
    /// 若 bump_item 只更新 created_at 而不动 last_used_at，
    /// 对 last_used_at 已有值的记录，重新复制时其排序位置不会变化。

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
}
