//! 原生壳共享状态：核心状态 + 速贴会话 + 列表缓存。
//!
//! 所有窗口操作都经由 `slint::invoke_from_event_loop` 回到事件循环线程，
//! 这里只承载跨线程可安全访问的会话/缓存数据（Send + Sync）。

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::Mutex;

use floatpaste_core::domain::clip_item::ClipItemSummary;
use floatpaste_core::domain::settings::UserSetting;
use floatpaste_core::state::CoreState;
use floatpaste_core::theme::ThemeTokens;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

pub fn next_session_id() -> u64 {
    NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
}

/// 速贴会话：显示时捕获的目标窗口（粘贴/关闭时恢复其前台与焦点）
#[derive(Debug, Clone, Copy, Default)]
pub struct TargetSession {
    pub session_id: u64,
    pub target_window_hwnd: Option<isize>,
    pub target_focus_hwnd: Option<isize>,
}

/// 搜索会话：打开时捕获的回贴目标窗口（上屏/Esc/快捷键关闭时恢复其前台）
#[derive(Debug, Clone, Copy, Default)]
pub struct SearchSession {
    pub session_id: u64,
    pub target_window_hwnd: Option<isize>,
}

/// 编辑会话：正在编辑的条目与关闭后的返回目标（对齐旧版 EditorSession）
#[derive(Debug, Clone, Default)]
pub struct EditorSession {
    pub item_id: String,
    pub session_id: u64,
    /// 0=速贴 1=搜索
    pub return_to: u8,
    pub target_window_hwnd: Option<isize>,
    pub target_focus_hwnd: Option<isize>,
}

pub struct SharedState {
    pub core: CoreState,
    session: Mutex<TargetSession>,
    picker_active: AtomicBool,
    picker_epoch: AtomicU64,
    pub picker_hwnd: AtomicIsize,
    pub tooltip_hwnd: AtomicIsize,
    pub tray_menu_hwnd: AtomicIsize,
    search_active: AtomicBool,
    search_epoch: AtomicU64,
    pub search_hwnd: AtomicIsize,
    search_session: Mutex<SearchSession>,
    pub editor_hwnd: AtomicIsize,
    pub settings_hwnd: AtomicIsize,
    editor_session: Mutex<Option<EditorSession>>,
    /// 列表缓存：会话键（Enter/Esc 路径按 id 取条目，避免与 UI 行模型竞态）
    items: Mutex<Vec<ClipItemSummary>>,
    /// 搜索窗口结果列表缓存（分页累积，与速贴列表相互独立）
    search_items: Mutex<Vec<ClipItemSummary>>,
    /// 选中项 id 锚点：新剪贴插入列表头部时按 id 恢复，避免选区漂移
    selected_id: Mutex<Option<String>>,
    pub favorite_pending: AtomicBool,
    /// 最近一次全局快捷键注册失败的 (id, Win32 错误码) 列表
    /// （id 定义见 main::HOTKEY_ID_*），供设置页展示用户可见反馈
    hotkey_failures: Mutex<Vec<(u32, u32)>>,
    /// 是否已发过「管理员目标」托盘通知（每进程只发一次，不重复打扰）
    admin_target_notified: AtomicBool,
    /// 最近一次已写入全窗口的语义主题，用于跳过呼出路径的冗余重写
    applied_theme: Mutex<Option<ThemeTokens>>,
}

impl SharedState {
    pub fn new(core: CoreState) -> Self {
        Self {
            core,
            session: Mutex::new(TargetSession::default()),
            picker_active: AtomicBool::new(false),
            picker_epoch: AtomicU64::new(0),
            picker_hwnd: AtomicIsize::new(0),
            tooltip_hwnd: AtomicIsize::new(0),
            tray_menu_hwnd: AtomicIsize::new(0),
            search_active: AtomicBool::new(false),
            search_epoch: AtomicU64::new(0),
            search_hwnd: AtomicIsize::new(0),
            search_session: Mutex::new(SearchSession::default()),
            editor_hwnd: AtomicIsize::new(0),
            settings_hwnd: AtomicIsize::new(0),
            editor_session: Mutex::new(None),
            items: Mutex::new(Vec::new()),
            search_items: Mutex::new(Vec::new()),
            selected_id: Mutex::new(None),
            favorite_pending: AtomicBool::new(false),
            hotkey_failures: Mutex::new(Vec::new()),
            admin_target_notified: AtomicBool::new(false),
            applied_theme: Mutex::new(None),
        }
    }

    /// 设置读取：直接读核心缓存（CoreState 内 RwLock），保存路径写回后即生效
    pub fn current_settings(&self) -> UserSetting {
        self.core.current_settings().unwrap_or_default()
    }

    pub fn is_picker_active(&self) -> bool {
        self.picker_active.load(Ordering::SeqCst)
    }

    pub fn begin_picker_activation(&self) -> u64 {
        self.picker_active.store(true, Ordering::SeqCst);
        // 编辑往返沿用 session_id，但每次显示都必须使旧异步回调失效。
        self.picker_epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn picker_session_epoch(&self) -> u64 {
        self.picker_epoch.load(Ordering::SeqCst)
    }

    pub fn is_current_picker_activation(&self, epoch: u64) -> bool {
        self.is_picker_active() && self.picker_session_epoch() == epoch && !self.core.is_quitting()
    }

    pub fn end_picker_activation(&self) {
        self.picker_active.store(false, Ordering::SeqCst);
    }

    pub fn set_picker_session(&self, target: TargetSession) {
        *self
            .session
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = target;
    }

    pub fn picker_session(&self) -> TargetSession {
        self.session
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn is_search_active(&self) -> bool {
        self.search_active.load(Ordering::SeqCst)
    }

    pub fn begin_search_activation(&self) -> u64 {
        self.search_active.store(true, Ordering::SeqCst);
        // 会话代际：每次激活递增，焦点看门狗据此识别「自己启动的那一代」
        // 会话——上一代 watcher 的退出检查落在 sleep 醒后，若新会话已把
        // active 置回 true，旧 watcher 会误接管新会话并带着上一代的前台
        // 状态误判失焦自关
        self.search_epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn search_session_epoch(&self) -> u64 {
        self.search_epoch.load(Ordering::SeqCst)
    }

    pub fn end_search_activation(&self) {
        self.search_active.store(false, Ordering::SeqCst);
    }

    pub fn set_search_session(&self, session: SearchSession) {
        *self
            .search_session
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = session;
    }

    pub fn search_session(&self) -> SearchSession {
        *self
            .search_session
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn set_editor_session(&self, session: Option<EditorSession>) {
        *self
            .editor_session
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = session;
    }

    pub fn editor_session(&self) -> Option<EditorSession> {
        self.editor_session
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn set_search_items(&self, items: Vec<ClipItemSummary>) {
        *self
            .search_items
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = items;
    }

    pub fn set_search_favorite(&self, index: usize, id: &str, favorite: bool) -> bool {
        let mut items = self
            .search_items
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(item) = items.get_mut(index).filter(|item| item.id == id) else {
            return false;
        };
        item.is_favorited = favorite;
        true
    }

    pub fn remove_search_item(&self, id: &str) -> Option<usize> {
        let mut items = self
            .search_items
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let index = items.iter().position(|item| item.id == id)?;
        items.remove(index);
        Some(index)
    }

    pub fn search_items(&self) -> Vec<ClipItemSummary> {
        self.search_items
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn search_item_count(&self) -> usize {
        self.search_items
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }

    pub fn append_search_items(&self, page: &[ClipItemSummary]) {
        self.search_items
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .extend_from_slice(page);
    }

    pub fn search_item_index(&self, id: &str) -> Option<usize> {
        self.search_items
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .position(|item| item.id == id)
    }

    pub fn search_item_at(&self, index: usize) -> Option<ClipItemSummary> {
        self.search_items
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(index)
            .cloned()
    }

    pub fn set_items(&self, items: Vec<ClipItemSummary>) {
        self.items
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone_from(&items);
    }

    pub fn items(&self) -> Vec<ClipItemSummary> {
        self.items
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn picker_item_by_id(&self, id: &str) -> Option<(usize, ClipItemSummary)> {
        self.items
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .enumerate()
            .find(|(_, item)| item.id == id)
            .map(|(index, item)| (index, item.clone()))
    }

    pub fn item_at(&self, index: usize) -> Option<ClipItemSummary> {
        self.items
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(index)
            .cloned()
    }

    pub fn selected_id(&self) -> Option<String> {
        self.selected_id
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn set_selected_id(&self, id: Option<String>) {
        *self
            .selected_id
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = id;
    }

    pub fn set_hotkey_failures(&self, failures: Vec<(u32, u32)>) {
        *self
            .hotkey_failures
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = failures;
    }

    pub fn hotkey_failures(&self) -> Vec<(u32, u32)> {
        self.hotkey_failures
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// 首次调用返回 true 并置为已通知（托盘气泡的每进程一次节流）
    pub fn mark_admin_target_notified(&self) -> bool {
        !self.admin_target_notified.swap(true, Ordering::SeqCst)
    }

    pub fn applied_theme_matches(&self, tokens: &ThemeTokens) -> bool {
        self.applied_theme
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            == Some(tokens)
    }

    pub fn set_applied_theme(&self, tokens: ThemeTokens) {
        *self
            .applied_theme
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(tokens);
    }
}
