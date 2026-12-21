use super::*;

/* ───────────────── 选中与行模型 ───────────────── */

pub(super) fn set_selected(app: &App, index: usize) {
    let Some(item) = app.state.search_item_at(index) else {
        return;
    };
    SELECTED_ID.with(|slot| *slot.borrow_mut() = Some(item.id.clone()));
    reset_delete_arm(app);
    // 行高恒定后选中切换不改行数据：行元素以 selected: i == root.selected
    // 绑定驱动高亮/左条/操作条，模型更新只留给结构性变化
    app.with_search(|win| win.set_selected(index as i32));
}

/// ↑↓ 循环导航（对齐 (i ± 1 + n) % n）
pub(super) fn navigate(app: &App, up: bool) {
    let count = app.state.search_item_count();
    if count == 0 {
        return;
    }
    let current = app
        .with_search(|win| win.get_selected().max(0) as usize)
        .unwrap_or(0)
        .min(count - 1);
    set_selected(app, next_navigation_index(count, current, up));
}

/// 单行数据构建（行高恒定：选中态由 slint 侧 selected 绑定驱动，
/// 行数据不区分选中形态）。动作目录与次级动作提示随设置快照生成
pub(crate) fn make_row(
    item: &ClipItemSummary,
    keys: &floatpaste_core::domain::settings::SessionKeys,
    defaults: &SecondaryPasteDefaults,
    skip_naming: bool,
) -> SearchRow {
    let thumb = thumbnails::cached(&item.id);
    let has_thumb = thumb.is_some();
    let is_file = item.r#type == "file";
    let preview = if is_file {
        item.content_preview.clone()
    } else {
        flatten_preview_newlines(&item.content_preview)
    };

    SearchRow {
        ordinal: crate::batch::ordinal(&item.id),
        has_html: item.has_html,
        is_code: item.r#type == "text" && item.text_kind == TextKind::Code,
        purpose_label: if item.r#type == "text" {
            match item.text_kind {
                TextKind::Link => "链接",
                TextKind::Path => "路径",
                TextKind::Code => "代码",
                TextKind::Plain if item.has_html => "富文本",
                TextKind::Plain => "",
            }
        } else {
            ""
        }
        .into(),
        id: item.id.clone().into(),
        preview_two_lines: is_file && preview.contains('\n'),
        preview: preview.into(),
        kind: match item.r#type.as_str() {
            "image" => 1,
            "file" => 2,
            _ => 0,
        },
        source_app: item
            .source_app
            .clone()
            .unwrap_or_else(|| "未知来源".into())
            .into(),
        time_text: format_relative_time_or_unused(
            item.last_used_at
                .as_deref()
                .or(Some(item.created_at.as_str())),
        )
        .into(),
        meta: build_meta(item).into(),
        favorited: item.is_favorited,
        has_thumb,
        thumb: thumb.unwrap_or_default(),
        tags: {
            let shown: Vec<slint::SharedString> = item
                .tags
                .iter()
                .take(3)
                .map(|tag| tag.clone().into())
                .collect();
            ModelRc::new(Rc::new(VecModel::from(shown)))
        },
        tag_more: item.tags.len().saturating_sub(3) as i32,
        actions: {
            let mut actions =
                paste_action_summaries(item, &keys.confirm, &keys.confirm_as_file, defaults);
            crate::paste_actions::append_named_file(item, skip_naming, &mut actions);
            action_items(&actions)
        },
        secondary_label: secondary_action_label(item, defaults)
            .unwrap_or_default()
            .into(),
    }
}

pub(super) fn make_rows(app: &App, items: &[ClipItemSummary]) -> Vec<SearchRow> {
    let settings = app.state.current_settings();
    items
        .iter()
        .map(|item| {
            make_row(
                item,
                &settings.session_keys,
                &settings.secondary_paste,
                settings.skip_text_file_naming,
            )
        })
        .collect()
}

/// 首页、宽度重裁或增量更新无法匹配当前模型时重建行。
pub(super) fn build_rows(app: &App) {
    let Some(win) = app.search.upgrade() else {
        return;
    };
    let items = app.state.search_items();
    let selected_id = SELECTED_ID.with(|slot| slot.borrow().clone());
    let selected_index = items
        .iter()
        .position(|item| Some(&item.id) == selected_id.as_ref());
    let model = VecModel::from(make_rows(app, &items));
    win.set_selected(selected_index.unwrap_or(0) as i32);
    // 行集整体重建：菜单锚定的行号可能漂移，收起动作菜单
    win.set_actions_menu_row(-1);
    win.set_rows(ModelRc::new(model));
}

/// 异步补齐缩略图（与速贴共用缓存和在途解码）。
pub(super) fn ensure_thumbnails(app: &App, items: &[ClipItemSummary]) {
    thumbnails::ensure(app, items);
}

pub(crate) fn refresh_thumbnails(app: &App, changed: &HashSet<String>) {
    app.with_search(|win| {
        let rows = win.get_rows();
        for id in changed {
            let Some(index) = app.state.search_item_index(id) else {
                continue;
            };
            let Some(mut row) = rows.row_data(index).filter(|row| row.id.as_str() == id) else {
                continue;
            };
            let thumb = thumbnails::cached(id);
            if thumb.is_some() || row.has_thumb {
                row.has_thumb = thumb.is_some();
                row.thumb = thumb.unwrap_or_default();
                rows.set_row_data(index, row);
            }
        }
    });
}

/// 非选中预览的换行折行（对齐旧版 preview.replace(/\r?\n/g, " ")）
pub(super) fn flatten_preview_newlines(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(current) = chars.next() {
        match current {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                result.push(' ');
            }
            '\n' => result.push(' '),
            _ => result.push(current),
        }
    }
    result
}

/* ───────────────── 元信息行 ───────────────── */
// 元信息与文件大小文案见 core::clip_display（build_meta / format_file_size）。

/* ───────────────── 空状态与错误 ───────────────── */

pub(crate) fn refresh_copy(app: &App) {
    close_actions_menu(app);
    let settings = app.state.current_settings();
    let keys = &settings.session_keys;
    app.with_search(|win| {
        win.set_monitoring_paused(settings.pause_monitoring);
        win.set_action_keys(SearchActionKeys {
            confirm: keys.confirm.clone().into(),
            confirm_as_file: keys.confirm_as_file.clone().into(),
            open_editor: keys.open_editor.clone().into(),
            toggle_favorite: keys.toggle_favorite.clone().into(),
            dismiss: keys.dismiss.clone().into(),
            delete_entry: keys.delete_entry.clone().into(),
            open_actions: keys.open_actions.clone().into(),
        });
    });
    reset_delete_arm(app);
    build_rows(app);
    update_empty_state(app);
}

pub(super) fn update_empty_state(app: &App) {
    let (keyword, has_filters) = QUERY.with(|state| {
        let state = state.borrow();
        (
            state.keyword.clone(),
            state.filter != 0
                || state.text_kind != 0
                || state.favorited_only
                || state.source_app.is_some()
                || !state.tags.is_empty(),
        )
    });
    let (title, description, action) = floatpaste_core::services::clip_display::search_empty_state(
        &keyword,
        has_filters,
        app.state.current_settings().pause_monitoring,
    );
    app.with_search(|win| {
        win.set_empty_title(title.into());
        win.set_empty_description(description.into());
        win.set_empty_action(action);
    });
}
