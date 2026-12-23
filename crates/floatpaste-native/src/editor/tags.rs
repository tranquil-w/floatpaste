use super::*;

// ── 标签编辑 ──────────────────────────────────────────────

pub fn tag_input_changed(app: &App, input: &str) {
    rebuild_suggestions_for(app, input);
}

/// 回车：浮层开着采纳高亮建议，否则按输入文本添加
pub fn tag_commit_add(app: &App) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    if win.get_tag_open() {
        let index = win.get_tag_active().max(0) as usize;
        tag_adopt(app, index);
        return;
    }
    let input = win.get_tag_input_text().to_string();
    add_tag(app, &input);
}

pub fn tag_adopt(app: &App, index: usize) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let suggestions = win.get_tag_suggestions();
    let Some(suggestion) = suggestions.row_data(index) else {
        return;
    };
    if suggestion.kind == 2 {
        // 已添加：仅清空输入，不重复提交（对齐 adoptSuggestion exists）
        win.set_tag_input_text("".into());
        return;
    }
    add_tag(app, &suggestion.name);
}

pub fn tag_complete(app: &App) {
    // Tab 仅补全文本（match/create），让用户在此基础上继续编辑
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let suggestions = win.get_tag_suggestions();
    let index = win.get_tag_active().max(0) as usize;
    let Some(suggestion) = suggestions.row_data(index) else {
        return;
    };
    if suggestion.kind != 2 {
        win.set_tag_input_text(suggestion.name.clone());
        win.set_tag_highlight(0);
    }
}

pub fn tag_remove(app: &App, index: usize) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let current: Vec<String> = win
        .get_tags()
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != index)
        .map(|(_, name)| name.to_string())
        .collect();
    commit_tags(app, current);
}

pub fn tag_remove_last(app: &App) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let current: Vec<String> = win.get_tags().iter().map(|s| s.to_string()).collect();
    let Some(last) = current.last().cloned() else {
        return;
    };
    commit_tags(
        app,
        current
            .iter()
            .filter(|name| **name != last)
            .cloned()
            .collect(),
    );
}

pub fn tag_escape(app: &App) {
    // Esc 分层退出：清空输入、收起面板；Slint 在关闭后将文本焦点归还正文。
    // 输入非空时 Slint 侧 capture 已先按「仅清空」处理，不会到这里；
    // 此处兜底清空并关闭
    if let Some(win) = app.editor.upgrade() {
        win.set_tag_input_text("".into());
        win.set_tag_open(false);
        win.invoke_focus_root_scope();
    }
}

pub(super) fn add_tag(app: &App, raw_name: &str) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let name = normalize_tag_input(raw_name);
    if name.is_empty() {
        win.set_tag_input_text("".into());
        return;
    }
    if name.chars().count() > MAX_TAG_NAME_LEN {
        win.set_notice_text("".into());
        win.set_error_text(format!("标签名不能超过 {MAX_TAG_NAME_LEN} 个字符").into());
        return;
    }
    let current: Vec<String> = win.get_tags().iter().map(|s| s.to_string()).collect();
    if current
        .iter()
        .any(|existing| existing.to_lowercase() == name.to_lowercase())
    {
        win.set_tag_input_text("".into());
        return;
    }
    if current.len() >= MAX_TAGS_PER_ITEM {
        win.set_notice_text("".into());
        win.set_error_text(format!("一个条目最多添加 {MAX_TAGS_PER_ITEM} 个标签").into());
        return;
    }
    let mut next = current;
    next.push(name);
    commit_tags(app, next);
}

pub(super) fn commit_tags(app: &App, next: Vec<String>) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let Some(session) = app.state.editor_session() else {
        return;
    };
    match TagService::set_item_tags(&app.core(), &session.item_id, &next) {
        Ok(detail) => {
            // 失败回滚等效于"成功才动模型"：这里只提交服务端规范名
            set_tags_model(&win, &detail.tags);
            win.set_tag_input_text("".into());
            refresh_all_tags(app);
            let input = win.get_tag_input_text().to_string();
            rebuild_suggestions_for(app, &input);
            refresh_lists(app);
        }
        Err(error) => {
            warn!("标签保存失败: {error}");
            win.set_notice_text("".into());
            win.set_error_text("标签保存失败，请重试".into());
        }
    }
}

pub(super) fn set_tags_model(win: &EditorWindow, tags: &[String]) {
    let model = VecModel::from(
        tags.iter()
            .map(|name| slint::SharedString::from(name.as_str()))
            .collect::<Vec<_>>(),
    );
    win.set_tags(slint::ModelRc::new(std::rc::Rc::new(model)));
}

pub(super) fn refresh_all_tags(app: &App) {
    match app.core().repository.list_tags() {
        Ok(tags) => {
            ALL_TAGS.with(|slot| {
                *slot.borrow_mut() = tags
                    .into_iter()
                    .map(|tag| (tag.name, tag.item_count))
                    .collect();
            });
        }
        Err(error) => warn!("读取标签列表失败: {error}"),
    }
}

pub(super) fn rebuild_suggestions_for(app: &App, input: &str) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let current: Vec<String> = win.get_tags().iter().map(|s| s.to_string()).collect();
    let suggestions = ALL_TAGS.with(|slot| build_suggestions(&slot.borrow(), &current, input));
    win.set_tag_highlight(0);
    win.set_tag_suggestions(slint::ModelRc::new(std::rc::Rc::new(VecModel::from(
        suggestions,
    ))));
}

pub(super) fn normalize_tag_input(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 建议算法（对齐 buildTagSuggestions）：空输入给常用标签；
/// 非空输入大小写不敏感包含匹配，末尾按需追加"已添加/创建"状态项
pub(super) fn build_suggestions(
    all: &[(String, u32)],
    current: &[String],
    keyword: &str,
) -> Vec<EditorTagSuggestion> {
    let keyword = normalize_tag_input(keyword);
    let keyword_lower = keyword.to_lowercase();
    let added: HashSet<String> = current.iter().map(|name| name.to_lowercase()).collect();
    let pool: Vec<&(String, u32)> = all
        .iter()
        .filter(|(name, _)| !added.contains(&name.to_lowercase()))
        .collect();
    let matched: Vec<&(String, u32)> = if keyword.is_empty() {
        pool.clone()
    } else {
        pool.iter()
            .filter(|(name, _)| name.to_lowercase().contains(&keyword_lower))
            .copied()
            .collect()
    };

    let mut suggestions: Vec<EditorTagSuggestion> = matched
        .into_iter()
        .take(MAX_SUGGESTIONS)
        .map(|(name, count)| EditorTagSuggestion {
            kind: 0,
            name: name.clone().into(),
            count_text: format!("{count} 条").into(),
        })
        .collect();

    if keyword.is_empty() {
        return suggestions;
    }
    if added.contains(&keyword_lower) {
        // 展示已添加标签的规范写法，让用户看到与输入的差异
        let existing = current
            .iter()
            .find(|name| name.to_lowercase() == keyword_lower)
            .cloned()
            .unwrap_or(keyword);
        suggestions.push(EditorTagSuggestion {
            kind: 2,
            name: existing.into(),
            count_text: "".into(),
        });
        return suggestions;
    }
    // 全库已有仅大小写不同的标签时不提示"创建"：提交会被对齐到既有写法
    let canonical_exists = pool
        .iter()
        .any(|(name, _)| name.to_lowercase() == keyword_lower);
    if !canonical_exists {
        suggestions.push(EditorTagSuggestion {
            kind: 1,
            name: keyword.into(),
            count_text: "".into(),
        });
    }
    suggestions
}
