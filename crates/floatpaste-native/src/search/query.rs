use super::*;

pub(super) fn build_query(
    keyword: &str,
    filter: u32,
    text_kind: u32,
    tags: &[String],
    offset: u32,
    favorited_only: bool,
) -> SearchQuery {
    let mut filters = SearchFilters::default();
    filters.favorited_only = favorited_only.then_some(true);
    match filter {
        2 => {
            filters.clip_type = Some(ClipType::Text);
            filters.text_kind = match text_kind {
                1 => Some(TextKind::Plain),
                2 => Some(TextKind::Link),
                3 => Some(TextKind::Code),
                4 => Some(TextKind::Path),
                _ => None,
            };
        }
        3 => filters.clip_type = Some(ClipType::Image),
        4 => filters.clip_type = Some(ClipType::File),
        _ => {}
    }
    if !tags.is_empty() {
        filters.tag_names = Some(tags.to_vec());
    }
    SearchQuery {
        keyword: keyword.to_string(),
        filters,
        offset,
        limit: PAGE_SIZE,
        sort: if keyword.trim().is_empty() {
            SearchSort::RecentDesc
        } else {
            SearchSort::RelevanceDesc
        },
    }
}

fn clear_result_rows(app: &App, win: &SearchWindow) {
    thumbnails::cancel_search();
    tooltip::cancel(app);
    reset_delete_arm(app);
    app.state.set_search_items(Vec::new());
    build_rows(app);
    win.set_page_failed(false);
    win.set_fetching_next(false);
    win.set_has_next_page(false);
    win.set_show_result_count(false);
}

/// 条件变化时立即撤下旧结果，防抖及查询期间的行级动作均无目标。
pub(super) fn invalidate_results(app: &App) {
    let Some(win) = app.search.upgrade() else {
        return;
    };
    QUERY.with(|state| state.borrow_mut().discard_pages());
    app.core().repository.interrupt_search();
    // 撤下旧行时清除上一次同步留下的收缩许可，加载态保持原高度。
    // 首页落地需要收缩时，由 sync_height_after_landing 重新申请。
    ALLOW_SHRINK.with(|flag| flag.set(false));
    clear_result_rows(app, &win);
    win.set_load_failed(false);
    win.set_loading(true);
}

pub(super) fn run_changed_query(app: &App) {
    invalidate_results(app);
    run_query(app);
}

/// 发起查询（offset 归零）。同一条件后台刷新时保留可用行；修改条件时先撤下旧行。
pub(super) fn run_query(app: &App) {
    let Some(win) = app.search.upgrade() else {
        return;
    };
    CANCEL_DEBOUNCE.with(|slot| *slot.borrow_mut() = None);
    win.set_page_failed(false);
    let keyword = win.get_keyword().to_string();
    let (filter, text_kind, favorited_only, tags, seq) = QUERY.with(|state| {
        let mut state = state.borrow_mut();
        state.keyword = keyword.clone();
        state.offset = 0;
        state.fetching = true;
        state.fetching_next = false;
        state.seq += 1;
        (
            state.filter,
            state.text_kind,
            state.favorited_only,
            state.tags.clone(),
            state.seq,
        )
    });
    win.set_fetching_next(false);
    win.set_load_failed(false);
    let keep_loading = win.get_rows().row_count() == 0;
    win.set_loading(keep_loading);
    // 行集即将整体替换：视口先回顶，深滚动位置上的空态/短结果会整体
    // 落在视口外（Flickable 不随内容收缩钳制 content-y）
    win.set_scroll_generation(win.get_scroll_generation() + 1);

    let cancel_epoch = app.core().repository.begin_search_epoch();
    submit_query(SearchRequest {
        app: app.clone(),
        query: build_query(&keyword, filter, text_kind, &tags, 0, favorited_only),
        seq,
        cancel_epoch,
        append: false,
        reload_filters: QUERY.with(|state| state.borrow().reload_filters),
    });
}

fn submit_query(mut request: SearchRequest) {
    request.query.filters.source_app = QUERY.with(|state| state.borrow().source_app.clone());
    if let Some(request) = QUERY.with(|state| state.borrow_mut().enqueue(request)) {
        spawn_query(request);
    }
}

fn spawn_query(
    SearchRequest {
        app,
        mut query,
        seq,
        cancel_epoch,
        append,
        reload_filters,
    }: SearchRequest,
) {
    thread::spawn(move || {
        let repository = &app.core().repository;
        if !repository.is_search_epoch_current(cancel_epoch) {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(next) = QUERY.with(|state| state.borrow_mut().finish_query()) {
                    spawn_query(next);
                }
            });
            return;
        }
        // 预置标签必须先求交集，标签失败时不能退化成无筛选查询。
        let filters = reload_filters
            .then(|| {
                let tags = repository
                    .list_tags()
                    .map_err(|error| ("标签读取失败，请重试", error))?;
                let sources = repository
                    .list_source_apps()
                    .map_err(|error| ("来源应用读取失败，请重试", error))?;
                Ok((tags, sources))
            })
            .transpose();
        let result = filters.map(|filters| {
            if let (Some((tags, _)), Some(selected)) = (&filters, &mut query.filters.tag_names) {
                let known: HashSet<_> = tags.iter().map(|tag| tag.name.to_lowercase()).collect();
                selected.retain(|tag| known.contains(&tag.to_lowercase()));
            }
            let selected = query.filters.tag_names.clone().unwrap_or_default();
            (
                filters,
                selected,
                repository.search_cancellable(query, cancel_epoch),
            )
        });
        let _ = slint::invoke_from_event_loop(move || {
            if QUERY.with(|state| state.borrow().seq == seq) {
                match result {
                    Err((message, error)) => {
                        warn!("搜索筛选读取失败: {error}");
                        app.with_search(|win| {
                            win.set_source_apps(ModelRc::default());
                            win.set_tag_chips(ModelRc::default());
                            win.set_active_tag_count(0);
                        });
                        apply_first_page_error(&app, seq, message);
                    }
                    Ok((filters, selected, page)) => {
                        if let Some((tags, sources)) = filters {
                            app.with_search(|win| {
                                let mut names: Vec<slint::SharedString> =
                                    sources.into_iter().map(Into::into).collect();
                                let current = win.get_active_source();
                                if !current.is_empty() {
                                    if let Some(name) = names
                                        .iter_mut()
                                        .find(|name| name.eq_ignore_ascii_case(&current))
                                    {
                                        *name = current;
                                    } else {
                                        names.insert(0, current);
                                    }
                                }
                                win.set_source_apps(ModelRc::new(VecModel::from(names)));
                            });
                            apply_tags(&app, tags, selected);
                        }
                        match page {
                            Ok(page) => apply_page(&app, page, seq, append),
                            Err(floatpaste_core::domain::error::AppError::OperationCancelled) => {}
                            Err(error) => {
                                warn!(append, "搜索读取失败: {error}");
                                if append {
                                    apply_page_error(&app, seq);
                                } else {
                                    apply_first_page_error(&app, seq, "数据读取失败，请重试");
                                }
                            }
                        }
                    }
                }
            }
            if let Some(next) = QUERY.with(|state| state.borrow_mut().finish_query()) {
                spawn_query(next);
            }
        });
    });
}

pub(super) fn apply_first_page_error(app: &App, seq: u64, message: &str) {
    let current = QUERY.with(|state| {
        let mut state = state.borrow_mut();
        if state.seq != seq {
            return false;
        }
        state.discard_pages();
        true
    });
    if current {
        app.with_search(|win| {
            clear_result_rows(app, win);
            win.set_loading(false);
            win.set_load_error_text(message.into());
            win.set_load_failed(true);
        });
        sync_height_after_landing(app);
    }
}

/// 查询落地：写入缓存/模型，按 id 锚点恢复选中（对齐 items 变更 effect）
pub(super) fn apply_page(app: &App, result: SearchResult, seq: u64, append: bool) {
    let valid = QUERY.with(|state| {
        let mut state = state.borrow_mut();
        if state.seq != seq {
            return false;
        }
        state.fetching = false;
        state.fetching_next = false;
        state.total = result.total;
        true
    });
    if !valid {
        return;
    }

    // 分页追加优先原地扩展窗口现有的行模型：整体替换会让 Slint 销毁并重建
    // 全部行卡片，耗时随已加载行数增长。只在窗口模型是与条目缓存同步的
    // VecModel 时成立，否则回退整表重建
    let win = app.search.upgrade();
    let rows = win.as_ref().filter(|_| append).map(SearchWindow::get_rows);
    let append_model = rows
        .as_ref()
        .and_then(|rows| rows.as_any().downcast_ref::<VecModel<SearchRow>>())
        .filter(|model| model.row_count() == app.state.search_item_count());

    if append {
        app.state.append_search_items(&result.items);
    } else {
        app.state.set_search_items(result.items.clone());
    }
    let count = app.state.search_item_count();
    // 分页游标与是否还有下一页（对齐 getNextPageParam：offset + items.length < total）
    let has_more = QUERY.with(|state| {
        let mut state = state.borrow_mut();
        state.offset = count as u32;
        state.has_more = state.offset < result.total;
        state.has_more
    });

    let selected_index = SELECTED_ID.with(|slot| {
        let mut selected_id = slot.borrow_mut();
        if let Some(index) = selected_id
            .as_deref()
            .and_then(|id| app.state.search_item_index(id))
        {
            return index;
        }
        *selected_id = app.state.search_item_at(0).map(|item| item.id);
        0
    });

    if let Some(win) = &win {
        win.set_loading(false);
        win.set_load_failed(false);
        win.set_show_result_count(true);
        win.set_result_count(count as i32);
        win.set_result_total(result.total as i32);
        win.set_has_next_page(has_more);
        win.set_fetching_next(false);
    }
    update_empty_state(app);
    if let (Some(win), Some(model)) = (win, append_model) {
        let new_rows = make_rows(app, &result.items);
        win.set_selected(selected_index as i32);
        win.set_actions_menu_row(-1);
        model.extend_from_slice(&new_rows);
    } else {
        build_rows(app);
    }
    // 记录每次分页追加落地及已加载行数，供深分页基准核对追加次数。
    if append {
        tracing::debug!(seq, rows = count, "追加落地");
    }
    // 首页只预取首屏附近；其余由行进入视口时按需补齐。
    if !append {
        thumbnails::cancel_search();
        ensure_thumbnails(app, &result.items[..result.items.len().min(12)]);
    }
    if append {
        sync_height();
    } else {
        sync_height_after_landing(app);
    }
}

/// 触底预载（对齐 fetchNextPage：offset + items.length < total）
pub(super) fn fetch_next(app: &App) {
    let (has_more, fetching, fetching_next, keyword, filter, text_kind, favorited_only, tags) =
        QUERY.with(|state| {
            let state = state.borrow();
            (
                state.has_more,
                state.fetching,
                state.fetching_next,
                state.keyword.clone(),
                state.filter,
                state.text_kind,
                state.favorited_only,
                state.tags.clone(),
            )
        });
    if !has_more || fetching || fetching_next {
        return;
    }
    let offset = app.state.search_item_count() as u32;
    let seq = QUERY.with(|state| {
        let mut state = state.borrow_mut();
        state.fetching_next = true;
        state.seq += 1;
        state.seq
    });
    app.with_search(|win| {
        win.set_page_failed(false);
        win.set_fetching_next(true);
    });

    let cancel_epoch = app.core().repository.begin_search_epoch();
    submit_query(SearchRequest {
        app: app.clone(),
        query: build_query(&keyword, filter, text_kind, &tags, offset, favorited_only),
        seq,
        cancel_epoch,
        append: true,
        reload_filters: false,
    });
}

pub(super) fn apply_page_error(app: &App, seq: u64) {
    let current = QUERY.with(|state| {
        let mut state = state.borrow_mut();
        if state.seq != seq {
            return false;
        }
        state.fetching_next = false;
        true
    });
    if current {
        app.with_search(|win| {
            win.set_fetching_next(false);
            win.set_page_failed(true);
        });
    }
}

/// 新剪贴内容入库：在途分页失效，从第一页重查（关键词/筛选保持，
/// 选中按 id 锚点恢复；对齐旧版 queryClient.invalidateQueries）
pub(crate) fn notify_clips_changed(app: &App) {
    if !app.state.is_search_active() {
        return;
    }
    run_query(app);
}

/// 编辑器内保存/删除/改标签后的刷新：搜索窗此时处于隐藏失活态，
/// 跳过活跃判定强制重查（列表行与标签筛选 chips——chips 仅在会话
/// 打开时加载，不随查询重载），保证返回时已反映变更
pub(crate) fn refresh_after_editor(app: &App) {
    QUERY.with(|state| state.borrow_mut().reload_filters = true);
    run_query(app);
}
