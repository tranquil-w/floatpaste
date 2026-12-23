use super::*;

/* ───────────────── 标签管理 ───────────────── */

pub(super) fn tag_names(win: &SettingsWindow) -> Vec<String> {
    let model = win.get_tag_rows();
    (0..model.row_count())
        .filter_map(|index| model.row_data(index).map(|row| row.name.to_string()))
        .collect()
}

pub(super) fn reload_tags(app: &App, win: &SettingsWindow) {
    win.set_tag_action_active(false);
    win.set_tag_error_text("".into());
    match app.state.core.repository.list_tags() {
        Ok(tags) => {
            let rows: Vec<TagRowData> = tags
                .into_iter()
                .map(|tag: TagInfo| TagRowData {
                    name: tag.name.clone().into(),
                    count_text: format!("{} 个条目", tag.item_count).into(),
                    count: tag.item_count as i32,
                    state: 0,
                    conflict: false,
                })
                .collect();
            win.set_tag_rows(slint::ModelRc::new(VecModel::from(rows)));
        }
        Err(error) => {
            warn!("加载标签失败: {error}");
            win.set_tag_error_text("标签加载失败，请重试".into());
        }
    }
}

pub(super) fn set_tag_row_state(win: &SettingsWindow, index: usize, state: i32) {
    let model = win.get_tag_rows();
    if index >= model.row_count() {
        return;
    }
    if let Some(mut row) = model.row_data(index) {
        win.set_tag_action_active(matches!(state, 1 | 2));
        row.state = state;
        model.set_row_data(index, row);
    }
}

pub(super) fn reset_tag_rows(win: &SettingsWindow) {
    win.set_tag_action_active(false);
    let model = win.get_tag_rows();
    for index in 0..model.row_count() {
        if let Some(mut row) = model.row_data(index) {
            if row.state != 0 {
                row.state = 0;
                model.set_row_data(index, row);
            }
        }
    }
    win.invoke_focus_root_scope();
}

/// 重命名草稿变化：与其他标签同名（忽略大小写）时提示将合并
/// （对齐旧版 renameConflict）
pub(super) fn update_tag_conflict(win: &SettingsWindow, index: usize, text: &str) {
    let name = tag_names(win).get(index).cloned();
    let Some(name) = name else {
        return;
    };
    let trimmed = text.trim();
    let conflict = !trimmed.is_empty()
        && trimmed != name
        && tag_names(win)
            .iter()
            .any(|other| other != &name && other.to_lowercase() == trimmed.to_lowercase());
    let model = win.get_tag_rows();
    if index < model.row_count() {
        if let Some(mut row) = model.row_data(index) {
            row.conflict = conflict;
            model.set_row_data(index, row);
        }
    }
}

pub(super) fn commit_tag_rename(app: &App, index: usize, text: &str) {
    let Some(win) = app.settings.upgrade() else {
        return;
    };
    let Some(name) = tag_names(&win).get(index).cloned() else {
        return;
    };
    let new_name = text.trim();
    // 空名或未变化直接退出编辑态（对齐旧版 commitRename 前置检查）
    if new_name.is_empty() || new_name == name {
        reset_tag_rows(&win);
        return;
    }
    match TagService::rename_tag(&app.state.core, &name, new_name) {
        Ok(()) => reload_tags(app, &win),
        Err(error) => {
            warn!("重命名标签失败: {error}");
            win.set_tag_error_text("重命名标签失败，请重试".into());
        }
    }
}
