//! Shell 表面（开始菜单/搜索面板）的识别与几何。
//!
//! 开始菜单位于桌面 z-order 带之上，速贴的 WS_EX_TOPMOST 压不过它：
//! 开始菜单开着时落位进它的矩形必被整块盖住。定位服务据此把速贴改放
//! 开始菜单旁边（同屏共存，勿关用户正开着的菜单）；唤起装配亦跳过把
//! shell 窗口记为回贴目标——shell 窗口当插入符锚点与回贴目标都无意义。
//!
//! Windows 11 上普通开始菜单打开时，前台其实是 `SearchHost.exe` 的
//! 「搜索」CoreWindow，而实际可见的开始菜单卡片承载在同显示器上可见且
//! 未被 DWM 遮罩（`DWMWA_CLOAKED == 0`）的 `StartMenuExperienceHost.exe`
//! 全工作区 `CoreWindow` 中；切入搜索状态后，`StartMenuExperienceHost`
//! 被 DWM 遮罩隐藏，仅 `SearchHost` 保持可见。当旧版或窄版开始菜单比
//! `SearchHost` 窗口更窄时，直接取 `SearchHost` 矩形会造成右侧留白过大；
//! 因此普通态优先通过 UIA 读取 `StartMenuExperienceHost` 同进程可见面板
//! 外包框，搜索态或取不到时再使用 `SearchHost` 窗口矩形，见
//! [`foreground_start_menu_rect`]。

use std::ffi::c_void;
use std::mem::size_of;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::Accessibility::IUIAutomationElement;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
};

use super::active_app::ActiveAppResolver;
use super::picker_position::ScreenRect;

const START_MENU_EXPERIENCE_HOST: &str = "startmenuexperiencehost.exe";
const SEARCH_HOST: &str = "searchhost.exe";

/// 开始菜单/搜索面板宿主进程（小写比对）
const START_MENU_HOST_PROCESSES: [&str; 2] = [START_MENU_EXPERIENCE_HOST, SEARCH_HOST];

/// 宿主矩形与显示器工作区两维重叠都达到该百分比即判全屏宿主（Win10 的
/// 开始菜单与 SearchHost 搜索面板矩形就是面板本体，不走 UIA）
const FULL_SCREEN_HOST_PERCENT: i32 = 95;

/// UIA 找菜单面板的下钻深度上限：XAML 根面板在宿主元素下 1-2 层内
const UIA_FLYOUT_MAX_DEPTH: usize = 3;

/// 菜单面板的最小边长（物理像素）：真子矩形里排除装饰小件
const MIN_FLYOUT_EDGE_PX: i32 = 100;

/// 同层相邻兄弟合并允许的最大间隙（物理像素）：覆盖顶部搜索栏/主体/底部
/// 导航栏与相邻侧边伴侣面板，同时排除角落无关小控件
const ADJACENT_SIBLING_GAP_PX: i32 = 80;

fn is_start_menu_host_process(name: &str) -> bool {
    START_MENU_HOST_PROCESSES
        .iter()
        .any(|host| name.eq_ignore_ascii_case(host))
}

/// 前台是否为开始菜单（宿主进程的窗口只在开始菜单或搜索面板打开时到前台）
pub fn foreground_is_start_menu() -> bool {
    ActiveAppResolver::current_foreground_process_name()
        .is_some_and(|name| is_start_menu_host_process(&name))
}

/// 开始菜单可见区域的屏幕矩形（物理像素）。未打开或几何不可得返回 None。
///
/// Win11 普通开始菜单打开时前台是 `SearchHost.exe`，同时同显示器上还存在
/// 可见且未遮罩的 `StartMenuExperienceHost.exe` 承载开始菜单本体；此时优先
/// 解析 `StartMenuExperienceHost` 的面板矩形，避免把较宽的 `SearchHost` 窗口
/// 当作窄版开始菜单面板。切入搜索态后 `StartMenuExperienceHost` 被 DWM 遮罩，
/// 直接走 `SearchHost`。若优先宿主 UIA 解析失败，回退 `SearchHost` 矩形，
/// 避免退回可能被开始菜单盖住的光标位置。
pub fn foreground_start_menu_rect() -> Option<ScreenRect> {
    let fg_hwnd = unsafe { GetForegroundWindow() };
    if fg_hwnd.0.is_null() {
        return None;
    }
    let fg_process = ActiveAppResolver::process_name_for_window(fg_hwnd)?;
    if !is_start_menu_host_process(&fg_process) {
        return None;
    }

    if fg_process.eq_ignore_ascii_case(SEARCH_HOST) {
        if let Some(start_hwnd) = find_visible_start_menu_experience_window(fg_hwnd) {
            if let Some(rect) = resolve_host_panel_rect(start_hwnd) {
                return Some(rect);
            }
            tracing::debug!("普通开始菜单宿主面板几何不可得，回退 SearchHost 窗口矩形");
        }
    }

    resolve_host_panel_rect(fg_hwnd)
}

/// 解析单个宿主窗口对应的可见菜单面板矩形：非全屏宿主直接取窗口矩形，
/// 全屏工作区宿主走 UIA 树取可见面板外包框。
fn resolve_host_panel_rect(hwnd: HWND) -> Option<ScreenRect> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    let host = to_screen_rect(&rect);

    let full_screen = monitor_work_area(hwnd)
        .is_some_and(|work_area| covers_percent(&host, &work_area, FULL_SCREEN_HOST_PERCENT));
    if !full_screen {
        return Some(host);
    }

    let flyout = flyout_rect_via_uia(hwnd, &host);
    if flyout.is_none() {
        tracing::warn!("开始菜单宿主为全屏矩形，UIA 未取到可见菜单面板，退回配置定位模式");
    }
    flyout
}

/// 查找与 `reference_hwnd` 处于同一显示器、当前可见且未被 DWM 遮罩的
/// `StartMenuExperienceHost` `CoreWindow`。UWP 宿主窗需使用 `FindWindowExW`
/// 枚举顶层窗口，不能用 `EnumWindows`。
fn find_visible_start_menu_experience_window(reference_hwnd: HWND) -> Option<HWND> {
    let mut after: Option<HWND> = None;
    loop {
        let Ok(hwnd) = (unsafe {
            FindWindowExW(
                None,
                after,
                w!("Windows.UI.Core.CoreWindow"),
                PCWSTR::null(),
            )
        }) else {
            break;
        };
        if hwnd.0.is_null() {
            break;
        }
        after = Some(hwnd);

        if !unsafe { IsWindowVisible(hwnd) }.as_bool() || is_window_cloaked(hwnd) {
            continue;
        }
        if !same_monitor(hwnd, reference_hwnd) {
            continue;
        }
        if ActiveAppResolver::process_name_for_window(hwnd)
            .is_some_and(|name| name.eq_ignore_ascii_case(START_MENU_EXPERIENCE_HOST))
        {
            return Some(hwnd);
        }
    }
    None
}

fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    match unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            size_of::<u32>() as u32,
        )
    } {
        Ok(()) => cloaked != 0,
        // 无法确认未被遮罩时按遮罩处理，宁可走当前前台窗口也不误采隐藏宿主
        Err(_) => true,
    }
}

fn same_monitor(a: HWND, b: HWND) -> bool {
    let monitor_a = unsafe { MonitorFromWindow(a, MONITOR_DEFAULTTONEAREST) };
    let monitor_b = unsafe { MonitorFromWindow(b, MONITOR_DEFAULTTONEAREST) };
    if monitor_a.is_invalid() || monitor_b.is_invalid() {
        return true;
    }
    monitor_a == monitor_b
}

/// 全屏宿主下取可见菜单面板：广度优先走 UIA 控件视图，过滤跨进程嵌套窗口
/// （如嵌入在 StartMenuExperienceHost UIA 树中的 SearchHost CoreWindow）和
/// 离屏节点；首个出现合格主面板的层里，以面积最大块为锚点合并相邻同层
/// 可见兄弟（涵盖顶部搜索框、主列表与底部导航栏）。
fn flyout_rect_via_uia(host_hwnd: HWND, host: &ScreenRect) -> Option<ScreenRect> {
    let mut host_pid = 0u32;
    unsafe { GetWindowThreadProcessId(host_hwnd, Some(&mut host_pid)) };

    let client = super::uia_caret::uia_client().ok()?;
    let host_element = unsafe { client.ElementFromHandle(host_hwnd) }.ok()?;
    let walker = unsafe { client.ControlViewWalker() }.ok()?;

    let mut frontier = vec![host_element];
    for _ in 0..UIA_FLYOUT_MAX_DEPTH {
        let mut next_frontier: Vec<IUIAutomationElement> = Vec::new();
        let mut layer_rects: Vec<ScreenRect> = Vec::new();

        for element in &frontier {
            let mut child = unsafe { walker.GetFirstChildElement(element) };
            while let Ok(current) = child {
                child = unsafe { walker.GetNextSiblingElement(&current) };

                // 跳过跨进程宿主（如 SearchHost CoreWindow），且不向其内部下钻
                let Ok(pid) = (unsafe { current.CurrentProcessId() }) else {
                    continue;
                };
                if host_pid != 0 && pid as u32 != host_pid {
                    continue;
                }
                if unsafe { current.CurrentIsOffscreen() }.is_ok_and(|off| off.as_bool()) {
                    continue;
                }
                let Ok(raw_rect) = (unsafe { current.CurrentBoundingRectangle() }) else {
                    continue;
                };
                let rect = to_screen_rect(&raw_rect);
                if rect.width() <= 0 || rect.height() <= 0 {
                    continue;
                }

                if !covers_percent(&rect, host, FULL_SCREEN_HOST_PERCENT) {
                    layer_rects.push(rect);
                }
                next_frontier.push(current);
            }
        }

        if let Some(rect) = combine_flyout_layer_rects(&layer_rects, host) {
            tracing::debug!(
                "UIA 取到开始菜单面板 ({},{})-({},{})",
                rect.left,
                rect.top,
                rect.right,
                rect.bottom
            );
            return Some(rect);
        }
        if next_frontier.is_empty() {
            break;
        }
        frontier = next_frontier;
    }
    None
}

/// 在同一层的候选矩形中定位面积最大的真子矩形作为主面板，并迭代合并与其
/// 正交相邻（至少一轴有正投影重叠且另一轴间距 ≤ [`ADJACENT_SIBLING_GAP_PX`]）
/// 的可见兄弟矩形；若合并结果覆盖宿主达到全屏阈值则拒绝该次合并，避免误吞背景容器。
fn combine_flyout_layer_rects(rects: &[ScreenRect], host: &ScreenRect) -> Option<ScreenRect> {
    let mut combined = rects
        .iter()
        .filter_map(|rect| proper_subrect(rect, host))
        .max_by_key(|rect| i64::from(rect.width()) * i64::from(rect.height()))?;

    loop {
        let mut changed = false;
        for &rect in rects {
            if !rects_adjacent(&combined, &rect, ADJACENT_SIBLING_GAP_PX) {
                continue;
            }
            let merged = union_rect(&combined, &rect);
            if merged != combined && proper_subrect(&merged, host).is_some() {
                combined = merged;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    Some(combined)
}

fn rects_adjacent(a: &ScreenRect, b: &ScreenRect, max_gap: i32) -> bool {
    let overlap_x = a.right.min(b.right) - a.left.max(b.left);
    let overlap_y = a.bottom.min(b.bottom) - a.top.max(b.top);
    let gap_x = (b.left - a.right).max(a.left - b.right).max(0);
    let gap_y = (b.top - a.bottom).max(a.top - b.bottom).max(0);
    (overlap_x > 0 && gap_y <= max_gap) || (overlap_y > 0 && gap_x <= max_gap)
}

fn union_rect(a: &ScreenRect, b: &ScreenRect) -> ScreenRect {
    ScreenRect {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

/// 菜单面板候选判定：非退化（边长 ≥ [`MIN_FLYOUT_EDGE_PX`]）且不同时在两维
/// 覆盖宿主达到 [`FULL_SCREEN_HOST_PERCENT`]% 以上（与 [`covers_percent`] 严格
/// 对偶）——全屏中间容器与装饰小件都不算，而单维较高但宽度未铺满的面板及
/// 相邻伴侣面板组合仍保留。不满足时返回 None，满足时原样返回该矩形
fn proper_subrect(rect: &ScreenRect, host: &ScreenRect) -> Option<ScreenRect> {
    (rect.width() >= MIN_FLYOUT_EDGE_PX
        && rect.height() >= MIN_FLYOUT_EDGE_PX
        && !covers_percent(rect, host, FULL_SCREEN_HOST_PERCENT))
    .then_some(*rect)
}

fn to_screen_rect(rect: &RECT) -> ScreenRect {
    ScreenRect {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

/// 窗口所在显示器的工作区矩形：开始菜单全屏宿主覆盖的是不含任务栏的工作区
/// （高 DPI 下任务栏占比可能超过 5%，按工作区判全屏才不会漏判）
fn monitor_work_area(hwnd: HWND) -> Option<ScreenRect> {
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if monitor.is_invalid() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &mut info as *mut MONITORINFO) }.as_bool() {
        return None;
    }
    Some(ScreenRect {
        left: info.rcWork.left,
        top: info.rcWork.top,
        right: info.rcWork.right,
        bottom: info.rcWork.bottom,
    })
}

/// rect 覆盖 reference 的比例是否两维都达到 percent%
fn covers_percent(rect: &ScreenRect, reference: &ScreenRect, percent: i32) -> bool {
    let covered = |a1: i32, a2: i32, b1: i32, b2: i32| {
        i64::from((a2.min(b2) - a1.max(b1)).max(0)) * 100
            >= i64::from(percent) * i64::from((b2 - b1).max(1))
    };
    covered(rect.left, rect.right, reference.left, reference.right)
        && covered(rect.top, rect.bottom, reference.top, reference.bottom)
}

#[cfg(test)]
mod tests {
    use super::{
        combine_flyout_layer_rects, covers_percent, is_start_menu_host_process, proper_subrect,
        MIN_FLYOUT_EDGE_PX,
    };
    use crate::platform::windows::picker_position::ScreenRect;

    const MONITOR: ScreenRect = ScreenRect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };

    const WORK_AREA_150: ScreenRect = ScreenRect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1008,
    };

    #[test]
    fn start_menu_host_process_matches_case_insensitively() {
        assert!(is_start_menu_host_process("StartMenuExperienceHost.exe"));
        assert!(is_start_menu_host_process("startmenuexperiencehost.exe"));
        assert!(is_start_menu_host_process("SearchHost.exe"));
        assert!(!is_start_menu_host_process("explorer.exe"));
        assert!(!is_start_menu_host_process("ApplicationFrameHost.exe"));
    }

    /// 全屏宿主判定：以工作区作参考时，整屏与全工作区（如 1080p @ 150% DPI）
    /// 都判真；Win10 式的半屏菜单本体矩形判假
    #[test]
    fn covers_percent_detects_full_work_area_and_full_screen_host() {
        let win10_menu = ScreenRect {
            left: 0,
            top: 0,
            right: 960,
            bottom: 1008,
        };

        assert!(covers_percent(&WORK_AREA_150, &WORK_AREA_150, 95));
        assert!(covers_percent(&MONITOR, &WORK_AREA_150, 95));
        assert!(!covers_percent(&win10_menu, &WORK_AREA_150, 95));
    }

    /// 菜单面板候选：Win11 居中菜单矩形算数；全屏中间容器（两维都 ≥95%）
    /// 与装饰小件（边长 <100px）都不算
    #[test]
    fn proper_subrect_accepts_pane_rejects_container_and_trinkets() {
        let pane = ScreenRect {
            left: 640,
            top: 300,
            right: 1280,
            bottom: 1030,
        };
        let trinket = ScreenRect {
            left: 0,
            top: 0,
            right: MIN_FLYOUT_EDGE_PX - 1,
            bottom: MIN_FLYOUT_EDGE_PX - 1,
        };

        assert_eq!(proper_subrect(&pane, &MONITOR), Some(pane));
        assert_eq!(proper_subrect(&MONITOR, &MONITOR), None);
        assert_eq!(proper_subrect(&trinket, &MONITOR), None);
    }

    /// 宽版 Win11 开始菜单第 1 层同进程兄弟（搜索栏 + 主体 + 导航栏）应合并为
    /// 完整面板外包框，顶边不被切到主体顶部
    #[test]
    fn combine_flyout_layer_rects_merges_start_menu_sections() {
        let host = ScreenRect {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1392,
        };
        let search_toggle = ScreenRect {
            left: 896,
            top: 531,
            right: 1664,
            bottom: 563,
        };
        let top_level_root = ScreenRect {
            left: 864,
            top: 579,
            right: 1696,
            bottom: 1315,
        };
        let nav_bar = ScreenRect {
            left: 916,
            top: 1327,
            right: 1644,
            bottom: 1367,
        };

        let combined =
            combine_flyout_layer_rects(&[search_toggle, top_level_root, nav_bar], &host).unwrap();
        assert_eq!(
            combined,
            ScreenRect {
                left: 864,
                top: 531,
                right: 1696,
                bottom: 1367,
            }
        );
    }

    /// 经典 640px 开始菜单合并三段节点，同时忽略屏幕角落的孤立小控件
    #[test]
    fn combine_flyout_layer_rects_ignores_distant_trinkets_for_classic_layout() {
        let host = ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1008,
        };
        let corner_trinket = ScreenRect {
            left: 0,
            top: 0,
            right: 24,
            bottom: 24,
        };
        let search_toggle = ScreenRect {
            left: 660,
            top: 300,
            right: 1260,
            bottom: 332,
        };
        let main_body = ScreenRect {
            left: 640,
            top: 348,
            right: 1280,
            bottom: 940,
        };
        let footer = ScreenRect {
            left: 660,
            top: 952,
            right: 1260,
            bottom: 992,
        };

        let combined =
            combine_flyout_layer_rects(&[corner_trinket, search_toggle, main_body, footer], &host)
                .unwrap();
        assert_eq!(
            combined,
            ScreenRect {
                left: 640,
                top: 300,
                right: 1280,
                bottom: 992,
            }
        );
    }

    /// 相邻侧边伴侣面板（如手机连接）并入外包框；只有小控件或会导致整块
    /// 达到全屏阈值的兄弟不纳入
    #[test]
    fn combine_flyout_layer_rects_includes_companion_and_guards_full_host() {
        let host = ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1008,
        };
        let main_body = ScreenRect {
            left: 640,
            top: 300,
            right: 1280,
            bottom: 990,
        };
        let companion = ScreenRect {
            left: 1292,
            top: 300,
            right: 1580,
            bottom: 990,
        };
        let giant_sibling = ScreenRect {
            left: 10,
            top: 10,
            right: 1910,
            bottom: 990,
        };

        let combined =
            combine_flyout_layer_rects(&[main_body, companion, giant_sibling], &host).unwrap();
        assert_eq!(
            combined,
            ScreenRect {
                left: 640,
                top: 300,
                right: 1580,
                bottom: 990,
            }
        );

        let only_trinket = ScreenRect {
            left: 100,
            top: 100,
            right: 140,
            bottom: 140,
        };
        assert_eq!(combine_flyout_layer_rects(&[only_trinket], &host), None);
    }

    /// 单维高度达到 95% 但宽度未铺满的合并外包框（主体 + 较高伴侣面板）应保留，
    /// 避免遗漏伴侣面板导致速贴落入其下方被遮挡
    #[test]
    fn combine_flyout_layer_rects_keeps_tall_union_when_width_is_not_full_screen() {
        let host = ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1008,
        };
        let body = ScreenRect {
            left: 480,
            top: 100,
            right: 1440,
            bottom: 996,
        };
        let companion = ScreenRect {
            left: 1452,
            top: 12,
            right: 1850,
            bottom: 940,
        };

        assert_eq!(
            combine_flyout_layer_rects(&[body, companion], &host),
            Some(ScreenRect {
                left: 480,
                top: 12,
                right: 1850,
                bottom: 996,
            })
        );
    }

    /// 左对齐开始菜单附近的对角孤立小控件（两轴均无投影重叠）不得误并入面板
    #[test]
    fn combine_flyout_layer_rects_excludes_diagonal_corner_trinket() {
        let host = ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1008,
        };
        let body = ScreenRect {
            left: 80,
            top: 80,
            right: 720,
            bottom: 940,
        };
        let corner_trinket = ScreenRect {
            left: 0,
            top: 0,
            right: 24,
            bottom: 24,
        };

        assert_eq!(
            combine_flyout_layer_rects(&[body, corner_trinket], &host),
            Some(body)
        );
    }
}
