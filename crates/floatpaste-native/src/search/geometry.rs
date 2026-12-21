use super::*;

/* ───────────────── 高度棘轮同步 ───────────────── */

/// 置一次收缩许可。首页落地走 sync_height_after_landing，物化后立即读数。
/// 删除、取消收藏、分页追加由布局物化后的 heights-changed 驱动读数，
/// 命令式调用点不得读未物化的列表高度。筛选面板开合时列表保持已物化状态，
/// 头部高度可立即求值，面板回调直接读数。
pub(super) fn sync_height() {
    ALLOW_SHRINK.with(|flag| flag.set(true));
}

/// 首页落地（含读取失败）后同步读数。list-content-height 只按已实例化
/// 的子项求值，新行与状态页物化前读到的是上一页的缓存值。若物化期间
/// observed-nh 触发，回调会先读一次，随后显式读数因 target == last 返回。
/// 即使加载占位与空态或失败态同高、heights-changed 不触发，也会立即
/// 读数，无需等渲染帧或定时器。此处使用 Slint 私有接口，升级时须复核。
pub(super) fn sync_height_after_landing(app: &App) {
    use slint::private_unstable_api::re_exports::WindowInner;

    let Some(win) = app.search.upgrade() else {
        return;
    };
    sync_height();
    WindowInner::from_pub(win.window()).ensure_tree_instantiated();
    apply_height(app);
}

/// 列表自然高净变化时读一次已物化的布局。落地前后列表自然高相同
/// 时，由 sync_height_after_landing 显式读数。
pub(super) fn heights_changed(app: &App) {
    apply_height(app);
}

/// 读数并应用目标高度：target = min(max, slack + chrome + 列表内容高)。
/// 顶边锚定伸缩（左上不动、底边伸缩），开窗后任何高度变化都不重定位，
/// 上边沿保持 finish_show 居中落位。结构性变化通过 sync_height() 置
/// 收缩许可，每次读数都消费（棘轮）。加载态的占位高度无收缩许可，
/// 内容落地后再按终值调整。
pub(super) fn apply_height(app: &App) {
    let Some(win) = app.search.upgrade() else {
        return;
    };
    let geo = win.global::<SearchGeometry>();
    let target_logical =
        (geo.get_height_slack() + win.get_chrome_height() + win.get_list_content_height())
            .min(geo.get_window_max_height());
    let scale = win.window().scale_factor();
    let target = (target_logical * scale).round() as i32;
    let last = LAST_HEIGHT.with(|value| value.get()) as i32;
    tracing::debug!(
        "高度读数: target={target} last={last} loading={} rows={} natural={:.0} chrome={:.0}",
        win.get_loading(),
        win.get_rows().row_count(),
        win.get_list_content_height(),
        win.get_chrome_height()
    );
    let allow = ALLOW_SHRINK.with(|flag| flag.replace(false));
    if target == last {
        return;
    }
    if !allow && target < last {
        tracing::debug!("高度同步跳过（无收缩许可）: target={target} last={last}");
        return;
    }
    tracing::debug!(
        "高度应用: {last} -> {target} (loading={} rows={})",
        win.get_loading(),
        win.get_rows().row_count()
    );
    LAST_HEIGHT.with(|value| value.set(target as f32));
    // 开窗基线只记「默认视图」落地高度：筛选空态/少结果/关键词命中的
    // 收缩态高度不作为下次开窗起步（会话重置后必然回到默认视图）。
    // 判定读 QUERY（防抖后生效的查询词）——落地必发生在查询生效后，
    // 与本次结果行同源
    let default_view = QUERY.with(|state| {
        let state = state.borrow();
        state.keyword.trim().is_empty()
            && state.filter == 0
            && !state.favorited_only
            && state.text_kind == 0
            && state.tags.is_empty()
    });
    if default_view
        && !win.get_advanced_filters_open()
        && !win.get_loading()
        && win.get_rows().row_count() > 0
    {
        OPEN_BASE_HEIGHT.with(|value| value.set(target as f32));
        tracing::debug!("开窗基线更新: {target}");
    }
    let width_px = (geo.get_window_width() * scale).round() as i32;
    win.window().set_size(PhysicalSize::new(
        width_px.max(1) as u32,
        target.max(1) as u32,
    ));
}

/* ───────────────── 窗口拖拽 ───────────────── */

pub(super) fn drag_started(app: &App) {
    tooltip::cancel(app);
    let hwnd = app.state.search_hwnd.load(Ordering::SeqCst);
    if hwnd != 0 {
        window_control::begin_window_gesture(
            hwnd,
            floatpaste_core::platform::windows::window_control::GestureMode::Move,
            0,
            0,
        );
    }
}

pub(super) fn drag_moved(app: &App) {
    let hwnd = app.state.search_hwnd.load(Ordering::SeqCst);
    if hwnd != 0 {
        window_control::update_window_gesture(hwnd);
    }
}

pub(super) fn drag_finished(app: &App) {
    let hwnd = app.state.search_hwnd.load(Ordering::SeqCst);
    if hwnd != 0 {
        window_control::end_window_gesture(hwnd);
    }
}
