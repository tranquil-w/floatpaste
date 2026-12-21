//! 搜索多选只跨窗口保存 ID。每次显式操作重新捕获搜索会话，绝不自动切换输入框。
use crate::{app::App, SearchWindow};
use floatpaste_core::{
    domain::{clip_item::ClipItemDetail, error::AppError},
    services::input_limits::validate_text,
};
use slint::Model;
use std::cell::RefCell;

#[derive(Default)]
struct Selection {
    active: bool,
    ids: Vec<String>,
    pending: Option<u64>,
}
thread_local! {static SELECTION:RefCell<Selection>=RefCell::default();}

pub fn active() -> bool {
    SELECTION.with(|s| s.borrow().active)
}
pub fn ordinal(id: &str) -> i32 {
    SELECTION.with(|s| {
        s.borrow()
            .ids
            .iter()
            .position(|v| v == id)
            .map_or(0, |i| i as i32 + 1)
    })
}

fn sync(app: &App) {
    app.with_search(|win| {
        let (enabled, count, busy) = SELECTION.with(|s| {
            let s = s.borrow();
            (s.active, s.ids.len(), s.pending.is_some())
        });
        win.set_batching(enabled);
        win.set_batch_count(count as i32);
        win.set_batch_busy(busy);
        win.set_actions_menu_row(-1);
        let rows = win.get_rows();
        for i in 0..rows.row_count() {
            if let Some(mut row) = rows.row_data(i) {
                let n = ordinal(row.id.as_str());
                if row.ordinal != n {
                    row.ordinal = n;
                    rows.set_row_data(i, row);
                }
            }
        }
    });
}

pub fn clear(app: &App) {
    SELECTION.with(|s| *s.borrow_mut() = Selection::default());
    sync(app);
}
pub fn remove(app: &App, id: &str) {
    if ordinal(id) == 0 {
        return;
    }
    SELECTION.with(|s| {
        let mut s = s.borrow_mut();
        s.ids.retain(|v| v != id);
        s.pending = None;
    });
    sync(app);
}

pub fn select(app: &App, index: usize) -> bool {
    if !active() {
        return false;
    }
    if let Some(item) = app.state.search_item_at(index) {
        SELECTION.with(|slot| {
            let mut s = slot.borrow_mut();
            if s.pending.is_some() {
                return;
            }
            if let Some(i) = s.ids.iter().position(|id| id == &item.id) {
                s.ids.remove(i);
            } else if s.ids.len() < 50 {
                s.ids.push(item.id);
            } else {
                crate::tray::notify_failure("一次最多选择 50 项");
            }
        });
        sync(app);
    }
    true
}

// 统一处理发布失败、取消、后台提前返回。旧任务不能消费新选择。
pub struct Ticket {
    app: App,
    token: u64,
    pub ids: Vec<String>,
    pub completed: bool,
}
impl Selection {
    fn finish(&mut self, token: u64, completed: bool, ids: &[String]) -> bool {
        if self.pending != Some(token) {
            return false;
        }
        self.pending = None;
        if completed {
            self.ids.retain(|id| !ids.contains(id));
            self.active = !self.ids.is_empty();
        }
        true
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        let (app, token, completed, ids) = (
            self.app.clone(),
            self.token,
            self.completed,
            std::mem::take(&mut self.ids),
        );
        let _ = slint::invoke_from_event_loop(move || {
            if SELECTION.with(|slot| slot.borrow_mut().finish(token, completed, &ids)) {
                sync(&app);
            }
        });
    }
}

fn part(item: &ClipItemDetail) -> Result<String, AppError> {
    match item.r#type.as_str() {
        "text" => Ok(item.full_text.clone()),
        "file" if !item.file_paths.is_empty() => Ok(item.file_paths.join("\r\n")),
        _ => Err(AppError::Message(
            "只能合并文本和文件路径，图片请用连续粘贴".into(),
        )),
    }
}

pub(crate) fn merge_text(
    repo: &floatpaste_core::repository::sqlite_repository::SqliteRepository,
    ids: &[String],
    current: impl Fn() -> bool,
) -> Result<ClipItemDetail, AppError> {
    if ids.len() < 2 {
        return Err(AppError::Message("请至少选择两项".into()));
    }
    let mut detail = repo.get_item_detail(&ids[0])?;
    let mut text = part(&detail)?;
    for id in &ids[1..] {
        if !current() {
            return Err(AppError::OperationCancelled);
        }
        text.push_str("\r\n");
        text.push_str(&part(&repo.get_item_detail(id)?)?);
        validate_text(&text)?;
    }
    detail.r#type = "text".into();
    detail.full_text = text;
    detail.file_paths.clear();
    detail.has_html = false;
    detail.html_bytes = None;
    Ok(detail)
}
fn start(app: &App, merge: bool) {
    if !app.state.is_search_active() || app.core().session_locked() {
        return;
    }
    let owner = app
        .state
        .search_hwnd
        .load(std::sync::atomic::Ordering::SeqCst);
    let token = crate::app_state::next_session_id();
    let Some(ids) = SELECTION.with(|slot| {
        let mut s = slot.borrow_mut();
        if s.pending.is_some() || s.ids.is_empty() || (merge && s.ids.len() < 2) {
            return None;
        }
        s.pending = Some(token);
        Some(if merge {
            s.ids.clone()
        } else {
            vec![s.ids[0].clone()]
        })
    }) else {
        return;
    };
    sync(app);
    let app = app.clone();
    let epoch = app.state.search_session_epoch();
    let generation = app.core().privacy_generation();
    let ticket = Ticket {
        app: app.clone(),
        token,
        ids,
        completed: false,
    };
    std::thread::spawn(move || {
        let result = (|| {
            let repo = &app.core().repository;
            if !merge {
                return repo.get_item_for_paste(&ticket.ids[0]);
            }
            merge_text(repo, &ticket.ids, || {
                app.core().privacy_generation() == generation
                    && app.state.is_search_active()
                    && app.state.search_session_epoch() == epoch
            })
        })();
        let _ = slint::invoke_from_event_loop(move || {
            // 失焦看门狗下一次轮询前可能已有别的窗口接管前台。
            if floatpaste_core::platform::windows::active_app::ActiveAppResolver::current_foreground_hwnd()!=Some(owner)
                || !app.state.is_search_active()
                || app.state.search_session_epoch() != epoch
                || app.core().privacy_generation() != generation
                || !SELECTION.with(|s| s.borrow().pending == Some(token))
            {
                return;
            }
            match result.and_then(|d| crate::paste_flow::publish_batch(&app, d, generation, ticket))
            {
                Ok(()) | Err(AppError::OperationCancelled) => {}
                Err(e) => {
                    crate::tray::notify_failure(&format!("上屏失败：{e}"));
                }
            }
        });
    });
}

pub fn wire(app: &App, win: &SearchWindow) {
    let a = app.clone();
    win.on_batch_toggle(move || {
        if active() {
            clear(&a);
        } else {
            SELECTION.with(|s| s.borrow_mut().active = true);
            sync(&a);
        }
    });
    let a = app.clone();
    win.on_batch_paste(move |merge| start(&a, merge));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_completed_current_attempt_advances_queue() {
        let ids = vec!["b".to_string(), "a".to_string()];
        let mut selection = Selection {
            active: true,
            ids: ids.clone(),
            pending: Some(2),
        };
        assert!(!selection.finish(1, true, &ids));
        assert!(selection.finish(2, false, &ids));
        assert_eq!(selection.ids, ids);
        selection.pending = Some(3);
        assert!(selection.finish(3, true, &ids[..1]));
        assert_eq!(selection.ids, ["a"]);
        selection.pending = Some(4);
        assert!(selection.finish(4, true, &ids[1..]));
        assert!(!selection.active);
    }
}
