use super::*;

/// 关键词编辑：重启 200ms 防抖（输入框文本已双向绑定到窗口属性）
pub(super) fn keyword_edited(app: &App) {
    invalidate_results(app);
    let app_cb = app.clone();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::SingleShot,
        Duration::from_millis(INPUT_DEBOUNCE_MS),
        move || run_query(&app_cb),
    );
    CANCEL_DEBOUNCE.with(|slot| *slot.borrow_mut() = Some(timer));
}

/// 清除关键词：立即清空并重查（对齐旧版同时置 keyword 与 debouncedKeyword）
pub(super) fn clear_keyword(app: &App) {
    app.with_search(|win| win.set_keyword("".into()));
    run_changed_query(app);
}

pub(super) fn filter_selected(app: &App, filter: i32) {
    let (filter, kind, favorited_only) = QUERY.with(|state| {
        let mut state = state.borrow_mut();
        state.select_filter(filter.max(0) as u32);
        (state.filter, state.text_kind, state.favorited_only)
    });
    app.with_search(|win| {
        win.set_active_filter(filter as i32);
        win.set_favorited_only(favorited_only);
        win.set_active_text_kind(kind as i32);
    });
    run_changed_query(app);
}

/// 文本用途细分筛选（仅文本筛选激活时出现）：0=全部 1=普通 2=链接 3=代码 4=路径
pub(super) fn text_kind_selected(app: &App, kind: i32) {
    let kind = kind.max(0) as u32;
    QUERY.with(|state| state.borrow_mut().text_kind = kind);
    app.with_search(|win| win.set_active_text_kind(kind as i32));
    run_changed_query(app);
}

pub(super) fn clear_filters(app: &App) {
    QUERY.with(|state| {
        let mut state = state.borrow_mut();
        state.filter = 0;
        state.favorited_only = false;
        state.text_kind = 0;
        state.tags.clear();
        state.source_app = None;
    });
    app.with_search(|win| {
        win.set_active_filter(0);
        win.set_favorited_only(false);
        win.set_active_text_kind(0);
        win.set_active_source("".into());
        rebuild_tag_chips(win);
    });
    run_changed_query(app);
}

pub(super) fn tag_toggled(app: &App, index: usize) {
    let Some(win) = app.search.upgrade() else {
        return;
    };
    let Some(chip) = win.get_tag_chips().iter().nth(index) else {
        return;
    };
    let name = chip.name.to_string();
    QUERY.with(|state| {
        let mut state = state.borrow_mut();
        match state
            .tags
            .iter()
            .position(|tag| tag.to_lowercase() == name.to_lowercase())
        {
            Some(position) => {
                state.tags.remove(position);
            }
            None => state.tags.push(name.clone()),
        }
    });
    rebuild_tag_chips(&win);
    run_changed_query(app);
}

/// 标签 chips 重建：active 标记按当前筛选（大小写不敏感）恢复
fn rebuild_tag_chips(win: &SearchWindow) {
    let active: HashSet<String> = QUERY.with(|state| {
        state
            .borrow()
            .tags
            .iter()
            .map(|tag| tag.to_lowercase())
            .collect()
    });
    let chips = win.get_tag_chips();
    let mut count = 0;
    for (index, mut chip) in chips.iter().enumerate() {
        let selected = active.contains(&chip.name.to_string().to_lowercase());
        count += i32::from(selected);
        if chip.active != selected {
            chip.active = selected;
            chips.set_row_data(index, chip);
        }
    }
    win.set_active_tag_count(count);
}

/// 标签词汇和列表使用同一请求代际，过时结果不会改动筛选。
pub(super) fn apply_tags(app: &App, tags: Vec<TagInfo>, selected: Vec<String>) {
    let active: HashSet<_> = selected.iter().map(|tag| tag.to_lowercase()).collect();
    QUERY.with(|state| {
        let mut state = state.borrow_mut();
        state.reload_filters = false;
        state.tags = selected;
    });
    let chips: Vec<SearchTagChip> = tags
        .into_iter()
        .map(|tag| SearchTagChip {
            active: active.contains(&tag.name.to_lowercase()),
            name: tag.name.into(),
        })
        .collect();
    let count = chips.iter().filter(|chip| chip.active).count() as i32;
    app.with_search(|win| {
        win.set_tag_chips(ModelRc::new(Rc::new(VecModel::from(chips))));
        win.set_active_tag_count(count);
    });
}
