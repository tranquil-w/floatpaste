//! 筛选行水平自管滚动契约（docs/testing.md L2 层）：标签 chips 总宽
//! 超出窗口（780px）时滚轮可浏览全部标签、两端 clamp；未超宽不吞
//! 滚轮；滚动后 chips 点击仍可达（不被滚动宿主 TouchArea 拦截）；
//! chips 减少后偏移收口防右侧露白。滚轮走真实 PointerScrolled 路径。
//! 由 l2_headless_ui_contracts 单线程串行调用（独立挂 #[test] 会与其
//! 他 UI 测试抢 Slint 平台线程绑定）。

use super::*;

fn click_point(win: &SearchWindow, x: f32, y: f32) {
    let position = slint::LogicalPosition::new(x, y);
    win.window()
        .dispatch_event(slint::platform::WindowEvent::PointerPressed {
            position,
            button: slint::platform::PointerEventButton::Left,
        });
    win.window()
        .dispatch_event(slint::platform::WindowEvent::PointerReleased {
            position,
            button: slint::platform::PointerEventButton::Left,
        });
}

fn probe_hit_y_range(
    win: &SearchWindow,
    x: f32,
    y_start: i32,
    y_end: i32,
    hit_flag: &std::sync::atomic::AtomicI32,
) -> (i32, i32) {
    let mut range: Option<(i32, i32)> = None;
    for y in y_start..=y_end {
        hit_flag.store(-1, std::sync::atomic::Ordering::SeqCst);
        click_point(win, x, y as f32);
        if hit_flag.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            range = Some(match range {
                Some((min_y, _)) => (min_y, y),
                None => (y, y),
            });
        }
    }
    range.expect("预期坐标范围内应命中索引 0 的筛选 chip")
}

fn dispatch_wheel(win: &SearchWindow, delta_x: f32, delta_y: f32) {
    win.window()
        .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(400.0, 110.0), // 展开的筛选行（92..128px）
            delta_x,
            delta_y,
        });
}

fn pump_layout(win: &SearchWindow) {
    // 布局派生读数（min-width → max-content-x）须一次渲染 pass；
    // 未 show 的窗口不因泵循环而渲染，用 take_snapshot 强制布局
    // （快照段同款）。changed 收口回调由循环调度，再泵一轮消费
    let _ = win.window().take_snapshot().unwrap();
    let closer = thread::spawn(|| {
        thread::sleep(Duration::from_millis(200));
        if let Err(error) = slint::quit_event_loop() {
            eprintln!("quit_event_loop 失败: {error:?}");
        }
    });
    let _ = slint::run_event_loop_until_quit();
    closer.join().unwrap();
}

/// 单测试函数串行多段中的一段（见模块注释）
pub(crate) fn run() {
    let win = SearchWindow::new().expect("实例化搜索窗失败");
    win.window().set_size(slint::LogicalSize::new(780.0, 620.0));

    let filter_picked = Rc::new(std::sync::atomic::AtomicI32::new(-1));
    {
        let filter_picked = filter_picked.clone();
        win.on_filter_selected(move |kind| {
            filter_picked.store(kind, std::sync::atomic::Ordering::SeqCst);
        });
    }

    assert!(!win.get_advanced_filters_open());
    pump_layout(&win);
    let closed_row1_y = probe_hit_y_range(&win, 40.0, 50, 128, &filter_picked);

    win.set_advanced_filters_open(true);

    // ── 未超宽时不吞滚轮：chips 为空，滚轮不应产生任何偏移 ──
    pump_layout(&win);
    let open_row1_y = probe_hit_y_range(&win, 40.0, 50, 128, &filter_picked);
    assert_eq!(
        open_row1_y, closed_row1_y,
        "展开更多筛选后第一行筛选不应上下移动"
    );
    dispatch_wheel(&win, 0.0, -120.0);
    assert_eq!(
        win.get_filter_scroll_x(),
        0.0,
        "未超宽时筛选行应拒绝滚轮（不吞事件、不产生偏移）"
    );

    // ── 注入 30 个长标签：总宽必超 780px 视口 ──
    let chips: Vec<SearchTagChip> = (0..30)
        .map(|index| SearchTagChip {
            name: format!("标签名称测试{}", index).into(),
            active: false,
        })
        .collect();
    win.set_tag_chips(ModelRc::new(Rc::new(VecModel::from(chips))));
    pump_layout(&win);
    let max = win.get_filter_scroll_max();
    assert!(max > 300.0, "长标签总宽应远超视口（实际 max={max}）");

    // ── 鼠标垂直滚轮映射为水平浏览：一格即时滚动 120（无动画追赶）──
    dispatch_wheel(&win, 0.0, -120.0);
    assert_eq!(
        win.get_filter_scroll_x(),
        -120.0,
        "向下滚一格应向右浏览（content-x=-120），无迟滞"
    );

    // ── 触底 clamp 与回顶 clamp ──
    dispatch_wheel(&win, 0.0, -1_000_000.0);
    assert_eq!(
        win.get_filter_scroll_x(),
        -max,
        "超大滚动量应 clamp 到最右端"
    );
    dispatch_wheel(&win, 0.0, 1_000_000.0);
    assert_eq!(win.get_filter_scroll_x(), 0.0, "回滚应 clamp 到最左端");

    // ── 触摸板水平分量直连（delta_x 优先于 delta_y）──
    dispatch_wheel(&win, -80.0, 0.0);
    assert_eq!(
        win.get_filter_scroll_x(),
        -80.0,
        "触摸板向左扫应向右浏览（delta_x 直连）"
    );
    dispatch_wheel(&win, 200.0, 0.0);
    assert_eq!(
        win.get_filter_scroll_x(),
        0.0,
        "触摸板向右扫应回看左侧并 clamp 到 0"
    );

    // ── 滚轮往返后 chips 点击仍可达：点第一枚标签，
    // 回调不被滚动宿主 TouchArea 拦截 ──
    let picked = Rc::new(std::sync::atomic::AtomicI32::new(-1));
    {
        let picked = picked.clone();
        win.on_tag_toggled(move |kind| {
            picked.store(kind, std::sync::atomic::Ordering::SeqCst);
        });
    }
    click_point(&win, 40.0, 104.0); // 第一枚标签
    assert_eq!(
        picked.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "滚动后点击第一枚标签应触发 tag-toggled(0)，不被滚动宿主拦截"
    );
    picked.store(-1, std::sync::atomic::Ordering::SeqCst);
    win.window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Return.into(),
        });
    assert_eq!(
        picked.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "标签持有焦点时，Enter 应切换标签"
    );
    let row2_y = probe_hit_y_range(&win, 40.0, 50, 128, &picked);
    assert!(
        row2_y.0 > open_row1_y.1,
        "第二行筛选应严格位于第一行下方且不重叠（row1={open_row1_y:?}, row2={row2_y:?}）"
    );

    // ── chips 减少后偏移收口：滚到深处 → 换成少量短标签（总宽回落
    // 到视口内）→ changed 收口应把偏移钳回 0，防右侧露白 ──
    dispatch_wheel(&win, 0.0, -300.0);
    assert!(win.get_filter_scroll_x() < 0.0, "前置：已滚到深处");
    let few: Vec<SearchTagChip> = ["工作", "常用", "验收"]
        .iter()
        .map(|name| SearchTagChip {
            name: (*name).into(),
            active: false,
        })
        .collect();
    win.set_tag_chips(ModelRc::new(Rc::new(VecModel::from(few))));
    pump_layout(&win);
    assert_eq!(
        win.get_filter_scroll_max(),
        0.0,
        "少量短标签时总宽应回落到视口内（含固定 chips）"
    );
    assert_eq!(
        win.get_filter_scroll_x(),
        0.0,
        "max-content-x 收缩后偏移应收口回 0（防右侧露白）"
    );

    drop(win);
}
