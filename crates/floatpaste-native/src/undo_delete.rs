//! 最近一次单条删除的撤销入口。仅在事件循环中保存 ID，不缓存正文或载荷。
use std::cell::RefCell;
use std::time::{Duration, Instant};

use floatpaste_core::domain::error::AppError;
use floatpaste_core::services::clip_service::ClipService;

use crate::{app::App, picker, search, thumbnails, tray};

const UNDO_WINDOW: Duration = Duration::from_secs(10);

thread_local! {
    static LAST: RefCell<Option<(String, Instant)>> = const { RefCell::new(None) };
    static EXPIRY: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
}

fn show(app: &App, visible: bool) {
    app.with_picker(|win| win.set_can_undo_delete(visible));
    app.with_search(|win| win.set_can_undo_delete(visible));
}

pub(crate) fn clear(app: &App) {
    EXPIRY.with(|slot| *slot.borrow_mut() = None);
    LAST.with(|last| *last.borrow_mut() = None);
    show(app, false);
}

pub(crate) fn delete(app: &App, id: &str) -> Result<(), AppError> {
    ClipService::delete(app.core(), id)?;
    crate::batch::remove(app, id);
    thumbnails::evict(id);
    LAST.with(|last| *last.borrow_mut() = Some((id.to_owned(), Instant::now())));
    show(app, true);
    let app = app.clone();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::SingleShot, UNDO_WINDOW, move || {
        clear(&app)
    });
    EXPIRY.with(|slot| *slot.borrow_mut() = Some(timer));
    Ok(())
}

pub(crate) fn restore(app: &App) {
    // 消息循环可能暂时繁忙，不能仅靠按钮消失来判断时限。
    let id = LAST.with(|last| {
        last.borrow()
            .as_ref()
            .filter(|(_, start)| start.elapsed() < UNDO_WINDOW)
            .map(|(id, _)| id.clone())
    });
    let Some(id) = id else {
        clear(app);
        return;
    };
    match ClipService::restore(app.core(), &id) {
        Ok(()) => {
            clear(app);
            picker::refresh_list_changed(app);
            if app.state.is_search_active() {
                search::refresh_after_editor(app);
            }
        }
        Err(AppError::OperationCancelled) => clear(app),
        Err(AppError::Message(reason)) => {
            clear(app);
            tray::notify_failure(&format!("无法撤销删除，{reason}"));
        }
        Err(error) => {
            tracing::warn!("撤销删除失败: {error}");
            tray::notify_failure("撤销删除失败，请重试");
        }
    }
}
