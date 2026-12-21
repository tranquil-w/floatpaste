//! 应用图标的 Windows 原生加载（窗口标题栏/任务栏图标 + 托盘图标）。
//!
//! 按系统 DPI 的 SM_CXSMICON / SM_CXICON·3/4 档位从内嵌 ICO 资源
//! LoadImageW，让 Windows 从 ICO 组里挑最近条目，避免单一 RGBA
//! 位图被系统拉伸发糊。
//! 资源 ID=1（floatpaste-native.rc: `1 ICON "assets/icon.ico"`）。

use std::mem::size_of;
use std::sync::OnceLock;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDIBits,
    GetObjectW, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, GetIconInfo, GetSystemMetrics, LoadImageW, SendMessageW, SetClassLongPtrW,
    GCL_HICON, GCL_HICONSM, HICON, ICONINFO, IMAGE_ICON, LR_DEFAULTSIZE, SM_CXICON, SM_CXSMICON,
    SM_CYICON, SM_CYSMICON, WM_SETICON,
};

const ICON_RESOURCE_ID: u16 = 1;

/// 已加载的 (small, big) HICON（存 isize 以便放入静态缓存）。
/// HICON 被窗口引用期间必须保持有效，且各窗口可复用同一份，
/// 因此常驻缓存、从不销毁；句柄按系统 DPI 加载，系统缩放变更需重启应用刷新。
static CACHED_WINDOW_ICONS: OnceLock<(isize, isize)> = OnceLock::new();
/// 监听暂停态托盘小图标（从常态 small HICON 派生，常驻进程生命周期）
static CACHED_PAUSED_TRAY_ICON: OnceLock<Option<isize>> = OnceLock::new();

/// 给窗口设置小/大图标。除 WM_SETICON（0=标题栏小图标，1=任务栏大
/// 图标）外，还写入窗口类图标（GCL_HICON/HICONSM）：任务栏创建按钮时
/// 以带超时的跨线程查询向窗口线程取图标，开窗序列（材质/暖帧/移动/
/// 抢前台）正占用窗口线程时查询超时落空且不重试——首开任务栏无图标
/// 即此因；类图标是纯内存读取、不经过窗口线程，作为查询链 fallback
/// 对忙窗免疫。winit 各窗口共用一个窗口类，此处一并覆盖浮层窗口，
/// 无副作用（浮层常驻 TOOLWINDOW，不上任务栏）。
/// 加载失败静默跳过（保持系统默认图标）。
pub fn apply_window_icon(hwnd: isize) {
    let Some((small, big)) = load_window_icons() else {
        return;
    };
    let hwnd = HWND(hwnd as *mut _);
    unsafe {
        SendMessageW(hwnd, WM_SETICON, Some(WPARAM(0)), Some(LPARAM(small)));
        SendMessageW(hwnd, WM_SETICON, Some(WPARAM(1)), Some(LPARAM(big)));
        SetClassLongPtrW(hwnd, GCL_HICON, big);
        SetClassLongPtrW(hwnd, GCL_HICONSM, small);
    }
}

/// 托盘图标：按小图标档位加载的 HICON；paused=true 时叠加右下角暂停角标，
/// 派生失败自动回退常态图标。None=加载失败（调用方跳过图标）。
pub fn tray_icon_hicon(paused: bool) -> Option<isize> {
    let small = load_window_icons().map(|(small, _)| small)?;
    if !paused {
        return Some(small);
    }
    *CACHED_PAUSED_TRAY_ICON.get_or_init(|| create_paused_hicon(small).or(Some(small)))
}

/// 在 BGRA 32 位像素图上绘制暂停态叠加效果：原图轻量降饱和变暗，并在
/// 右下角绘制带深色描边的琥珀色暂停角标与白色双竖杠。
pub(crate) fn apply_paused_badge_bgra(pixels: &mut [u8], width: usize, height: usize) {
    if width == 0 || height == 0 || pixels.len() < width * height * 4 {
        return;
    }
    // 1) 原图弱化以突出「暂停中」语义，同时保持应用轮廓可辨。
    for px in pixels.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a == 0 {
            continue;
        }
        let b = px[0] as f32;
        let g = px[1] as f32;
        let r = px[2] as f32;
        let luma = 0.299 * r + 0.587 * g + 0.114 * b;
        let mute = |channel: f32| -> u8 {
            ((channel * 0.55 + luma * 0.45) * 0.85)
                .round()
                .clamp(0.0, a as f32) as u8
        };
        px[0] = mute(b);
        px[1] = mute(g);
        px[2] = mute(r);
    }

    // 2) 右下角暂停角标（实心琥珀底 + 1px 暗边框 + 白色双竖杠）。
    let min_side = width.min(height);
    let badge = (min_side * 5 / 9).max(8).min(min_side);
    let bx0 = width - badge;
    let by0 = height - badge;
    let bar_w = (badge / 5).max(1);
    let gap = (badge / 6).max(1);
    let bars_total_w = bar_w * 2 + gap;
    let bar_x0 = bx0 + (badge - bars_total_w) / 2;
    let bar_x1 = bar_x0 + bar_w + gap;
    let bar_h = (badge * 5 / 9).max(4);
    let bar_y0 = by0 + (badge - bar_h) / 2;
    let bar_y1 = bar_y0 + bar_h;

    for y in by0..height {
        for x in bx0..width {
            let rx = x - bx0;
            let ry = y - by0;
            // 切掉四角 1px 形成圆角方标
            let corner = (rx == 0 || rx + 1 == badge) && (ry == 0 || ry + 1 == badge);
            if corner {
                continue;
            }
            let border = rx == 0 || rx + 1 == badge || ry == 0 || ry + 1 == badge;
            let in_bar = (x >= bar_x0 && x < bar_x0 + bar_w || x >= bar_x1 && x < bar_x1 + bar_w)
                && y >= bar_y0
                && y < bar_y1;
            let idx = (y * width + x) * 4;
            if in_bar {
                pixels[idx] = 0xFF;
                pixels[idx + 1] = 0xFF;
                pixels[idx + 2] = 0xFF;
                pixels[idx + 3] = 0xFF;
            } else if border {
                pixels[idx] = 0x24;
                pixels[idx + 1] = 0x1F;
                pixels[idx + 2] = 0x1E;
                pixels[idx + 3] = 0xFF;
            } else {
                // 琥珀色 #F78126 (BGRA)
                pixels[idx] = 0x26;
                pixels[idx + 1] = 0x81;
                pixels[idx + 2] = 0xF7;
                pixels[idx + 3] = 0xFF;
            }
        }
    }
}

fn create_paused_hicon(base: isize) -> Option<isize> {
    unsafe {
        let mut info = ICONINFO::default();
        GetIconInfo(HICON(base as *mut _), &mut info).ok()?;
        let color_bmp = info.hbmColor;
        let mask_bmp = info.hbmMask;
        let result = (|| -> Option<isize> {
            if color_bmp.is_invalid() {
                return None;
            }
            let mut bmp = BITMAP::default();
            if GetObjectW(
                HGDIOBJ(color_bmp.0),
                size_of::<BITMAP>() as i32,
                Some((&mut bmp as *mut BITMAP).cast()),
            ) == 0
            {
                return None;
            }
            let width = bmp.bmWidth;
            let height = bmp.bmHeight.abs();
            if width <= 0 || height <= 0 {
                return None;
            }
            let hdc = CreateCompatibleDC(None);
            if hdc.is_invalid() {
                return None;
            }
            let dib_result = (|| -> Option<isize> {
                let mut bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width,
                        biHeight: -height,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let byte_len = (width as usize) * (height as usize) * 4;
                let mut pixels = vec![0u8; byte_len];
                if GetDIBits(
                    hdc,
                    color_bmp,
                    0,
                    height as u32,
                    Some(pixels.as_mut_ptr().cast()),
                    &mut bmi,
                    DIB_RGB_COLORS,
                ) == 0
                {
                    return None;
                }
                apply_paused_badge_bgra(&mut pixels, width as usize, height as usize);

                let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
                let new_color: HBITMAP =
                    CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
                if new_color.is_invalid() || bits.is_null() {
                    if !new_color.is_invalid() {
                        let _ = DeleteObject(HGDIOBJ(new_color.0));
                    }
                    return None;
                }
                std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u8>(), byte_len);

                let new_mask = CreateBitmap(width, height, 1, 1, None);
                if new_mask.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(new_color.0));
                    return None;
                }
                let icon_info = ICONINFO {
                    fIcon: true.into(),
                    xHotspot: 0,
                    yHotspot: 0,
                    hbmMask: new_mask,
                    hbmColor: new_color,
                };
                let hicon = CreateIconIndirect(&icon_info);
                let _ = DeleteObject(HGDIOBJ(new_color.0));
                let _ = DeleteObject(HGDIOBJ(new_mask.0));
                hicon.ok().map(|icon| icon.0 as isize)
            })();
            let _ = DeleteDC(hdc);
            dib_result
        })();
        if !color_bmp.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        }
        if !mask_bmp.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
        }
        result
    }
}

fn load_window_icons() -> Option<(isize, isize)> {
    if let Some(icons) = CACHED_WINDOW_ICONS.get() {
        return Some(*icons);
    }

    let icons = unsafe {
        let module = GetModuleHandleW(PCWSTR::null()).ok()?;
        let instance = HINSTANCE(module.0);
        let load = |width: i32, height: i32| -> Option<isize> {
            let handle = LoadImageW(
                Some(instance),
                PCWSTR(ICON_RESOURCE_ID as usize as _),
                IMAGE_ICON,
                width,
                height,
                LR_DEFAULTSIZE,
            )
            .ok()?;
            Some(HICON(handle.0).0 as isize)
        };
        let small = load(GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON))?;
        // 任务栏以 SM_CXICON 的 3/4（100% 缩放下 24px）绘制按钮图标，按该尺寸
        // 取档可 1:1 命中 ICO 中 24/30/36px 档位，避免 shell 二次缩放糊掉细线条
        let big = load(
            GetSystemMetrics(SM_CXICON) * 3 / 4,
            GetSystemMetrics(SM_CYICON) * 3 / 4,
        )?;
        (small, big)
    };

    if CACHED_WINDOW_ICONS.set(icons).is_err() {
        return CACHED_WINDOW_ICONS.get().copied();
    }
    Some(icons)
}

#[cfg(test)]
mod tests {
    use super::apply_paused_badge_bgra;

    #[test]
    fn paused_badge_draws_non_empty_bars_across_sizes() {
        for side in [16usize, 24, 32] {
            let mut pixels = vec![0x40u8; side * side * 4];
            apply_paused_badge_bgra(&mut pixels, side, side);
            let white_bars = pixels
                .chunks_exact(4)
                .filter(|px| px[0] == 0xFF && px[1] == 0xFF && px[2] == 0xFF && px[3] == 0xFF)
                .count();
            let amber_bg = pixels
                .chunks_exact(4)
                .filter(|px| px[0] == 0x26 && px[1] == 0x81 && px[2] == 0xF7 && px[3] == 0xFF)
                .count();
            assert!(white_bars >= 4, "size {side}: 白色暂停竖杠像素应充足");
            assert!(amber_bg >= 8, "size {side}: 琥珀色角标底像素应充足");
        }
        let mut short = vec![0u8; 8];
        apply_paused_badge_bgra(&mut short, 16, 16);
    }
}
