//! Slint 窗口的 Win32 侧装配：HWND 提取、无边框置顶工具窗样式、
//! DWM 悬浮阴影与系统圆角。

use floatpaste_core::platform::windows::window_control;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::ComponentHandle;
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmFlush, DwmSetWindowAttribute, DWMSBT_MAINWINDOW,
    DWMSBT_TRANSIENTWINDOW, DWMWA_CLOAK, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND, DWM_SYSTEMBACKDROP_TYPE,
    DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, InvalidateRect, MonitorFromPoint, UpdateWindow, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, GetDpiForWindow, GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetWindowLongPtrW, GetWindowRect, IsZoomed, SetWindowLongPtrW, ShowWindow,
    GWL_EXSTYLE, GWL_STYLE, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTLEFT, HTRIGHT, HTTOP,
    HTTOPLEFT, HTTOPRIGHT, SIZE_RESTORED, SM_CXSIZEFRAME, SM_CYSIZEFRAME, SW_HIDE,
    SW_SHOWNOACTIVATE, WM_ACTIVATE, WM_NCHITTEST, WM_SHOWWINDOW, WM_SIZE, WM_WINDOWPOSCHANGED,
    WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_SYSMENU,
};

/// 取 Slint 窗口的原始 HWND（窗口创建后可用）
pub fn window_hwnd<W: ComponentHandle>(window: &W) -> Option<isize> {
    let handle = window.window().window_handle();
    match handle.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as isize),
        _ => None,
    }
}

/// 将客户区标记为需要 Win32 绘制并触发 WM_PAINT。winit 在同步窗口
/// 消息中可以只排入 RedrawRequested，不能以本函数返回确认完成呈现。
pub fn warm_surface(hwnd: isize) {
    let hwnd = HWND(hwnd as *mut _);
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
        let _ = UpdateWindow(hwnd);
    }
}

/// 标记整窗脏区再请求呈现，不改变窗口几何，也不借用快照渲染缓存。
pub fn force_full_repaint<W: ComponentHandle + 'static>(win: &W) {
    let weak = win.as_weak();
    // 先让 winit 消费 Resized 事件；否则脏区会被旧尺寸帧提前消费。
    slint::Timer::single_shot(std::time::Duration::from_millis(1), move || {
        let Some(win) = weak.upgrade() else {
            return;
        };

        let mut size = win.window().size();
        if let Some(client) = window_hwnd(&win).and_then(client_size) {
            // Win32 resize 已落地时，Slint 的 Resized 事件可能尚未消费。
            // 脏区必须覆盖真实客户区，不能只按旧布局尺寸标记。
            size.width = size.width.max(client.width);
            size.height = size.height.max(client.height);
        }
        mark_full_repaint(win.window(), size);
        win.window().request_redraw();
    });
}

/// Slint 的公共 request_redraw 只调度帧；这里使用 1.18 的内部脏区接口
/// 强制局部渲染器覆盖整窗。升级 Slint 时须复核呈现契约。
pub(crate) fn mark_full_repaint(window: &slint::Window, size: slint::PhysicalSize) {
    use slint::private_unstable_api::re_exports::{LogicalRect, WindowInner};

    let scale = window.scale_factor();
    let region =
        LogicalRect::from_size((size.width as f32 / scale, size.height as f32 / scale).into());
    WindowInner::from_pub(window)
        .window_adapter()
        .renderer()
        .mark_dirty_region(region.into());
}

pub(crate) fn client_size(hwnd: isize) -> Option<slint::PhysicalSize> {
    let mut rect = RECT::default();
    unsafe { GetClientRect(HWND(hwnd as *mut _), &mut rect) }.ok()?;
    Some(slint::PhysicalSize::new(
        (rect.right - rect.left).max(0) as u32,
        (rect.bottom - rect.top).max(0) as u32,
    ))
}

#[cfg(test)]
pub(crate) mod repaint_contract_tests {
    use super::*;
    use std::{cell::Cell, rc::Rc, time::Duration};

    pub(crate) fn run() {
        let win = crate::QuickPasteWindow::new().unwrap();
        let _ = crate::overlay::silent_assemble_parked(&win);
        let checked = Rc::new(Cell::new(false));
        let checked_cb = checked.clone();
        slint::Timer::single_shot(Duration::from_millis(100), move || {
            let hwnd = window_hwnd(&win).unwrap();
            let initial = physical_rect(hwnd).unwrap();
            assert_eq!(
                (initial.left, initial.top),
                (-32000, -32000),
                "静默装配须在首次 show 前设置停屏位置，包括延迟建窗路径"
            );
            let hwnd = crate::overlay::silent_assemble_parked(&win).unwrap();
            let bounds = move || {
                let r = physical_rect(hwnd).unwrap();
                (r.left, r.top, r.right, r.bottom)
            };
            let before = bounds();
            force_full_repaint(&win);
            assert_eq!(bounds(), before, "重绘准备不能临时改变窗口边界");
            slint::Timer::single_shot(Duration::from_millis(80), move || {
                let _keep_alive = win;
                assert_eq!(bounds(), before, "呈现后的窗口边界必须保持稳定");
                checked_cb.set(true);
                slint::quit_event_loop().unwrap();
            });
        });
        slint::run_event_loop_until_quit().unwrap();
        assert!(checked.get(), "必须执行实际窗口几何检查");
    }
}

/// 系统是否开启「透明效果」（设置 > 个性化 > 颜色）。注册表值缺失
/// 或读取失败（异常环境）按开启处理，不因检测问题阻断材质
pub fn system_transparency_enabled() -> bool {
    use windows::core::w;
    use windows::Win32::Foundation::WIN32_ERROR;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};

    let mut value: u32 = 1;
    let mut size = std::mem::size_of::<u32>() as u32;
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("EnableTransparency"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    if result != WIN32_ERROR(0) {
        return true;
    }
    value != 0
}

/// 给窗口挂 Win11 系统材质背景（Mica/Acrylic）：暗色联动 + SystemBackdrop
/// + extend frame 铺满客户区。系统关闭「透明效果」或系统不支持该属性
/// （Win10 / Win11 初版）时返回 false 静默跳过——窗口保持自身背景色，
/// 回退即默认态。
///
/// 合成机制（源码级验证）：挂 backdrop 后表面像素 alpha 参与合成，
/// 材质透过率 = 1 - 底色 alpha。UI 侧窗根铺 theme.rs `material_layer`
/// 单层（明暗同 0.70）；勿改用透明底直露（100% 材质——亮背景下深色
/// UI 对比全乱）。浅色 Acrylic 系统 tint 白雾重，浅色观感定位为轻雾
/// 磨砂。
///
/// DWM 属性挂在 HWND 上、不受 winit 样式重排影响。活性前提：窗口必须
/// 被真正激活过一次——从未激活的窗口（含建窗即 NOACTIVATE）挂属性恒
/// 降级为平色（裸 Win32 消融探针定案，2026-10-01）；激活后挂载，此后
/// 转 NOACTIVATE/TOOLWINDOW、剥 SYSMENU、停屏移位均保活。速贴不消费
/// 本管线（模糊底自绘烘焙，见 core::backdrop）。编辑/设置窗保持 Slint
/// 存活，在 Win32 重新显示后重挂。`transient=true` 用 Acrylic
/// （瞬态浮层），false 用 Mica（常驻内容窗）。extend frame 会覆盖
/// [`apply_dwm_shadow`] 的 1px 底边——backdrop 窗口由 DWM 按窗口轮廓
/// 投影与圆角，无需保留
pub fn apply_window_backdrop(hwnd: isize, transient: bool, prefers_dark: bool) -> bool {
    if !system_transparency_enabled() {
        return false;
    }
    let hwnd = HWND(hwnd as *mut _);
    let dark: u32 = u32::from(prefers_dark);
    let backdrop = if transient {
        DWMSBT_TRANSIENTWINDOW
    } else {
        DWMSBT_MAINWINDOW
    };
    unsafe {
        if DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_err()
        {
            return false;
        }
        if DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &backdrop as *const DWM_SYSTEMBACKDROP_TYPE as *const _,
            std::mem::size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32,
        )
        .is_err()
        {
            return false;
        }
        let margins = MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        };
        DwmExtendFrameIntoClientArea(hwnd, &margins).is_ok()
    }
}

pub fn monitor_dpi_at_point(x: i32, y: i32) -> Option<u32> {
    let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let (mut dpi_x, mut dpi_y) = (0, 0);
    unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.ok()?;
    Some(dpi_x.max(96))
}

/// 窗口物理 DPI（100%=96）
pub fn window_dpi(hwnd: isize) -> u32 {
    unsafe { GetDpiForWindow(HWND(hwnd as *mut _)) }.max(96)
}

pub fn clip_window(hwnd: isize, bounds: Option<(i32, i32, i32, i32)>) -> bool {
    use windows::Win32::Graphics::Gdi::{CreateRectRgn, DeleteObject, SetWindowRgn};
    unsafe {
        let region = bounds.map(|(x, y, r, b)| CreateRectRgn(x, y, r, b));
        if region.is_some_and(|r| r.0.is_null()) {
            return false;
        }
        if SetWindowRgn(HWND(hwnd as *mut _), region, true) != 0 {
            return true;
        }
        // 只有设置成功才由系统接管区域。
        if let Some(r) = region {
            let _ = DeleteObject(r.into());
        }
        false
    }
}

pub fn physical_rect(hwnd: isize) -> Option<RECT> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut rect).ok()? };
    Some(rect)
}

/// 客户区左上角的屏幕坐标（ClientToScreen 0,0）。带框窗口（编辑/设置）
/// 的窗口 rect 含标题栏与边框，而 Slint 的 absolute-position 相对客户区——
/// 以窗口 rect 为基准换算会偏移一个非客户区高度（tooltip 锚点错位的根因）
pub fn client_origin(hwnd: isize) -> Option<(i32, i32)> {
    let mut point = POINT::default();
    // ClientToScreen 返回 BOOL（成功非零）
    if unsafe { ClientToScreen(HWND(hwnd as *mut _), &mut point) }.as_bool() {
        Some((point.x, point.y))
    } else {
        None
    }
}

/// 无边框浮层样式：跳过任务栏（TOOLWINDOW）+ 可选不抢焦点（NOACTIVATE）。
/// winit 默认还挂 WS_EX_APPWINDOW——「窗口可见即强制给任务栏按钮」，
/// 与 TOOLWINDOW 相冲，必须显式清掉跳任务栏才生效。
/// 透明渲染由 Slint/winit 的 DWM 合成负责，不要手工加 WS_EX_LAYERED——
/// 未调 SetLayeredWindowAttributes 的分层窗口既不绘制也不命中鼠标
///
/// 速贴/tooltip 传 no_activate=true；搜索窗口需要接收键盘输入，
/// 传 false 保持可激活
pub fn apply_overlay_style(hwnd: isize, no_activate: bool) {
    let hwnd = HWND(hwnd as *mut _);
    unsafe {
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let mut next = ex_style & !(WS_EX_APPWINDOW.0 as isize) | WS_EX_TOOLWINDOW.0 as isize;
        if no_activate {
            next |= WS_EX_NOACTIVATE.0 as isize;
        }
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
    }
}

/// 内容窗（编辑/设置）的真实显隐：ShowWindow(SW_SHOWNOACTIVATE/SW_HIDE)。
/// 窗口扩展样式从创建起恒为普通 APPWINDOW、永不变动，任务栏按钮的生灭
/// 完全由真实可见性驱动——任务栏在窗口首次可见的瞬间按当时的扩展样式
/// 做「上/不上任务栏」分类，对常驻可见窗口事后翻 TOOLWINDOW 的分类修正
/// 不可靠（首开无按钮乃至永远无按钮的根源）。隐藏对 Slint 不可见：
/// Slint 端保持「已显示」，表面与缓冲存活，重现由 open 流程 warm 出完整
/// 帧。SW_SHOWNOACTIVATE：显示但不抢激活，激活由上屏序列的
/// force_foreground 在最终位置完成
pub fn set_window_visible(hwnd: isize, visible: bool) {
    let cmd = if visible { SW_SHOWNOACTIVATE } else { SW_HIDE };
    unsafe {
        let _ = ShowWindow(HWND(hwnd as *mut _), cmd);
    }
}

/// 暂时遮住内容窗，但保留 DWM 合成；用于在最终位置完成首帧后再显露。
/// 与 SW_HIDE 不同，cloak 不终止窗口的表面合成（Windows 8 起支持）。
pub fn set_window_cloaked(hwnd: isize, cloaked: bool) -> windows::core::Result<()> {
    let value = BOOL::from(cloaked);
    unsafe {
        DwmSetWindowAttribute(
            HWND(hwnd as *mut _),
            DWMWA_CLOAK,
            &value as *const BOOL as *const _,
            std::mem::size_of::<BOOL>() as u32,
        )
    }
}

/// 等刚提交的画面进入桌面合成：`DwmFlush` 阻塞到下一次 Present 才返回，
/// 实测 1–3 个刷新周期（60Hz 下 23–55ms）。GDI 提交的画面与遮罩变更经
/// 不同通道送达合成器：紧挨着解除遮罩时偶发遮罩先生效、画面晚一帧才合成，
/// 露出整窗空壳，所以解除遮罩前先等这一次。
///
/// 只能用在解除遮罩**之前**：解除遮罩之后每调用一次，编辑窗上屏就被再
/// 推迟一个合成帧（实机逐帧取证）。调用方在事件循环线程上等待；编辑窗口
/// 只由交互桌面的输入触发打开。返回值不参与流程判断
pub fn wait_for_composition() {
    unsafe { DwmFlush() }.ok();
}

/// 给无边框窗口挂系统悬浮阴影（原版 Tauri shadow(true) 的等效）：
/// DWM 非客户区渲染 + 1px 底部外框即可让合成器绘制标准投影。
pub fn apply_dwm_shadow(hwnd: isize) {
    let hwnd = HWND(hwnd as *mut _);
    let margins = MARGINS {
        cxLeftWidth: 0,
        cxRightWidth: 0,
        cyTopHeight: 0,
        cyBottomHeight: 1,
    };
    unsafe {
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
    }
}

/// 自绘投影窗口保留 DWM 非客户区渲染，但不扩展窗框、不请求系统圆角。
/// Win11 的系统圆角会连带生成大范围投影；仅取消 extend frame 不足以
/// 消除它。圆角与短影由客户区绘制，避免禁用非客户区引出的经典边框。
pub fn use_client_side_shadow(hwnd: isize) {
    let hwnd = HWND(hwnd as *mut _);
    let preference = DWMWCP_DONOTROUND;
    unsafe {
        let _ = DwmExtendFrameIntoClientArea(hwnd, &MARGINS::default());
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &preference as *const DWM_WINDOW_CORNER_PREFERENCE as *const _,
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
    }
}

/// 内容窗显式请求 Win11 系统圆角，轮廓与系统投影一致。
/// 无边框声明不保证原生窗口样式或 DWM 的默认圆角策略；Win10 无此属性，
/// 调用失败即无圆角。
pub fn apply_dwm_rounded_corners(hwnd: isize) {
    let hwnd = HWND(hwnd as *mut _);
    let preference = DWMWCP_ROUND;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &preference as *const DWM_WINDOW_CORNER_PREFERENCE as *const _,
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
    }
}

/* ───────────────── 最小化恢复的材质重挂 ───────────────── */

/// DWM 对最小化恢复的窗口偶发不重新应用 SystemBackdrop（实测：编辑窗
/// 最小化再恢复后整窗失去材质），需要显示流程重挂。这里用窗口
/// 子类拦截 WM_SIZE(SIZE_RESTORED)，交由注册的闭包在事件循环执行
static RESTORE_HOOK: std::sync::Mutex<Option<Box<dyn Fn(isize) + Send>>> =
    std::sync::Mutex::new(None);

const MATERIAL_RESTORE_SUBCLASS_ID: usize = 0x4D52_4D31; // 'MRM1'

/// 给内容窗安装「最小化恢复 → 重挂材质」子类。回调收到 hwnd，由调用方
/// 闭包决定如何重挂（需在事件循环线程做 Slint 属性写入）。
/// 约束：RESTORE_HOOK 是单槽，全部窗口必须共用同一个按 hwnd 路由的
/// 闭包——后装的覆盖前装，分窗口回调需先扩为 per-hwnd 槽
pub fn install_material_restore_subclass(hwnd: isize, on_restore: impl Fn(isize) + Send + 'static) {
    if RESTORE_HOOK
        .lock()
        .map(|mut slot| slot.replace(Box::new(on_restore)))
        .is_err()
    {
        return;
    }
    unsafe {
        let _ = SetWindowSubclass(
            HWND(hwnd as *mut _),
            Some(material_restore_subclass_proc),
            MATERIAL_RESTORE_SUBCLASS_ID,
            0,
        );
    }
}

unsafe extern "system" fn material_restore_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    _ref_data: usize,
) -> LRESULT {
    if msg == WM_SIZE && wparam.0 as u32 == SIZE_RESTORED {
        let hwnd_addr = hwnd.0 as isize;
        // 在子类线程直接调用：重挂 DWM 属性线程安全，Slint 属性写入
        // 由实现方经 invoke_from_event_loop 转投
        if let Ok(slot) = RESTORE_HOOK.lock() {
            if let Some(f) = slot.as_ref() {
                f(hwnd_addr);
            }
        }
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

/* ───────────────── 系统窗控按钮残影抑制 ───────────────── */

const CAPTION_STRIP_SUBCLASS_ID: usize = 0x4D52_4D32; // 'MRM2'

/// 自绘标题栏窗（编辑/设置/搜索）的「系统窗控按钮重影」抑制。
///
/// 这些窗口是 tao 无边框阴影窗：保留 WS_CAPTION/WS_THICKFRAME，且
/// winit 会在显示前后异步带回 WS_SYSMENU/最小化/最大化样式位。DWM
/// 据此在 backdrop 层按窗口创建时的度量绘制原生窗控按钮，透过半透明
/// 自绘标题栏显现为灰色重影（自绘按钮仿了原生 46px 间距，两套字形
/// 几乎重叠、错位数像素——用户看到的是「标题栏图标有重影」）。真
/// WS_POPUP 浮层（速贴/tooltip）无 CAPTION，DWM 不画按钮，无此问题。
///
/// 剥掉 SYSMENU/最小化/最大化样式位后 DWM 不再绘制按钮（无边框阴影
/// 与系统材质不依赖这些位）。winit 带回的时机不定，定时器补剥靠猜，
/// 这里装子类在显示/激活/几何消息上幂等补剥：样式位未置时零操作。
/// 自绘最小化/最大化按钮走 ShowWindow，不依赖这些样式位
pub fn install_caption_strip_subclass(hwnd: isize) {
    unsafe {
        let _ = SetWindowSubclass(
            HWND(hwnd as *mut _),
            Some(caption_strip_subclass_proc),
            CAPTION_STRIP_SUBCLASS_ID,
            0,
        );
    }
}

unsafe extern "system" fn caption_strip_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    _ref_data: usize,
) -> LRESULT {
    if matches!(
        msg,
        WM_SHOWWINDOW | WM_ACTIVATE | WM_SIZE | WM_WINDOWPOSCHANGED
    ) {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        if style & (WS_SYSMENU.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0) as isize != 0 {
            let _ = window_control::remove_window_system_menu(hwnd.0 as isize);
        }
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

/* ───────────────── 编辑窗口的原生拉伸边缘 ───────────────── */

const RESIZE_BORDER_SUBCLASS_ID: usize = 0x4D52_4D34;

/// 无边框窗口的客户区铺到外缘。补回原生拉伸命中，让 Windows 管理拖拽、
/// 光标和尺寸限制，且不把按下事件交给 Slint 的标题栏或正文。
pub fn install_resize_border(hwnd: isize) {
    let installed = unsafe {
        SetWindowSubclass(
            HWND(hwnd as *mut _),
            Some(resize_border_subclass_proc),
            RESIZE_BORDER_SUBCLASS_ID,
            0,
        )
    };
    if !installed.as_bool() {
        tracing::warn!(hwnd, "安装编辑窗口拉伸边缘失败");
    }
}

unsafe extern "system" fn resize_border_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    _ref_data: usize,
) -> LRESULT {
    if msg == WM_NCHITTEST && !IsZoomed(hwnd).as_bool() {
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_ok() {
            // 屏幕坐标为有符号的短整数，副屏可位于主屏左侧或上方。
            let x = lparam.0 as i16 as i32;
            let y = (lparam.0 >> 16) as i16 as i32;
            let dpi = GetDpiForWindow(hwnd);
            let border_x = GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi);
            let border_y = GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi);
            if x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom {
                let left = x < rect.left + border_x;
                let right = x >= rect.right - border_x;
                let top = y < rect.top + border_y;
                let bottom = y >= rect.bottom - border_y;
                let hit = match (left, right, top, bottom) {
                    (true, _, true, _) => HTTOPLEFT,
                    (_, true, true, _) => HTTOPRIGHT,
                    (true, _, _, true) => HTBOTTOMLEFT,
                    (_, true, _, true) => HTBOTTOMRIGHT,
                    (true, _, _, _) => HTLEFT,
                    (_, true, _, _) => HTRIGHT,
                    (_, _, true, _) => HTTOP,
                    (_, _, _, true) => HTBOTTOM,
                    _ => return DefSubclassProc(hwnd, msg, wparam, lparam),
                };
                return LRESULT(hit as isize);
            }
        }
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

/* ───────────────── 点击穿透浮层的样式守护 ───────────────── */

const CLICK_THROUGH_SUBCLASS_ID: usize = 0x4D52_4D33; // 'MRM3'

/// tooltip 等点击穿透浮层的穿透位守护。winit 显示后的异步样式重排时机
/// 不定（可能晚于 after_show 的 50ms 兜底），重排会剥掉 TRANSPARENT/
/// LAYERED 位——此后 tooltip 变成可点击窗口，盖在面板条目上吞掉点击
/// （悬停预览弹出后点铅笔无响应的根因）。与标题栏剥样式同一武器：子类
/// 在显示/几何消息上幂等补挂，穿透位齐备时零操作
pub fn install_click_through_subclass(hwnd: isize) {
    unsafe {
        let _ = SetWindowSubclass(
            HWND(hwnd as *mut _),
            Some(click_through_subclass_proc),
            CLICK_THROUGH_SUBCLASS_ID,
            0,
        );
    }
}

unsafe extern "system" fn click_through_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    _ref_data: usize,
) -> LRESULT {
    if matches!(
        msg,
        WM_SHOWWINDOW | WM_ACTIVATE | WM_SIZE | WM_WINDOWPOSCHANGED
    ) {
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let required = (WS_EX_TRANSPARENT.0 | WS_EX_LAYERED.0 | WS_EX_NOACTIVATE.0) as isize;
        if ex_style & required != required {
            // 补挂含 SetLayeredWindowAttributes(alpha=255)：LAYERED 位
            // 加了但未设属性时窗口不渲染，两者必须同时到位
            let _ = window_control::set_window_click_through(hwnd.0 as isize);
        }
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}
