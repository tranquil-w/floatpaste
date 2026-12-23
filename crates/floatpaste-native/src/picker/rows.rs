use super::*;

/* ───────────────── 列表刷新 ───────────────── */

/// 会话开始：仅做轻量 UI 状态重置，列表查询交给后台线程与底图准备并行执行。
pub(super) fn reset_activate_state(
    app: &App,
    win: &QuickPasteWindow,
    settings: &floatpaste_core::domain::settings::UserSetting,
) {
    reset_delete_arm(app);
    app.state.set_selected_id(None);
    win.set_monitoring_paused(settings.pause_monitoring);
    win.set_digit_shortcuts_enabled(settings.picker_digit_shortcuts_enabled);
    win.set_loading(false);
    win.set_load_failed(false);
    win.set_preview_scroll_top(0.0);
}

pub(super) fn spawn_activate_list(app: &App, epoch: u64, limit: u32) {
    let app_cb = app.clone();
    let repo = app.core().repository.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("picker-list".into())
        .spawn(move || {
            let started = Instant::now();
            let result = repo.list_recent(limit);
            let query_ms = started.elapsed().as_millis();
            let _ = slint::invoke_from_event_loop(move || {
                on_activate_list_ready(&app_cb, epoch, result, query_ms);
            });
        })
    {
        warn!("启动速贴列表加载线程失败，回退同步查询: {error}");
        let started = Instant::now();
        let result = app.core().repository.list_recent(limit);
        on_activate_list_ready(app, epoch, result, started.elapsed().as_millis());
    }
}

pub(super) fn on_activate_list_ready(
    app: &App,
    epoch: u64,
    result: Result<Vec<ClipItemSummary>, AppError>,
    query_ms: u128,
) {
    if !app.state.is_current_picker_activation(epoch) {
        return;
    }
    tracing::debug!(
        session_id = app.state.picker_session().session_id,
        query_ms,
        row_count = result.as_ref().map_or(0, Vec::len),
        success = result.is_ok(),
        keep_anchor = false,
        "速贴列表查询完成"
    );
    app.with_picker(|win| win.set_loading(false));
    apply_list_result(app, result, false);
    app.with_picker(|win| {
        win.set_selected(0);
        win.set_scroll_generation(win.get_scroll_generation() + 1);
    });
    let ready = PENDING_REVEAL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(pending) = guard.as_mut().filter(|p| p.epoch == epoch) else {
            return None;
        };
        pending.list_ready = true;
        if pending.prepared.is_some() {
            guard.take()
        } else {
            None
        }
    });
    if let Some(pending) = ready {
        let prepared = pending.prepared.unwrap_or((pending.fallback, None));
        commit_prepared_reveal(app, pending.size, epoch, prepared, pending.started);
    }
}

/// 剪贴板变化：按 id 锚点恢复选中（对齐 PickerShell 的 items 变更 effect）
pub fn refresh_list_changed(app: &App) {
    if !app.state.is_picker_active() {
        return;
    }
    refresh_list(app, true);
}

/// 设置保存后刷新提示和已缓存的动作目录，不重新查询或改变选中条目。
pub(crate) fn refresh_copy(app: &App) {
    close_actions(app);
    let settings = app.state.current_settings();
    app.with_picker(|win| {
        win.set_monitoring_paused(settings.pause_monitoring);
        win.set_digit_shortcuts_enabled(settings.picker_digit_shortcuts_enabled);
        win.set_header_hint_visible(settings.picker_header_hint_visible);
        win.global::<PanelGeometry>()
            .set_card_height(settings.picker_card_height as f32);
        build_rows(app, win, &app.state.items());
    });
}

/// 编辑器内保存/删除/改标签后的刷新：速贴此时处于失活态，
/// 跳过活跃判定强制重排，保证返回时列表已反映变更
pub fn refresh_after_editor(app: &App) {
    refresh_list(app, true);
}

/// 重新查询列表并重建行模型。
/// keep_anchor=true 时保持当前选中（按 id 恢复）；false 时选中归零
pub(super) fn refresh_list(app: &App, keep_anchor: bool) {
    reset_delete_arm(app);
    let settings = app.state.current_settings();
    let limit = settings.picker_record_limit.clamp(9, 1000);

    let query_started = Instant::now();
    let result = app.core().repository.list_recent(limit);
    tracing::debug!(
        session_id = app.state.picker_session().session_id,
        query_ms = query_started.elapsed().as_millis(),
        row_count = result.as_ref().map_or(0, Vec::len),
        success = result.is_ok(),
        keep_anchor,
        "速贴列表查询完成"
    );
    apply_list_result(app, result, keep_anchor);
}

pub(super) fn apply_list_result(
    app: &App,
    result: Result<Vec<ClipItemSummary>, AppError>,
    keep_anchor: bool,
) {
    match result {
        Ok(items) => {
            let anchor_id = if keep_anchor {
                app.state.selected_id()
            } else {
                None
            };
            app.state.set_items(items.clone());

            let win = match app.picker.upgrade() {
                Some(win) => win,
                None => return,
            };
            win.set_load_failed(false);

            let selected_index = match &anchor_id {
                Some(id) => items
                    .iter()
                    .position(|item| &item.id == id)
                    .unwrap_or_else(|| {
                        // 锚点条目已被删除：落到当前 index 指向的条目上
                        let current = win.get_selected().max(0) as usize;
                        current.min(items.len().saturating_sub(1))
                    }),
                None => 0,
            };
            app.state
                .set_selected_id(items.get(selected_index).map(|item| item.id.clone()));
            win.set_selected(selected_index as i32);

            // 行集整体重建（剪贴板变化/收藏刷新/缩略图回填）：浮层锚定的
            // 行号可能已漂移，收起菜单，避免菜单作用到换位后的条目
            win.set_actions_row(-1);

            build_rows(app, &win, &items);
            let thumbnails_started = Instant::now();
            thumbnails::ensure_picker(app, visible_range(&win));
            // dispatch_ms 只覆盖缓存检查与任务派发，不含后台线程的解码耗时
            tracing::debug!(
                session_id = app.state.picker_session().session_id,
                dispatch_ms = thumbnails_started.elapsed().as_millis(),
                "速贴缩略图任务派发完成"
            );
        }
        Err(error) => {
            warn!("加载速贴列表失败: {error}");
            app.with_picker(|win| {
                win.set_load_failed(true);
                win.set_load_error_text("数据读取失败，请重试".into());
            });
        }
    }
}

/// 用 Slint 排版引擎把预览裁到可用高度的纯裁排核心。
/// measure 返回候选串在给定宽度下的排版高度（逻辑像素），与窗口解耦
/// 以便单元测试固定裁切语义：
/// - 文本放得下且非截断源 → 原样返回（对齐 line-clamp 不溢出不加省略号）
/// - 否则二分最大前缀使「前缀 + …」仍放得下预算行；截断源（原文更长）
///   即便恰好排满预算行也会补出省略号，截断无省略号会被感知为显示不全
pub fn clamp_preview_with(
    measure: &mut dyn FnMut(&str, f32) -> f32,
    text: &str,
    avail_logical: f32,
    source_truncated: bool,
    available_height: f32,
) -> String {
    if text.is_empty() || avail_logical <= 0.0 {
        return text.to_string();
    }
    fn fits_with_ellipsis(
        measure: &mut dyn FnMut(&str, f32) -> f32,
        text: &str,
        count: usize,
        avail_logical: f32,
        budget: f32,
    ) -> bool {
        let mut candidate: String = text.chars().take(count).collect();
        let trimmed = candidate.trim_end().len();
        candidate.truncate(trimmed);
        candidate.push('…');
        measure(candidate.as_str(), avail_logical) <= budget + 0.5
    }

    let full_height = measure(text, avail_logical);
    if full_height <= available_height + 0.5 && !source_truncated {
        return text.to_string();
    }
    if fits_with_ellipsis(
        measure,
        text,
        text.chars().count(),
        avail_logical,
        available_height,
    ) {
        let mut trimmed = text.trim_end().to_string();
        trimmed.push('…');
        return trimmed;
    }
    if !fits_with_ellipsis(measure, text, 0, avail_logical, available_height) {
        return "…".into();
    }
    let mut lo = 0usize;
    let mut hi = text.chars().count();
    while hi - lo > 1 {
        let mid = (lo + hi) / 2;
        if fits_with_ellipsis(measure, text, mid, avail_logical, available_height) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let mut candidate: String = text.chars().take(lo).collect();
    let trimmed = candidate.trim_end().len();
    candidate.truncate(trimmed);
    candidate.push('…');
    candidate
}

/// 行内裁排：度量走 measure-preview 标尺（Slint 排版引擎，字重固定重字重
/// ——见 picker.slint，选中两态共用同一串）。
pub(super) fn clamp_preview(
    win: &QuickPasteWindow,
    text: &str,
    avail_logical: f32,
    source_truncated: bool,
    available_height: f32,
    is_code: bool,
) -> String {
    clamp_preview_with(
        &mut |candidate, width| win.invoke_measure_preview(candidate.into(), width, is_code),
        text,
        avail_logical,
        source_truncated,
        available_height,
    )
}

/// 预览可用宽：以 slint 列表布局实测上报为准（单一事实来源）。
/// 列表未实例化（首帧，preview-width-* 为 0）时按窗口宽兜底：窗口宽 −
/// 卡片边框/滚动槽/列表与行内边距（常量读 PanelGeometry，与 slint 布局
/// 同式）− 缩略图列。实测值到位后 preview-widths-changed 会触发重裁修正
pub(super) fn preview_avail_widths(win: &QuickPasteWindow) -> (f32, f32) {
    let reported_no_thumb = win.get_preview_width_no_thumb();
    if reported_no_thumb > 0.0 {
        return (reported_no_thumb, win.get_preview_width_thumb());
    }
    let geo = win.global::<PanelGeometry>();
    let chrome = 2.0 * (geo.get_card_border() + geo.get_shadow_margin())
        + geo.get_scroll_slot()
        + geo.get_preview_pad_h();
    let thumb_column = geo.get_thumb_size() + geo.get_thumb_gap();
    // window().size() 为物理像素；度量标尺与布局都以逻辑像素运作
    let scale = win.window().scale_factor();
    let panel_logical = win.window().size().width as f32 / scale;
    let no_thumb = (panel_logical - chrome).max(40.0);
    (no_thumb, (no_thumb - thumb_column).max(40.0))
}

pub(super) fn build_rows(app: &App, win: &QuickPasteWindow, items: &[ClipItemSummary]) {
    let geometry_started = Instant::now();
    let digit_enabled = win.get_digit_shortcuts_enabled();
    let settings = app.state.current_settings();
    let keys = &settings.session_keys;
    win.set_delete_shortcut(keys.delete_entry.clone().into());
    win.set_dismiss_shortcut(keys.dismiss.clone().into());
    win.set_open_actions_shortcut(keys.open_actions.clone().into());
    let geometry_ms = geometry_started.elapsed().as_millis();
    let rows_started = Instant::now();
    let rows: Vec<ClipRow> = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let thumb = thumbnails::cached(&item.id);
            let is_code = item.r#type == "text" && item.text_kind == TextKind::Code;
            let is_file = item.r#type == "file";
            ClipRow {
                id: item.id.clone().into(),
                preview: item.content_preview.as_str().into(),
                preview_pending: !is_file,
                preview_source_truncated: item.r#type == "text"
                    && item.content_preview.chars().count() >= PREVIEW_SOURCE_LIMIT,
                is_code,
                is_file,
                type_label: (is_file && item.file_count > 1)
                    .then(|| file_count_label(item))
                    .flatten()
                    .unwrap_or_else(|| clip_type_label(item))
                    .into(),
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
                favorited: item.is_favorited,
                digit: if digit_enabled && index < 9 {
                    SharedString::from((index + 1).to_string())
                } else {
                    SharedString::from("")
                },
                has_thumb: thumb.is_some(),
                thumb: thumb.unwrap_or_default(),
                tags: {
                    let shown: Vec<SharedString> = item
                        .tags
                        .iter()
                        .take(1)
                        .map(|tag| SharedString::from(tag.clone()))
                        .collect();
                    ModelRc::new(Rc::new(VecModel::from(shown)))
                },
                tag_more: item.tags.len().saturating_sub(1) as i32,
                actions: {
                    let mut actions = paste_action_summaries(
                        item,
                        &keys.confirm,
                        &keys.confirm_as_file,
                        &settings.secondary_paste,
                    );
                    crate::paste_actions::append_named_file(
                        item,
                        settings.skip_text_file_naming,
                        &mut actions,
                    );
                    action_items(&actions)
                },
            }
        })
        .collect();

    let rows_time = rows_started.elapsed();
    let publish_started = Instant::now();
    win.set_rows(ModelRc::new(Rc::new(VecModel::from(rows))));
    let publish_ms = publish_started.elapsed().as_millis();
    let preview_started = Instant::now();
    let realized_previews = realize_visible_previews(win);
    tracing::debug!(
        session_id = app.state.picker_session().session_id,
        row_count = items.len(),
        geometry_ms,
        realized_previews,
        preview_ms = preview_started.elapsed().as_millis(),
        projection_ms = rows_time.as_millis(),
        publish_ms,
        "速贴行模型准备完成"
    );
}

/// 软件排版只处理可见卡片，并在上下各预留少量条目供连续滚动。
pub(super) fn visible_range(win: &QuickPasteWindow) -> std::ops::Range<usize> {
    let rows = win.get_rows();
    let geo = win.global::<PanelGeometry>();
    let stride = geo.get_row_stride().max(1.0);
    let scroll = win.get_preview_scroll_top().max(0.0);
    let scale = win.window().scale_factor();
    let window_height = win.window().size().height as f32 / scale;
    let start = ((scroll / stride).floor() as usize).saturating_sub(1);
    let end = (((scroll + window_height) / stride).ceil() as usize + 2).min(rows.row_count());
    start..end
}

pub(super) fn realize_visible_previews(win: &QuickPasteWindow) -> usize {
    let geo = win.global::<PanelGeometry>();
    let rows = win.get_rows();
    let (no_thumb, with_thumb) = preview_avail_widths(win);
    let mut realized = 0;
    for index in visible_range(win) {
        let Some(mut row) = rows.row_data(index).filter(|row| row.preview_pending) else {
            continue;
        };
        let width = if row.has_thumb { with_thumb } else { no_thumb };
        row.preview = clamp_preview(
            win,
            row.preview.as_str(),
            (width - geo.get_row_action_width()).max(40.0),
            row.preview_source_truncated,
            geo.get_preview_height(),
            row.is_code,
        )
        .into();
        row.preview_pending = false;
        rows.set_row_data(index, row);
        realized += 1;
    }
    realized
}

thread_local! {
    /// 宽度变化重裁的防抖令牌：新触发使旧回调失效
    static RECLAMP_TOKEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// 面板宽度变化（拖拽缩放）后按新宽度重裁预览（150ms 防抖）
pub fn schedule_preview_reclamp(app: &App) {
    let token = RECLAMP_TOKEN.with(|value| {
        value.set(value.get() + 1);
        value.get()
    });
    let app = app.clone();
    slint::Timer::single_shot(std::time::Duration::from_millis(150), move || {
        if RECLAMP_TOKEN.with(|value| value.get()) != token || !app.state.is_picker_active() {
            return;
        }
        let items = app.state.items();
        app.with_picker(|win| build_rows(&app, win, &items));
    });
}

/// 异步补齐缩略图：先渲染已有缓存，后台解码缺失项后回填行模型
pub(crate) fn refresh_thumbnails(app: &App, changed: &HashSet<String>) {
    app.with_picker(|win| {
        let rows = win.get_rows();
        let mut updated = false;
        for id in changed {
            let Some((index, item)) = app.state.picker_item_by_id(id) else {
                continue;
            };
            let Some(mut row) = rows.row_data(index).filter(|row| row.id.as_str() == id) else {
                continue;
            };
            let thumb = thumbnails::cached(id);
            if thumb.is_some() || row.has_thumb {
                row.has_thumb = thumb.is_some();
                row.thumb = thumb.unwrap_or_default();
                row.preview = item.content_preview.as_str().into();
                row.preview_pending = true;
                rows.set_row_data(index, row);
                updated = true;
            }
        }
        if updated {
            realize_visible_previews(win);
            if app.state.is_picker_active() {
                thumbnails::ensure_picker(app, visible_range(win));
            }
        }
    });
}
