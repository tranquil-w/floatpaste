use super::*;

/* ───────────────── 定位 ───────────────── */

/// 本次上屏的窗口物理尺寸：有记忆用记忆（落盘的已是物理像素），无记忆按
/// 设计尺寸与显示器缩放折算。定位与定尺寸必须取自同一组数——首开（或刚从
/// 编辑器返回）时窗口尺寸是这里算出来、刚请求下去的值，回读窗口拿到的
/// 还可能是装配期旧值
pub(super) fn resolve_physical_size(app: &App, scale_factor: f32) -> slint::PhysicalSize {
    let (width, height) =
        PickerPositionService::resolve_window_size(&app.core().repository, scale_factor)
            .ok()
            .flatten()
            .unwrap_or_else(|| default_window_size(scale_factor));
    slint::PhysicalSize::new(width, height)
}

/// 按设置模式定位并上屏。窗口尺寸是定位的输入而非输出：速贴的三种模式
/// 都要拿它与工作区边界一起约束，保证无论光标贴在屏幕哪一侧，窗口都
/// 整块落在光标所在显示器的工作区内，且优先贴近光标。`physical_size`
/// 必须是窗口**真实**的物理尺寸（传小了约束即失效）
/// 定位解析（纯计算，不动窗口）：定位模式解析 + 光标兜底。
/// 返回 None 表示模式解析与光标兜底均不可得
pub(super) fn resolve_window_position(
    app: &App,
    settings: &UserSetting,
    physical_size: slint::PhysicalSize,
    target_window_hwnd: Option<isize>,
) -> Option<ScreenPoint> {
    let width = physical_size.width.max(1) as i32;
    let height = physical_size.height.max(1) as i32;
    let mode = settings.picker_position_mode.clone();
    // 解析失败（仓储报错 / 工作区不可得）回退到贴光标
    PickerPositionService::resolve_window_position(
        &app.core().repository,
        &mode,
        width,
        height,
        target_window_hwnd,
    )
    .ok()
    .flatten()
    .or_else(|| resolve_near_cursor(width, height))
}

pub(super) fn shadow_margin_px(win: &QuickPasteWindow) -> i32 {
    (win.global::<PanelGeometry>().get_shadow_margin() * win.window().scale_factor()).round() as i32
}

pub(super) type PreparedReveal = (Option<ScreenPoint>, Option<(Vec<u8>, u32, u32)>);

// 简化: 同时只容许一份准备任务；系统调用未返回时后续呼出直接回退，
// 不为每次按键堆积线程。升级：需要并行准备时再引入有界任务队列。
pub(super) static PREPARATION_BUSY: AtomicBool = AtomicBool::new(false);

pub(super) struct PreparationGuard;

impl Drop for PreparationGuard {
    fn drop(&mut self) {
        PREPARATION_BUSY.store(false, Ordering::Release);
    }
}

#[cfg(test)]
pub(super) fn spawn_preparation(
    task: impl FnOnce() -> PreparedReveal + Send + 'static,
) -> Option<mpsc::Receiver<PreparedReveal>> {
    spawn_preparation_with_notify(|| {}, task)
}

pub(super) fn spawn_preparation_with_notify(
    on_done: impl FnOnce() + Send + 'static,
    task: impl FnOnce() -> PreparedReveal + Send + 'static,
) -> Option<mpsc::Receiver<PreparedReveal>> {
    if PREPARATION_BUSY.swap(true, Ordering::AcqRel) {
        tracing::debug!("速贴后台准备任务仍在执行，本次直接回退");
        return None;
    }
    let guard = PreparationGuard;
    let (tx, rx) = mpsc::sync_channel(1);
    if let Err(error) = std::thread::Builder::new()
        .name("picker-prepare".into())
        .spawn(move || {
            let _guard = guard;
            let _ = tx.send(task());
            on_done();
        })
    {
        warn!("启动速贴准备线程失败: {error}");
        return None;
    }
    Some(rx)
}

/// 只把原始像素带回 UI 线程；外部进程、GDI 与 CPU 烘焙共用一个截止时间。
#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_reveal(
    app: &App,
    win: &QuickPasteWindow,
    size: slint::PhysicalSize,
    epoch: u64,
    mode: &PickerPositionMode,
    tokens: theme::ThemeTokens,
    started: Instant,
    wait_for_list: bool,
) {
    let setup_started = Instant::now();
    let settings = app.state.current_settings();
    let material = settings.window_material;
    win.set_material_active(matches!(material, WindowMaterial::Mica));
    // 旧底图属于上一次会话；超时也不能露出旧屏幕内容。
    win.set_blur_active(false);
    let fixed = crate::dock::point(size);
    let fallback = if fixed.is_some() {
        fixed
    } else if matches!(mode, PickerPositionMode::LastPosition) {
        resolve_parked_position(app, size)
    } else {
        resolve_near_cursor(size.width as i32, size.height as i32)
    };
    let repository = app.core().repository.clone();
    let session = app.state.picker_session();
    let state = app.state.clone();
    let mode = mode.clone();
    let scale = win.window().scale_factor();
    let margin = shadow_margin_px(win);
    let corner = (win.global::<PanelGeometry>().get_card_radius() * scale).round() as usize;
    let app_notify = app.clone();
    let rx = spawn_preparation_with_notify(
        move || {
            let _ = slint::invoke_from_event_loop(move || {
                on_preparation_ready(&app_notify, epoch);
            });
        },
        move || {
            let _span =
                tracing::info_span!("picker_preparation", session_id = session.session_id, epoch)
                    .entered();
            if !state.is_current_picker_activation(epoch) || started.elapsed() >= PREPARATION_BUDGET
            {
                return (fallback, None);
            }
            let point = fixed
                .or_else(|| {
                    PickerPositionService::resolve_window_position(
                        &repository,
                        &mode,
                        size.width as i32,
                        size.height as i32,
                        session.target_window_hwnd,
                    )
                    .ok()
                    .flatten()
                })
                .or(fallback);
            tracing::debug!(
                elapsed_ms = started.elapsed().as_millis(),
                "速贴定位准备完成"
            );
            if !state.is_current_picker_activation(epoch) || started.elapsed() >= PREPARATION_BUDGET
            {
                return (point, None);
            }
            let backdrop = point.and_then(|point| {
                prepare_picker_backdrop(point, size, margin, scale, corner, material, &tokens)
            });
            (point, backdrop)
        },
    );
    tracing::debug!(
        session_id = session.session_id,
        setup_ms = setup_started.elapsed().as_millis(),
        elapsed_ms = started.elapsed().as_millis(),
        "速贴后台准备派发完成"
    );
    wait_for_preparation(app, size, epoch, fallback, started, rx, wait_for_list);
}

pub(super) fn wait_for_preparation(
    app: &App,
    size: slint::PhysicalSize,
    epoch: u64,
    fallback: Option<ScreenPoint>,
    started: Instant,
    rx: Option<mpsc::Receiver<PreparedReveal>>,
    wait_for_list: bool,
) {
    let prepared = if rx.is_none() {
        info!(
            session_id = app.state.picker_session().session_id,
            reason = "worker_unavailable",
            budget_ms = PREPARATION_BUDGET.as_millis(),
            elapsed_ms = started.elapsed().as_millis(),
            "速贴准备超时或不可用，回退实底与备用位置"
        );
        Some((fallback, None))
    } else {
        None
    };
    let list_ready = !wait_for_list;
    if list_ready {
        if let Some(prepared) = prepared {
            cancel_reveal();
            commit_prepared_reveal(app, size, epoch, prepared, started);
            return;
        }
    }
    PENDING_REVEAL.with(|slot| {
        *slot.borrow_mut() = Some(PendingReveal {
            epoch,
            size,
            fallback,
            started,
            rx,
            prepared,
            list_ready,
        });
    });
    let remaining = PREPARATION_BUDGET.saturating_sub(started.elapsed());
    let app_cb = app.clone();
    REVEAL_TIMER.with(|timer| {
        timer
            .borrow()
            .start(slint::TimerMode::SingleShot, remaining, move || {
                on_preparation_deadline(&app_cb, epoch);
            });
    });
}

pub(super) fn on_preparation_ready(app: &App, epoch: u64) {
    if !app.state.is_current_picker_activation(epoch) {
        return;
    }
    enum ReadyAction {
        None,
        Commit(PendingReveal, PreparedReveal),
        Deadline,
    }
    let action = PENDING_REVEAL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(pending) = guard.as_mut().filter(|p| p.epoch == epoch) else {
            return ReadyAction::None;
        };
        if pending.started.elapsed() >= PREPARATION_BUDGET {
            return ReadyAction::Deadline;
        }
        let Some(rx) = pending.rx.take() else {
            return ReadyAction::None;
        };
        let result = match rx.try_recv() {
            Ok(prepared) => prepared,
            Err(mpsc::TryRecvError::Disconnected) => {
                info!(
                    session_id = app.state.picker_session().session_id,
                    reason = "worker_disconnected",
                    budget_ms = PREPARATION_BUDGET.as_millis(),
                    elapsed_ms = pending.started.elapsed().as_millis(),
                    "速贴准备超时或不可用，回退实底与备用位置"
                );
                (pending.fallback, None)
            }
            Err(mpsc::TryRecvError::Empty) => {
                pending.rx = Some(rx);
                return ReadyAction::None;
            }
        };
        pending.prepared = Some(result);
        if pending.list_ready {
            if let Some(pending) = guard.take() {
                let prepared = pending.prepared.clone().unwrap_or((pending.fallback, None));
                return ReadyAction::Commit(pending, prepared);
            }
        }
        ReadyAction::None
    });
    match action {
        ReadyAction::None => {}
        ReadyAction::Deadline => on_preparation_deadline(app, epoch),
        ReadyAction::Commit(pending, prepared) => {
            REVEAL_TIMER.with(|timer| timer.replace(slint::Timer::default()));
            commit_prepared_reveal(app, pending.size, epoch, prepared, pending.started);
        }
    }
}

pub(super) fn on_preparation_deadline(app: &App, epoch: u64) {
    let pending = PENDING_REVEAL.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.as_ref().is_some_and(|p| p.epoch == epoch) {
            guard.take()
        } else {
            None
        }
    });
    let Some(pending) = pending else {
        return;
    };
    if !app.state.is_current_picker_activation(epoch) {
        return;
    }
    let prepared = match pending.prepared {
        Some(prepared) => prepared,
        None => {
            info!(
                session_id = app.state.picker_session().session_id,
                reason = "deadline",
                budget_ms = PREPARATION_BUDGET.as_millis(),
                elapsed_ms = pending.started.elapsed().as_millis(),
                "速贴准备超时或不可用，回退实底与备用位置"
            );
            (pending.fallback, None)
        }
    };
    if !pending.list_ready {
        // DB 锁竞争导致列表未按时返回时先显示加载态，后台返回后按代际回填。
        app.state.set_items(Vec::new());
        app.with_picker(|win| {
            win.set_rows(ModelRc::default());
            win.set_load_failed(false);
            win.set_loading(true);
        });
    }
    commit_prepared_reveal(app, pending.size, epoch, prepared, pending.started);
}

pub(super) fn commit_prepared_reveal(
    app: &App,
    size: slint::PhysicalSize,
    epoch: u64,
    prepared: PreparedReveal,
    started: Instant,
) {
    let Some(win) = app.picker.upgrade() else {
        return;
    };
    let Some(point) = prepared.0 else {
        warn!("速贴定位失败，窗口保持停屏位");
        hide(app, false);
        return;
    };
    if let Some((rgba, width, height)) = prepared.1 {
        let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(width, height);
        buf.make_mut_bytes().copy_from_slice(&rgba);
        win.set_blur_backdrop(slint::Image::from_rgba8(buf));
        win.set_blur_active(true);
    }
    let hwnd = app.state.picker_hwnd.load(Ordering::SeqCst);
    schedule_reveal(app, &win, hwnd, point, size, epoch, started);
}

/// 速贴底分档编排：唤起时按设置项「背景材质」现读分派（见
/// [WindowMaterial]）。速贴永不激活，DWM 对从未激活窗不渲染 Mica
/// backdrop（ADR-0005 窗口活性前提，实测确认），Mica 与 Acrylic 两档
/// 均为自绘烘焙毛玻璃、以 tint 深浅分档——Mica 档
/// [`backdrop::MICA_TINT_ALPHA`]=0.92 近不透明（Mica 材质本身不透明，
/// 行卡走不透明实卡），Acrylic 档 [`backdrop::ACRYLIC_TINT_ALPHA`]
/// =0.80（深色 tint 提亮，行卡半透玻璃卡），「无」档实底。烘焙抓屏失败（锁屏/会话
/// 切换）回实底。每次唤起重烘焙，明暗自愈
pub(super) fn prepare_picker_backdrop(
    point: ScreenPoint,
    size: slint::PhysicalSize,
    margin: i32,
    scale: f32,
    corner: usize,
    material: WindowMaterial,
    tokens: &theme::ThemeTokens,
) -> Option<(Vec<u8>, u32, u32)> {
    let tint_alpha = match material {
        WindowMaterial::Mica => backdrop::MICA_TINT_ALPHA,
        WindowMaterial::Acrylic => backdrop::ACRYLIC_TINT_ALPHA,
        WindowMaterial::None => return None,
    };
    let point = ScreenPoint {
        x: point.x + margin,
        y: point.y + margin,
    };
    let size = slint::PhysicalSize::new(
        size.width.saturating_sub(2 * margin as u32).max(1),
        size.height.saturating_sub(2 * margin as u32).max(1),
    );
    // 抓屏 → 三遍 box 模糊 → 裁回卡片尺寸 → 主题 tint → 圆角 alpha。
    let started = std::time::Instant::now();
    let blur_radius = (backdrop::BLUR_RADIUS_LOGICAL * scale).round().max(1.0) as usize;
    let (w, h) = (size.width.max(1) as usize, size.height.max(1) as usize);
    // 扩边抓屏：四周多抓一个模糊半径，模糊后裁回窗口尺寸——边缘模糊
    // 吃到窗外内容，不因滑窗边界 clamp 比中心更「实」。抓取范围钳到虚
    // 拟桌面：桌面之外 BitBlt 填不透明黑，贴屏边唤起会把黑边糊进底图；
    // clamp 语义随之落在屏幕边界（该侧本无窗外内容可吃）
    let m = blur_radius as i32;
    let (want_x, want_y) = (point.x - m, point.y - m);
    let (vx, vy, vw, vh) = screen_capture::virtual_screen_bounds();
    let cap_x = want_x.max(vx);
    let cap_y = want_y.max(vy);
    let cap_w = ((want_x + w as i32 + 2 * m).min(vx + vw) - cap_x).max(1);
    let cap_h = ((want_y + h as i32 + 2 * m).min(vy + vh) - cap_y).max(1);
    let Some(mut rgba) = screen_capture::capture_region_rgba(cap_x, cap_y, cap_w, cap_h) else {
        tracing::warn!(
            "模糊底图抓屏失败: pos=({},{}) size={}x{}",
            point.x,
            point.y,
            w,
            h
        );
        return None;
    };
    let capture_ms = started.elapsed().as_millis();
    let bake_started = Instant::now();
    if cap_w < w as i32 || cap_h < h as i32 {
        // 钳制后装不下窗口（显示器热插拔竞态）：无完整窗口区域可裁，
        // 不进 crop 的 debug_assert，回实底
        tracing::warn!(
            "模糊底图抓屏范围小于窗口: pos=({},{}) size={}x{}",
            point.x,
            point.y,
            w,
            h
        );
        return None;
    }
    let (full_w, full_h) = (cap_w as usize, cap_h as usize);
    backdrop::blur_rgba(&mut rgba, full_w, full_h, blur_radius);
    let mut rgba = backdrop::crop(
        &rgba,
        full_w,
        full_h,
        (cap_x - want_x) as usize,
        (cap_y - want_y) as usize,
        w,
        h,
    );
    if matches!(material, WindowMaterial::Mica) {
        backdrop::tint_opaque(&mut rgba, tokens.material_layer_rgb, tint_alpha);
    } else {
        backdrop::tint_acrylic(&mut rgba, tokens.material_layer_rgb, tokens.is_dark);
    }
    backdrop::bake_round_corners(&mut rgba, w, h, corner);
    // 烘焙成本监控：唤起关键路径上的新增 CPU 开销，一眼可见
    tracing::info!(
        capture_ms,
        bake_ms = bake_started.elapsed().as_millis(),
        "模糊底图烘焙: {}x{}px 半径{} 用时{}ms",
        w,
        h,
        blur_radius,
        started.elapsed().as_millis()
    );
    Some((rgba, w as u32, h as u32))
}

/// 归位解析（纯计算）：不重跑定位模式——鼠标/插入符锚点在编辑往返后
/// 已漂移，重算必然换位。defer_for_editor 停屏前已把当时的几何落盘，
/// 按「上次位置」读回并钳进工作区即原位重现（尺寸同源：上面的
/// resolve_physical_size 读的也是这份落盘几何）。读不到记忆时兜底贴
/// 光标，不把窗口留在屏外停屏位
pub(super) fn resolve_parked_position(
    app: &App,
    physical_size: slint::PhysicalSize,
) -> Option<ScreenPoint> {
    let width = physical_size.width.max(1) as i32;
    let height = physical_size.height.max(1) as i32;
    floatpaste_core::services::picker_position_service::resolve_from_last_position(
        &app.core().repository,
        width,
        height,
    )
    .ok()
    .flatten()
    .or_else(|| resolve_near_cursor(width, height))
}
