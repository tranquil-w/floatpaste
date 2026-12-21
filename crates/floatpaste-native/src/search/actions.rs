use super::*;

pub(crate) fn paste_index(app: &App, index: usize, secondary: bool) {
    let Some(item) = app.state.search_item_at(index) else {
        return;
    };
    let mode = if secondary {
        resolve_secondary_mode(&item, &app.state.current_settings().secondary_paste)
    } else {
        PasteMode::Original
    };
    paste_with_mode(app, &item, mode, false);
}

/// 「更多动作」菜单：按目录序号显式选一次（含主动作），不改默认
pub(super) fn paste_menu_action(app: &App, index: usize, action_index: usize) {
    let Some(item) = app.state.search_item_at(index) else {
        return;
    };
    let modes = available_paste_modes(&item);
    if let Some(&mode) = modes.get(action_index) {
        paste_with_mode(app, &item, mode, false);
    } else if action_index == modes.len() && paste_menu_count(app, &item) > modes.len() {
        paste_with_mode(app, &item, PasteMode::TextFile, true);
    }
}

/// 键盘路径的行号来源：当前选中行（鼠标路径由行回调直接带行号）
pub(super) fn selected_index(app: &App) -> usize {
    app.with_search(|win| win.get_selected().max(0) as usize)
        .unwrap_or(0)
}

/// 选中条目执行动作（键盘路径）；次级动作按类别配置解析
pub(super) fn paste_selected(app: &App, secondary: bool) {
    paste_index(app, selected_index(app), secondary);
}

fn paste_with_mode(app: &App, item: &ClipItemSummary, mode: PasteMode, force_naming: bool) {
    tooltip::cancel(app);
    let settings = app.state.current_settings();
    let option = PasteOption {
        restore_clipboard_after_paste: settings.restore_clipboard_after_paste,
        paste_to_target: true,
        mode,
    };
    if let Err(error) = paste_flow::paste_item(
        app,
        &item.id,
        option,
        paste_flow::PasteSource::Search,
        force_naming,
    ) {
        warn!("搜索粘贴失败: {error}");
        crate::tray::notify_failure(&paste_flow::failure_notice(mode, &error));
    }
}

/* ───────────────── 「更多动作」菜单 ───────────────── */

/// 锚定并打开动作菜单：锚点取展开箭头左下角、向下展开；贴近窗口底边
/// 时改为向上展开，菜单高度取共享尺寸与实际动作数；Rust 侧只钳纵向，横向钳制
/// 由界面侧按菜单宽执行
pub(super) fn open_actions_menu(app: &App, index: usize, x: f32, y: f32) {
    tooltip::cancel(app);
    let Some(item) = app.state.search_item_at(index) else {
        return;
    };
    if available_paste_modes(&item).len() <= 1 {
        return;
    }
    set_selected(app, index);
    app.with_search(|win| {
        let scale = win.window().scale_factor();
        let logical = win.window().size().to_logical(scale);
        let geometry = win.global::<PasteMenuGeometry>();
        let count = paste_menu_count(app, &item) as f32;
        let menu_height = count * geometry.get_row_height()
            + (count - 1.0) * geometry.get_spacing()
            + 2.0 * geometry.get_padding()
            + geometry.get_caption_height();
        let y = if y + menu_height > logical.height - 8.0 {
            (y - menu_height - 36.0).max(8.0)
        } else {
            y
        };
        win.set_actions_menu_row(index as i32);
        win.set_actions_menu_highlight(0);
        win.set_actions_menu_x(x);
        win.set_actions_menu_y(y);
    });
}

/// 键盘 ↑↓：菜单内循环移动高亮（与悬停高亮同一状态）
pub(super) fn move_actions_menu(app: &App, delta: i32) {
    app.with_search(|win| {
        let row = win.get_actions_menu_row();
        if row < 0 {
            return;
        }
        let Some(item) = app.state.search_item_at(row as usize) else {
            return;
        };
        let count = paste_menu_count(app, &item).max(1);
        let current = win.get_actions_menu_highlight().max(0) as usize;
        win.set_actions_menu_highlight(next_navigation_index(count, current, delta < 0) as i32);
    });
}

fn paste_menu_count(app: &App, item: &ClipItemSummary) -> usize {
    crate::paste_actions::paste_menu_count(item, app.state.current_settings().skip_text_file_naming)
}

pub(super) fn close_actions_menu(app: &App) {
    app.with_search(|win| win.set_actions_menu_row(-1));
}

/// Enter：执行菜单内高亮的动作（先收菜单；上屏失败时面板保留供重试）
pub(super) fn confirm_actions_menu(app: &App) {
    let (row, highlight) = app
        .with_search(|win| (win.get_actions_menu_row(), win.get_actions_menu_highlight()))
        .unwrap_or((-1, 0));
    if row < 0 {
        return;
    }
    close_actions_menu(app);
    paste_menu_action(app, row as usize, highlight.max(0) as usize);
}

/// 收藏切换（对齐 toggleFavorite：乐观更新 + 收藏视图内取消收藏即时移除）。
/// 行级动作按行号作用：悬停行与选中行的按钮、键盘路径（选中行）共用
pub(super) fn toggle_favorite(app: &App, index: usize) {
    if app.state.favorite_pending.swap(true, Ordering::SeqCst) {
        return;
    }
    let Some(item) = app.state.search_item_at(index) else {
        app.state.favorite_pending.store(false, Ordering::SeqCst);
        return;
    };
    let target_id = item.id.clone();
    let next = !item.is_favorited;
    let result = ClipService::set_favorited(app.core(), &target_id, next);
    app.state.favorite_pending.store(false, Ordering::SeqCst);

    match result {
        Err(error) => {
            warn!("更新收藏状态失败: {error}");
            crate::tray::notify_failure("更新收藏失败，请稍后重试");
        }
        Ok(()) => {
            // 关键词相关度含收藏权重。沿用旧页边界会重复或跳过条目。
            let refresh = QUERY.with(|state| {
                let state = state.borrow();
                state.fetching
                    || state.fetching_next
                    || (!state.keyword.trim().is_empty() && !state.favorited_only)
            });
            if !next && QUERY.with(|state| state.borrow().favorited_only) {
                remove_result(app, &target_id);
            } else if app.state.set_search_favorite(index, &target_id, next) {
                app.with_search(|win| {
                    let rows = win.get_rows();
                    if let Some(mut row) = rows
                        .row_data(index)
                        .filter(|row| row.id.as_str() == target_id)
                    {
                        row.favorited = next;
                        rows.set_row_data(index, row);
                    } else {
                        build_rows(app);
                    }
                });
            }
            if refresh {
                run_query(app);
            }
        }
    }
}

/* ───────────────── 两段式删除 ───────────────── */

/// Del 或删除按钮：首次进入待确认态（3 秒后自动解除），再次触发执行。
/// 行级动作按行号作用：待确认以条目 id 为准（列表位移不错删），
/// UI 标记记行号，只落在发起行
pub(crate) fn request_delete(app: &App, index: usize) {
    let Some(item) = app.state.search_item_at(index) else {
        return;
    };
    let id = item.id.clone();
    let armed = ARMED_DELETE.with(|slot| slot.borrow().as_deref() == Some(id.as_str()));
    if armed {
        perform_delete(app, &id);
        return;
    }
    ARMED_DELETE.with(|slot| *slot.borrow_mut() = Some(id.clone()));
    app.with_search(|win| win.set_delete_armed_row(index as i32));
    let token = DELETE_TOKEN.with(|value| {
        value.set(value.get() + 1);
        value.get()
    });
    let app_cb = app.clone();
    slint::Timer::single_shot(Duration::from_millis(DELETE_ARM_TIMEOUT_MS), move || {
        if DELETE_TOKEN.with(|value| value.get()) != token {
            return;
        }
        ARMED_DELETE.with(|slot| *slot.borrow_mut() = None);
        app_cb.with_search(|win| win.set_delete_armed_row(-1));
    });
}

pub(super) fn reset_delete_arm(app: &App) {
    DELETE_TOKEN.with(|value| value.set(value.get() + 1));
    ARMED_DELETE.with(|slot| *slot.borrow_mut() = None);
    app.with_search(|win| win.set_delete_armed_row(-1));
}

/// 删除与取消收藏共用。行号变化前收起菜单和确认态，选中锚点按 ID 恢复。
fn remove_result(app: &App, id: &str) {
    let Some(index) = app.state.remove_search_item(id) else {
        return;
    };
    reset_delete_arm(app);
    tooltip::cancel(app);
    let count = app.state.search_item_count();
    let total = QUERY.with(|state| {
        let mut state = state.borrow_mut();
        state.offset = count as u32;
        state.total = state.total.saturating_sub(1);
        state.total
    });
    let selected = SELECTED_ID.with(|slot| {
        let mut anchor = slot.borrow_mut();
        if let Some(index) = anchor
            .as_deref()
            .and_then(|id| app.state.search_item_index(id))
        {
            return index;
        }
        *anchor = app.state.search_item_at(0).map(|item| item.id);
        0
    });
    app.with_search(|win| {
        win.set_actions_menu_row(-1);
        win.set_result_count(count as i32);
        win.set_result_total(total as i32);
        let rows = win.get_rows();
        if let Some(model) = rows
            .as_any()
            .downcast_ref::<VecModel<SearchRow>>()
            .filter(|model| {
                model.row_count() == count + 1
                    && model
                        .row_data(index)
                        .is_some_and(|row| row.id.as_str() == id)
            })
        {
            model.remove(index);
            win.set_selected(selected as i32);
        } else {
            build_rows(app);
        }
    });
    update_empty_state(app);
    sync_height();
}

pub(super) fn perform_delete(app: &App, id: &str) {
    reset_delete_arm(app);
    if let Err(error) = crate::undo_delete::delete(app, id) {
        warn!("删除条目失败: {error}");
        crate::tray::notify_failure("删除条目失败，请稍后重试");
        return;
    }
    remove_result(app, id);
    // 旧请求可能仍携带删除前的结果或偏移。
    if QUERY.with(|state| {
        let state = state.borrow();
        state.fetching || state.fetching_next
    }) {
        run_query(app);
    }
}
