use super::*;

/* ───────────────── 会话动作 ───────────────── */

/// 确认执行：主动作按本体；次级动作按类别配置。
/// 窗口不解析模式，目录与配置集中在 domain。
pub fn confirm(app: &App, index: usize, secondary: bool) {
    let Some(item) = app.state.item_at(index) else {
        return;
    };
    let settings = app.state.current_settings();
    let mode = if secondary {
        resolve_secondary_mode(&item, &settings.secondary_paste)
    } else {
        PasteMode::Original
    };
    confirm_mode(app, index, mode, false);
}

/// 按显式动作上屏：「更多动作」浮层与菜单的选择路径。
pub(super) fn confirm_mode(app: &App, index: usize, mode: PasteMode, force_naming: bool) {
    let Some(item) = app.state.item_at(index) else {
        return;
    };

    tooltip::cancel(app);

    let settings = app.state.current_settings();
    let option = PasteOption {
        restore_clipboard_after_paste: settings.restore_clipboard_after_paste,
        paste_to_target: true,
        mode,
    };

    if !crate::dock::interactive() {
        refresh_fixed_target(app);
    }
    paste_flow::start_paste_item(
        app,
        &item.id,
        option,
        paste_flow::PasteSource::Picker,
        force_naming,
    );
}

/* ───────────────── 更多操作菜单 ───────────────── */

/// 为某行打开更多操作菜单：选中切到该行，高亮回到目录首项（主动作）。
/// 临时选择不改变默认次级动作（快捷键行为不随上次操作漂移）
pub(super) fn open_actions(app: &App, index: usize) {
    let Some(item) = app.state.item_at(index) else {
        return;
    };
    reset_delete_arm(app);
    tooltip::cancel(app);
    set_selected(app, index);
    let settings = app.state.current_settings();
    let keys = &settings.session_keys;
    let mut actions = paste_action_summaries(
        &item,
        &keys.confirm,
        &keys.confirm_as_file,
        &settings.secondary_paste,
    );
    crate::paste_actions::append_named_file(&item, settings.skip_text_file_naming, &mut actions);
    for (label, shortcut) in [
        (
            if item.is_favorited {
                "取消收藏"
            } else {
                "收藏"
            },
            &keys.toggle_favorite,
        ),
        ("编辑", &keys.open_editor),
        ("删除", &keys.delete_entry),
    ] {
        actions.push(PasteActionSummary {
            label: label.into(),
            shortcut: shortcut.clone(),
        });
    }
    app.with_picker(|win| {
        win.set_menu_actions(action_items(&actions));
        win.set_actions_row(index as i32);
        win.set_action_selected(0);
    });
}

pub(super) fn paste_menu_count(app: &App, item: &ClipItemSummary) -> usize {
    crate::paste_actions::paste_menu_count(item, app.state.current_settings().skip_text_file_naming)
}

pub(super) fn close_actions(app: &App) {
    reset_delete_arm(app);
    app.with_picker(|win| win.set_actions_row(-1));
}

/// 浮层展开期间的会话键：↑↓ 与 Enter 服务浮层，Esc 只收浮层（再按才
/// 关面板）；编辑/收藏收起浮层后执行，删除在菜单内确认；其余上屏类动作（次级键、
/// 数字直达）只收浮层不上屏——浏览菜单时的误触不应立即改变剪贴板。
pub(super) fn handle_session_action_with_actions(
    app: &App,
    sheet_row: i32,
    action: session_keyboard::SessionAction,
) {
    use session_keyboard::SessionAction;
    let index = sheet_row as usize;
    let Some(item) = app.state.item_at(index) else {
        close_actions(app);
        return;
    };
    let count = paste_menu_count(app, &item) + 3;
    let current = app
        .with_picker(|win| win.get_action_selected().max(0) as usize)
        .unwrap_or(0);
    match action {
        SessionAction::NavigateUp | SessionAction::NavigateDown => {
            let next =
                next_navigation_index(count, current, matches!(action, SessionAction::NavigateUp));
            app.with_picker(|win| win.set_action_selected(next as i32));
        }
        SessionAction::Confirm => activate_menu_item(app, index, current),
        SessionAction::Dismiss => close_actions(app),
        SessionAction::OpenEditor => {
            close_actions(app);
            crate::editor::open_from_picker(app, item.id);
        }
        SessionAction::ToggleFavorite => {
            close_actions(app);
            toggle_favorite(app);
        }
        SessionAction::DeleteEntry => request_delete(app, index),
        SessionAction::OpenActions => close_actions(app),
        SessionAction::ConfirmAsPath | SessionAction::SelectIndex(_) => close_actions(app),
    }
}

/// 菜单上半部沿用动作目录（含定位路径、浏览器打开等非上屏动作，
/// 由 `paste_flow` 分流执行），分隔线下固定为收藏、编辑、删除。
pub(super) fn activate_menu_item(app: &App, index: usize, action_index: usize) {
    let Some(item) = app.state.item_at(index) else {
        close_actions(app);
        return;
    };
    let modes = available_paste_modes(&item);
    if let Some(mode) = modes.get(action_index) {
        reset_delete_arm(app);
        close_actions(app);
        confirm_mode(app, index, *mode, false);
        return;
    }
    let count = paste_menu_count(app, &item);
    if action_index == modes.len() && count > modes.len() {
        close_actions(app);
        confirm_mode(app, index, PasteMode::TextFile, true);
        return;
    }
    match action_index.checked_sub(count) {
        Some(0) => {
            reset_delete_arm(app);
            close_actions(app);
            toggle_favorite(app);
        }
        Some(1) => {
            reset_delete_arm(app);
            close_actions(app);
            crate::editor::open_from_picker(app, item.id);
        }
        Some(2) => request_delete(app, index),
        _ => {}
    }
}

/* ───────────────── 两段式删除 ───────────────── */

pub(super) const DELETE_ARM_TIMEOUT: Duration = Duration::from_secs(3);

thread_local! {
    // 按条目 ID 与时限确认，不能让列表行号漂移或延迟定时器导致错删。
    pub(super) static ARMED_DELETE: std::cell::RefCell<Option<(String, Instant)>> = const { std::cell::RefCell::new(None) };
    static DELETE_TIMER: slint::Timer = slint::Timer::default();
}

pub(super) fn reset_delete_arm(app: &App) {
    DELETE_TIMER.with(|timer| timer.stop());
    ARMED_DELETE.with(|slot| *slot.borrow_mut() = None);
    app.with_picker(|win| win.set_delete_armed_row(-1));
}

pub fn request_delete(app: &App, index: usize) {
    if !app.state.is_picker_active() {
        return;
    }
    let Some(item) = app.state.item_at(index) else {
        return;
    };
    tooltip::cancel(app);
    set_selected(app, index);
    let confirmed = ARMED_DELETE.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|(id, started)| id == &item.id && started.elapsed() < DELETE_ARM_TIMEOUT)
    });
    reset_delete_arm(app);
    if confirmed {
        close_actions(app);
        if let Err(error) = crate::undo_delete::delete(app, &item.id) {
            warn!("删除速贴条目失败: {error}");
            crate::tray::notify_failure("删除条目失败，请稍后重试");
            return;
        }
        refresh_list(app, true);
        search::notify_clips_changed(app);
        return;
    }
    if app.with_picker(|win| win.get_actions_row()).unwrap_or(-1) != index as i32 {
        open_actions(app, index);
    }
    let delete_index = paste_menu_count(app, &item) as i32 + 2;
    ARMED_DELETE.with(|slot| *slot.borrow_mut() = Some((item.id, Instant::now())));
    app.with_picker(|win| {
        win.set_delete_armed_row(index as i32);
        win.set_action_selected(delete_index);
    });
    let app = app.clone();
    DELETE_TIMER.with(|timer| {
        timer.start(
            slint::TimerMode::SingleShot,
            DELETE_ARM_TIMEOUT,
            move || {
                reset_delete_arm(&app);
            },
        );
    });
}

/// 收藏当前选中（对齐 toggleFavoriteSelection：成功后刷新列表并提示）
pub fn toggle_favorite(app: &App) {
    let index = current_index(app);
    let Some(item) = app.state.item_at(index) else {
        return;
    };

    if app
        .state
        .favorite_pending
        .swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }

    let next_favorited = !item.is_favorited;
    let result = ClipService::set_favorited(app.core(), &item.id, next_favorited);
    app.state
        .favorite_pending
        .store(false, std::sync::atomic::Ordering::SeqCst);

    match result {
        // 成功无提示：列表刷新后行上星标与强调边条即反馈
        Ok(()) => {
            refresh_list(app, true);
        }
        Err(error) => {
            warn!("更新收藏状态失败: {error}");
            crate::tray::notify_failure("更新收藏失败，请稍后重试");
        }
    }
}

/// ↑↓ 导航（循环，对齐 (i ± 1 + n) % n）
pub fn navigate(app: &App, up: bool) {
    let count = app.state.items().len();
    if count == 0 {
        return;
    }
    let current = current_index(app);
    let next = next_navigation_index(count, current, up);
    set_selected(app, next);
}
