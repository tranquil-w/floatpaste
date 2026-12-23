use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, RwLock,
    },
    time::Duration,
};

use rusqlite::{Connection, InterruptHandle, OpenFlags};
use tracing::warn;

use crate::domain::{error::AppError, settings::StoredWindowPosition};

use search::KeywordPageSnapshot;

mod fts;
mod items;
mod maintenance;
mod mapping;
mod search;
mod tags;
#[cfg(test)]
mod tests;

/// SQLite 在 Windows 上的默认内存映射大小上限，单位为字节。
const MAIN_CONNECTION_MMAP_SIZE: i64 = 2_147_418_112;
const SEARCH_CACHE_SIZE_KIB: i64 = -2000;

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
