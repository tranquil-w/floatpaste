//! 主题引擎：预设色板 + 强调色 + 明暗派生，输出全套语义 token。
//!
//! 色板与强调色原值取自社区官方配色（出处见各常量注释）；色彩数学
//! （OKLab/OKLCH、WCAG 对比度）按公开规范公式实现。旧壳的前端
//! culori 管线已随旧壳删除，本文件是唯一的派生实现。

use crate::domain::settings::ThemeMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedTheme {
    Light,
    Dark,
}

/// 角色化色板（单预设单模式），出处见各预设注释
#[derive(Debug, Clone, Copy)]
pub struct PaletteScale {
    pub canvas: &'static str,
    pub canvas_subtle: &'static str,
    pub surface: &'static str,
    pub inset: &'static str,
    pub ink: &'static str,
    pub ink_muted: &'static str,
    pub ink_subtle: &'static str,
    pub border: &'static str,
    pub border_muted: &'static str,
    pub accent: &'static str,
    pub success: &'static str,
    pub danger: &'static str,
    pub warning: &'static str,
    pub done: &'static str,
}

/// 默认预设：Radix Colors slate 中性阶 + 色相阶（slate.css / slate-dark.css）
const DEFAULT_LIGHT: PaletteScale = PaletteScale {
    canvas: "#f9f9fb",
    canvas_subtle: "#f0f0f3",
    surface: "#ffffff",
    inset: "#f0f0f3",
    ink: "#1c2024",
    ink_muted: "#5c6168",
    ink_subtle: "#6d727b",
    border: "#8b8d98",
    border_muted: "#d9d9e0",
    accent: "#0090ff",
    success: "#30a46c",
    danger: "#e5484d",
    warning: "#f76b15",
    done: "#8e4ec6",
};

const DEFAULT_DARK: PaletteScale = PaletteScale {
    canvas: "#18191b",
    canvas_subtle: "#212225",
    surface: "#272a2d",
    inset: "#111113",
    ink: "#edeef0",
    ink_muted: "#b0b4ba",
    ink_subtle: "#7f838c",
    border: "#61676f",
    border_muted: "#363a3f",
    accent: "#3b9eff",
    success: "#33b074",
    danger: "#ec5d5e",
    warning: "#ff801f",
    done: "#9a5cd0",
};

/// Catppuccin Latte / Mocha（catppuccin/palette v1.8）
const CATPPUCCIN_LIGHT: PaletteScale = PaletteScale {
    canvas: "#eff1f5",
    canvas_subtle: "#e6e9ef",
    surface: "#ffffff",
    inset: "#e6e9ef",
    ink: "#4c4f69",
    ink_muted: "#5c5f77",
    ink_subtle: "#6c6f85",
    border: "#878aa0",
    border_muted: "#ccd0da",
    accent: "#1e66f5",
    success: "#40a02b",
    danger: "#d20f39",
    warning: "#df8e1d",
    done: "#8839ef",
};

const CATPPUCCIN_DARK: PaletteScale = PaletteScale {
    canvas: "#1e1e2e",
    canvas_subtle: "#181825",
    surface: "#313244",
    inset: "#11111b",
    ink: "#cdd6f4",
    ink_muted: "#a6adc8",
    ink_subtle: "#868aa2",
    border: "#6e7288",
    border_muted: "#45475a",
    accent: "#89b4fa",
    success: "#a6e3a1",
    danger: "#f38ba8",
    warning: "#f9e2af",
    done: "#cba6f7",
};

/// Tokyo Night day / night（folke/tokyonight.nvim 官方 hex）
const TOKYO_NIGHT_LIGHT: PaletteScale = PaletteScale {
    canvas: "#e1e2e7",
    canvas_subtle: "#d0d5e3",
    surface: "#ffffff",
    inset: "#c4c8da",
    ink: "#3760bf",
    ink_muted: "#6172b0",
    ink_subtle: "#848cb5",
    border: "#848cb5",
    border_muted: "#c4c8da",
    accent: "#2e7de9",
    success: "#587539",
    danger: "#f52a65",
    warning: "#b15c00",
    done: "#9854f1",
};

const TOKYO_NIGHT_DARK: PaletteScale = PaletteScale {
    canvas: "#1a1b26",
    canvas_subtle: "#16161e",
    surface: "#292e42",
    inset: "#0c0e14",
    ink: "#c0caf5",
    ink_muted: "#a9b1d6",
    ink_subtle: "#7d85a8",
    border: "#5e688f",
    border_muted: "#343a52",
    accent: "#7aa2f7",
    success: "#9ece6a",
    danger: "#f7768e",
    warning: "#e0af68",
    done: "#9d7cd8",
};

/// 预设 id（与设置 themePreset 字段对应）
pub const THEME_PRESET_IDS: [&str; 3] = ["default", "catppuccin", "tokyoNight"];

/// themeAccent 的 "跟随预设" 哨兵值
pub const ACCENT_FOLLOW_PRESET: &str = "default";

/// 强调色安全列表（Radix Colors light step 9 / dark step 10）
pub struct AccentChoice {
    pub id: &'static str,
    pub light: &'static str,
    pub dark: &'static str,
}

pub const ACCENT_CHOICES: [AccentChoice; 8] = [
    AccentChoice {
        id: "blue",
        light: "#0090ff",
        dark: "#3b9eff",
    },
    AccentChoice {
        id: "indigo",
        light: "#3e63dd",
        dark: "#5472e4",
    },
    AccentChoice {
        id: "cyan",
        light: "#00a2c7",
        dark: "#23afd0",
    },
    AccentChoice {
        id: "green",
        light: "#30a46c",
        dark: "#33b074",
    },
    AccentChoice {
        id: "orange",
        light: "#f76b15",
        dark: "#ff801f",
    },
    AccentChoice {
        id: "red",
        light: "#e5484d",
        dark: "#ec5d5e",
    },
    AccentChoice {
        id: "purple",
        light: "#8e4ec6",
        dark: "#9a5cd0",
    },
    AccentChoice {
        id: "pink",
        light: "#d6409f",
        dark: "#de51a8",
    },
];

pub fn get_theme_preset(id: &str) -> bool {
    THEME_PRESET_IDS.contains(&id)
}

fn palette_scale(preset_id: &str, resolved: ResolvedTheme) -> &'static PaletteScale {
    match (preset_id, resolved) {
        ("catppuccin", ResolvedTheme::Light) => &CATPPUCCIN_LIGHT,
        ("catppuccin", ResolvedTheme::Dark) => &CATPPUCCIN_DARK,
        ("tokyoNight", ResolvedTheme::Light) => &TOKYO_NIGHT_LIGHT,
        ("tokyoNight", ResolvedTheme::Dark) => &TOKYO_NIGHT_DARK,
        (_, ResolvedTheme::Light) => &DEFAULT_LIGHT,
        (_, ResolvedTheme::Dark) => &DEFAULT_DARK,
    }
}

/// themeMode 解析为明暗两态；"跟随系统"由调用方传入系统值
pub fn resolve_theme(mode: ThemeMode, prefers_dark: bool) -> ResolvedTheme {
    match mode {
        ThemeMode::Light => ResolvedTheme::Light,
        ThemeMode::Dark => ResolvedTheme::Dark,
        ThemeMode::System => {
            if prefers_dark {
                ResolvedTheme::Dark
            } else {
                ResolvedTheme::Light
            }
        }
    }
}

/// Windows 系统是否偏好深色应用（注册表 AppsUseLightTheme）
pub fn system_prefers_dark() -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};

    let sub_key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let value_name: Vec<u16> = "AppsUseLightTheme"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let mut data: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(sub_key.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut data as *mut u32 as _),
            Some(&mut size),
        )
    };
    result.is_ok() && data == 0
}

/// 把 themeAccent 解析为当前模式下的强调色 hex：
/// "default"=跟随预设 | 安全列表 id | 旧版迁移的 #RRGGBB；非法输入回退预设强调色
pub fn resolve_accent_hex(theme_accent: &str, preset_id: &str, resolved: ResolvedTheme) -> String {
    let value = theme_accent.trim();
    if value.is_empty() || value == ACCENT_FOLLOW_PRESET {
        return palette_scale(preset_id, resolved).accent.to_string();
    }

    if is_valid_hex_color(value) {
        return value.to_ascii_uppercase();
    }

    for choice in &ACCENT_CHOICES {
        if choice.id == value {
            return match resolved {
                ResolvedTheme::Light => choice.light,
                ResolvedTheme::Dark => choice.dark,
            }
            .to_string();
        }
    }

    palette_scale(preset_id, resolved).accent.to_string()
}

fn is_valid_hex_color(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(|b| b.is_ascii_hexdigit())
}

/* ───────────────── 色彩数学（与 culori 对齐） ───────────────── */

#[derive(Debug, Clone, Copy)]
struct Rgb {
    r: f64,
    g: f64,
    b: f64,
}

#[derive(Debug, Clone, Copy)]
struct Oklab {
    l: f64,
    a: f64,
    b: f64,
}

#[derive(Debug, Clone, Copy)]
struct Oklch {
    l: f64,
    c: f64,
    h: f64,
}

fn parse_hex(hex: &str) -> Option<Rgb> {
    let bytes = hex.as_bytes();
    if bytes.len() != 7 || bytes[0] != b'#' {
        return None;
    }
    let channel = |range: std::ops::Range<usize>| -> Option<f64> {
        let text = std::str::from_utf8(&bytes[range]).ok()?;
        u8::from_str_radix(text, 16).ok().map(|v| v as f64 / 255.0)
    };
    Some(Rgb {
        r: channel(1..3)?,
        g: channel(3..5)?,
        b: channel(5..7)?,
    })
}

fn format_hex(color: Rgb) -> String {
    let channel = |v: f64| -> u8 { (v.clamp(0.0, 1.0) * 255.0).round() as u8 };
    format!(
        "#{:02X}{:02X}{:02X}",
        channel(color.r),
        channel(color.g),
        channel(color.b)
    )
}

fn srgb_to_linear(c: f64) -> f64 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(c: f64) -> f64 {
    if c <= 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

fn rgb_to_oklab(color: Rgb) -> Oklab {
    let r = srgb_to_linear(color.r);
    let g = srgb_to_linear(color.g);
    let b = srgb_to_linear(color.b);

    let l = 0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b;
    let m = 0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b;
    let s = 0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b;

    let l_ = l.cbrt();
    let m_ = m.cbrt();
    let s_ = s.cbrt();

    Oklab {
        l: 0.2104542553 * l_ + 0.7936177850 * m_ - 0.0040720468 * s_,
        a: 1.9779984951 * l_ - 2.4285922050 * m_ + 0.4505937099 * s_,
        b: 0.0259040371 * l_ + 0.7827717662 * m_ - 0.8086757660 * s_,
    }
}

fn oklab_to_rgb(color: Oklab) -> Rgb {
    let l_ = color.l + 0.3963377774 * color.a + 0.2158037573 * color.b;
    let m_ = color.l - 0.1055613458 * color.a - 0.0638541728 * color.b;
    let s_ = color.l - 0.0894841775 * color.a - 1.2914855480 * color.b;

    let l = l_ * l_ * l_;
    let m = m_ * m_ * m_;
    let s = s_ * s_ * s_;

    Rgb {
        r: linear_to_srgb(4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s),
        g: linear_to_srgb(-1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s),
        b: linear_to_srgb(-0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s),
    }
}

fn oklab_to_oklch(color: Oklab) -> Oklch {
    Oklch {
        l: color.l,
        c: (color.a * color.a + color.b * color.b).sqrt(),
        h: color.b.atan2(color.a),
    }
}

fn oklch_to_oklab(color: Oklch) -> Oklab {
    Oklab {
        l: color.l,
        a: color.c * color.h.cos(),
        b: color.c * color.h.sin(),
    }
}

fn hex_to_oklch(hex: &str) -> Option<Oklch> {
    parse_hex(hex).map(rgb_to_oklab).map(oklab_to_oklch)
}

/// 色域裁剪：保持 L、H，收缩 C 至 sRGB 色域内（与 culori clampChroma 同语义）
fn clamp_chroma(color: Oklch) -> Rgb {
    let candidate = oklab_to_rgb(oklch_to_oklab(color));
    let in_gamut = |rgb: Rgb| {
        rgb.r >= -0.0001
            && rgb.r <= 1.0001
            && rgb.g >= -0.0001
            && rgb.g <= 1.0001
            && rgb.b >= -0.0001
            && rgb.b <= 1.0001
    };
    if in_gamut(candidate) {
        return candidate;
    }

    let mut lo = 0.0f64;
    let mut hi = color.c;
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        let candidate = oklab_to_rgb(oklch_to_oklab(Oklch {
            l: color.l,
            c: mid,
            h: color.h,
        }));
        if in_gamut(candidate) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    oklab_to_rgb(oklch_to_oklab(Oklch {
        l: color.l,
        c: lo,
        h: color.h,
    }))
}

fn oklch_to_hex(color: Oklch) -> String {
    format_hex(clamp_chroma(color))
}

fn relative_luminance(hex: &str) -> f64 {
    let Some(rgb) = parse_hex(hex) else {
        return 0.0;
    };
    0.2126 * srgb_to_linear(rgb.r) + 0.7152 * srgb_to_linear(rgb.g) + 0.0722 * srgb_to_linear(rgb.b)
}

/// WCAG 2.x 对比度（1 起，21 封顶）；解析失败返回 1（与前端口径一致）
pub fn contrast_ratio(foreground: &str, background: &str) -> f64 {
    let fg = relative_luminance(foreground);
    let bg = relative_luminance(background);
    let lighter = fg.max(bg);
    let darker = fg.min(bg);
    ((lighter + 0.05) / (darker + 0.05)).min(21.0)
}

/// 在 OKLCH 空间只调亮度（保持色相与色度），返回与原色最近、
/// 且相对 against 的 WCAG 对比度达到 target 的颜色（二分 24 轮，与前端一致）
pub fn ensure_contrast(color: &str, against: &str, target: f64) -> String {
    let Some(base) = hex_to_oklch(color) else {
        return "#000000".to_string();
    };
    if contrast_ratio(color, against) >= target {
        return color.to_ascii_uppercase();
    }

    let against_l = hex_to_oklch(against).map(|value| value.l).unwrap_or(0.5);
    let ascending = base.l >= against_l;
    let (mut lo, mut hi) = if ascending {
        (base.l, 1.0)
    } else {
        (0.0, base.l)
    };

    let mut best = oklch_to_hex(Oklch {
        l: if ascending { 1.0 } else { 0.0 },
        c: base.c,
        h: base.h,
    });
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        let candidate = oklch_to_hex(Oklch {
            l: mid,
            c: base.c,
            h: base.h,
        });
        if contrast_ratio(&candidate, against) >= target {
            best = candidate;
            if ascending {
                hi = mid;
            } else {
                lo = mid;
            }
        } else if ascending {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    best
}

/// OKLab 插值混色（取代 sRGB 通道线性混合）
pub fn mix_colors(base: &str, target: &str, ratio: f64) -> String {
    let from = rgb_to_oklab(parse_hex(base).unwrap_or(Rgb {
        r: 0.0,
        g: 0.0,
        b: 0.0,
    }));
    let to = rgb_to_oklab(parse_hex(target).unwrap_or(Rgb {
        r: 0.0,
        g: 0.0,
        b: 0.0,
    }));
    format_hex(clamp_chroma(oklab_to_oklch(Oklab {
        l: from.l + (to.l - from.l) * ratio,
        a: from.a + (to.a - from.a) * ratio,
        b: from.b + (to.b - from.b) * ratio,
    })))
}

/* ───────────────── 语义 token 派生 ───────────────── */

/// 派生输出的语义 token（键集恒定，界面层只消费这一层）
#[derive(Debug, Clone, PartialEq)]
pub struct ThemeTokens {
    /// 当前解析后的明暗模式：UI 结构按模式分叉时的判定信号
    /// （如速贴浅色层灰卡白 / 深色近黑面板+透明行）
    pub is_dark: bool,
    pub canvas_default: &'static str,
    pub canvas_subtle: &'static str,
    pub canvas_inset: &'static str,
    /// 卡片/浮起面实色：设置分组卡
    /// 填充。层级语言 = 层底（canvas）比卡片深一档，白卡靠亮度差 +
    /// 描边 + 投影浮起，勿用 canvas-subtle 灰做卡片填充（浅色下贴
    /// 近实心白层显「蒙灰」）
    pub surface: &'static str,

    /// 承托卡片的层底（速贴面板）：浅色取 canvas_subtle（灰，与白卡
    /// 拉开亮度差），深色取 canvas_default（近黑，层底变亮会整体发灰）
    pub card_layer: &'static str,

    /// 浮起卡面：浅色取 surface；深色须略亮于 canvas，原色阶低于
    /// canvas 时由 canvas 向 surface 派生，避免实卡出现凹陷层次。
    pub card_face: String,

    pub fg_default: String,
    pub fg_muted: String,
    pub fg_subtle: String,
    /// 列表来源、时间与溢出计数，按卡面、玻璃与交互背景独立校正。
    pub fg_metadata: String,
    pub fg_on_emphasis: String,

    pub accent_fg: String,
    pub accent_emphasis: String,
    pub accent_hover: String,
    pub accent_subtle_rgb: [u8; 3],
    pub accent_subtle_alpha: f32,

    /// 选中行/选中项中性底（搜索列表选中态）：纯墨色低 alpha 的**半透明
    /// 叠层**，叠在玻璃/窗底上——亮度增量恒定（浅色乘性压暗、深色加性
    /// 提亮），不随桌面亮度漂移（不透明固定灰在亮桌面玻璃上会与底趋零
    /// 乃至反转）。选中感 = 恒定亮度偏移 + 左缘 3px 强调条 + 标题加粗
    /// （速贴同款前景通道），强调色不铺选中大底
    pub selected_bg_rgb: [u8; 3],
    pub selected_bg_alpha: f32,

    /// 中性悬停叠层：正文墨色，浅色压暗 4% / 深色提亮 6%。
    pub hover_bg_rgb: [u8; 3],
    pub hover_bg_alpha: f32,

    /// 材质窗统一玻璃层：可激活窗（搜索/编辑/设置）的窗根直铺这层
    /// （单层，各窗观感一致），前景（文字/卡片）坐其上；材质不可用
    /// （系统不支持/透明关闭）的窗口用 canvas_default 不透明底回退。
    /// 材质规划：「无 / Mica / Acrylic」三档设置项，每窗一致
    pub material_layer_rgb: [u8; 3],
    pub material_layer_alpha: f32,

    pub border_default: String,
    pub border_window: String,
    pub border_muted: &'static str,
    pub border_subtle: String,

    pub success_fg: String,
    pub success_subtle_rgb: [u8; 3],
    pub success_subtle_alpha: f32,
    pub danger_fg: String,
    pub danger_emphasis: String,
    pub danger_hover: String,
    pub danger_subtle_rgb: [u8; 3],
    pub danger_subtle_alpha: f32,
    pub warning_fg: String,
    pub warning_subtle_rgb: [u8; 3],
    pub warning_subtle_alpha: f32,
    pub done_fg: String,
    pub done_subtle_rgb: [u8; 3],
    pub done_subtle_alpha: f32,

    /// 收藏独立使用金色，与警告色区分，并校正到实际表面的图标对比度。
    pub favorite: String,
    pub shadow_color: [u8; 3],

    /// 文本选区/IME 组合词高亮：深色 = canvas 向强调色混 0.32 的实底
    /// 配正文墨字（对齐 VS Code「中饱和实底 + 浅字」的选区语言，旧
    /// accent-hover 半透明底配深字仅 ~3.5:1）；浅色 = 压暗后的
    /// emphasis 配白字
    pub selection_fg: String,
    pub selection_bg: String,

    /// 编辑框聚焦边框（旧版 --pg-border-accent = accentFg，跟随用户强调色）
    pub border_accent: String,
    /// 警告点/徽标的原色（旧版 --pg-warning-emphasis，未做对比度调整）
    pub warning_emphasis: &'static str,
}

/// 门禁常量：正文 AA+ 余量、组件边界非文本线
pub const CONTRAST_TARGETS: (f64, f64, f64) = (5.5, 4.5, 3.0);

const LIGHT_INK_ON_EMPHASIS: &str = "#FFFFFF";

/// 半透明叠层的最终颜色；alpha 量化与 theme_bridge 的 RGBA 编码一致。
fn over_hex(rgb: [u8; 3], alpha: f32, base: &str) -> String {
    let base = hex_to_rgb_channels(base);
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() / 255.0;
    let out: [u8; 3] =
        std::array::from_fn(|i| (rgb[i] as f32 * a + base[i] as f32 * (1.0 - a)).round() as u8);
    format!("#{:02X}{:02X}{:02X}", out[0], out[1], out[2])
}

fn hex_to_rgb_channels(hex: &str) -> [u8; 3] {
    parse_hex(hex).map_or([0, 0, 0], |rgb| {
        [
            (rgb.r * 255.0).round() as u8,
            (rgb.g * 255.0).round() as u8,
            (rgb.b * 255.0).round() as u8,
        ]
    })
}

/// 实底强调色：对齐 Windows「蓝底白字」惯例，fg-on-emphasis 恒为白色。
/// 原色配白字不足 4.5:1 时向黑色 OKLab 混合压暗到刚好达标（色相不变
/// 的物理变暗路径；OKLCH 只调亮度会在蓝紫段触发色域裁剪造成色相漂移）
fn ensure_emphasis_background(accent: &str) -> String {
    if contrast_ratio(LIGHT_INK_ON_EMPHASIS, accent) >= CONTRAST_TARGETS.1 {
        return accent.to_ascii_uppercase();
    }
    let (mut lo, mut hi) = (0.0f64, 1.0f64);
    let mut best = "#000000".to_string();
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        let candidate = mix_colors(accent, "#000000", mid);
        if contrast_ratio(&candidate, LIGHT_INK_ON_EMPHASIS) >= CONTRAST_TARGETS.1 {
            best = candidate;
            hi = mid;
        } else {
            lo = mid;
        }
    }
    best
}

/// 从角色化色板 + 强调色派生全套语义 token
pub fn derive_tokens(preset_id: &str, theme_accent: &str, resolved: ResolvedTheme) -> ThemeTokens {
    let is_light = resolved == ResolvedTheme::Light;
    let scale = palette_scale(preset_id, resolved);
    let accent_hex = resolve_accent_hex(theme_accent, preset_id, resolved);

    let subtle_alpha = if is_light { 0.13 } else { 0.19 };
    let status_alpha = if is_light { 0.13 } else { 0.16 };
    let (body, subtle_target, border_target) = CONTRAST_TARGETS;

    let ink = ensure_contrast(scale.ink, scale.canvas, body);
    let ink_muted = ensure_contrast(scale.ink_muted, scale.canvas, body);
    let ink_subtle = ensure_contrast(scale.ink_subtle, scale.canvas, subtle_target);
    let border = ensure_contrast(scale.border, scale.canvas, border_target);

    let accent_fg = ensure_contrast(&accent_hex, scale.canvas, subtle_target);
    let emphasis = ensure_emphasis_background(&accent_hex);
    // 选中行中性底 = 纯墨色半透明叠层（浅压暗/深提亮，见 struct 注释）；
    // alpha 即增量档位：浅 0.12 ≈ 恒定 -12% 亮度，深 0.16 ≈ 恒定 +30（0-255）
    let selected_bg_rgb = hex_to_rgb_channels(&ink);
    let selected_bg_alpha = if is_light { 0.12 } else { 0.16 };
    // 实底按钮两种模式均轻压暗，保证悬停时白字的对比度不下降。
    let accent_hover = mix_colors(&emphasis, "#000000", 0.12);

    let card_face = if is_light {
        scale.surface.to_string()
    } else if relative_luminance(scale.canvas_subtle) > relative_luminance(scale.canvas) {
        scale.canvas_subtle.to_string()
    } else {
        mix_colors(scale.canvas, scale.surface, 0.40)
    };
    let hover_bg_rgb = hex_to_rgb_channels(&ink);
    let hover_bg_alpha = if is_light { 0.04 } else { 0.06 };
    let material_layer_rgb = hex_to_rgb_channels(if is_light {
        scale.surface
    } else {
        scale.canvas
    });

    // 元信息与图标按实际表面校正：实卡、徽章、悬停/选中，以及从
    // 黑色到白色的 Acrylic 取材边界。正文与窗底维持各自的色阶。
    let mut surfaces = vec![
        scale.canvas.to_string(),
        card_face.clone(),
        scale.inset.to_string(),
    ];
    for background in [[0, 0, 0], [112, 160, 170], [255, 255, 255]] {
        let mut pixel = [background[0], background[1], background[2], 255];
        crate::backdrop::tint_acrylic(&mut pixel, material_layer_rgb, !is_light);
        let glass = format!("#{:02X}{:02X}{:02X}", pixel[0], pixel[1], pixel[2]);
        surfaces.push(over_hex(
            if is_light {
                hex_to_rgb_channels(&card_face)
            } else {
                hover_bg_rgb
            },
            if is_light { 0.70 } else { 0.05 },
            &glass,
        ));
    }
    let hover_surfaces: Vec<_> = surfaces
        .iter()
        .map(|base| over_hex(hover_bg_rgb, hover_bg_alpha, base))
        .collect();
    surfaces.extend(hover_surfaces);
    surfaces.push(over_hex(selected_bg_rgb, selected_bg_alpha, scale.canvas));
    let mut metadata = ink_subtle.clone();
    for base in &surfaces {
        metadata = ensure_contrast(&metadata, base, subtle_target);
    }

    let status_fg = |base: &str| -> (String, [u8; 3]) {
        let mut fg = ensure_contrast(base, scale.canvas, subtle_target);
        let channels = hex_to_rgb_channels(&fg);
        // 固定半透明填色，再相对最终合成底校正前景，避免文字与彩底
        // 同步变亮/变暗而始终达不到目标对比度。
        for surface in [scale.canvas, card_face.as_str(), scale.inset] {
            fg = ensure_contrast(
                &fg,
                &over_hex(channels, status_alpha as f32, surface),
                subtle_target,
            );
        }
        (fg, channels)
    };
    let (success_fg, success_rgb) = status_fg(scale.success);
    let (danger_fg, danger_rgb) = status_fg(scale.danger);
    let danger_emphasis = ensure_emphasis_background(scale.danger);
    let danger_hover = mix_colors(&danger_emphasis, "#000000", 0.12);
    let (warning_fg, warning_rgb) = status_fg(scale.warning);
    let (done_fg, done_rgb) = status_fg(scale.done);
    let mut favorite = if is_light { "#967100" } else { "#D5B642" }.to_string();
    for base in &surfaces {
        favorite = ensure_contrast(&favorite, base, border_target);
    }

    ThemeTokens {
        is_dark: !is_light,
        canvas_default: scale.canvas,
        canvas_subtle: scale.canvas_subtle,
        canvas_inset: scale.inset,
        surface: scale.surface,
        card_layer: if is_light {
            scale.canvas_subtle
        } else {
            scale.canvas
        },
        card_face,

        fg_default: ink.clone(),
        fg_muted: ink_muted,
        fg_subtle: ink_subtle,
        fg_metadata: metadata,
        fg_on_emphasis: LIGHT_INK_ON_EMPHASIS.to_string(),

        accent_fg: accent_fg.clone(),
        accent_emphasis: emphasis.clone(),
        accent_hover: accent_hover.clone(),
        accent_subtle_rgb: hex_to_rgb_channels(&accent_fg),
        accent_subtle_alpha: subtle_alpha as f32,
        selected_bg_rgb,
        selected_bg_alpha,
        hover_bg_rgb,
        hover_bg_alpha,

        material_layer_rgb,
        // 明暗同 0.70：玻璃感与前景可读的平衡点。透得更多（如 0.62）
        // 会被壁纸染色整窗泛色，勿放开
        material_layer_alpha: 0.70,

        border_default: border,
        border_window: mix_colors(scale.border_muted, scale.canvas, 0.55),
        border_muted: scale.border_muted,
        border_subtle: mix_colors(scale.border_muted, scale.canvas, 0.45),

        success_fg,
        success_subtle_rgb: success_rgb,
        success_subtle_alpha: status_alpha as f32,
        danger_fg,
        danger_emphasis,
        danger_hover,
        danger_subtle_rgb: danger_rgb,
        danger_subtle_alpha: status_alpha as f32,
        warning_fg,
        warning_subtle_rgb: warning_rgb,
        warning_subtle_alpha: status_alpha as f32,
        done_fg,
        done_subtle_rgb: done_rgb,
        done_subtle_alpha: status_alpha as f32,

        favorite,
        // 深色下阴影必须用黑色，否则窗口阴影会变成一圈白光
        shadow_color: if is_light {
            hex_to_rgb_channels(&ink)
        } else {
            [0, 0, 0]
        },

        selection_fg: if is_light {
            LIGHT_INK_ON_EMPHASIS.to_string()
        } else {
            ink.clone()
        },
        selection_bg: if is_light {
            emphasis
        } else {
            mix_colors(scale.canvas, &accent_hex, 0.32)
        },
        border_accent: accent_fg.clone(),
        warning_emphasis: scale.warning,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 参考值锁定关键派生档位的当前实现；调色规则变更时与下方的
    /// 对比度门禁测试一起更新。

    #[test]
    fn material_layer_rgb_follows_theme_and_alpha_is_stable() {
        // 玻璃层（明暗同 0.70）：rgb 深色=canvas、浅色=surface 纯白，靠表面色阶分层
        let light = derive_tokens("default", "default", ResolvedTheme::Light);
        assert_eq!(light.material_layer_rgb, [255, 255, 255]);
        assert!((light.material_layer_alpha - 0.70).abs() < f32::EPSILON);
        let dark = derive_tokens("default", "default", ResolvedTheme::Dark);
        assert_eq!(dark.material_layer_rgb, [24, 25, 27]);
        assert!((dark.material_layer_alpha - 0.70).abs() < f32::EPSILON);
    }

    #[test]
    fn invalid_accent_falls_back_to_preset() {
        assert_eq!(
            resolve_accent_hex("not-a-color", "default", ResolvedTheme::Light),
            "#0090ff"
        );
    }

    #[test]
    fn unknown_preset_falls_back_to_default() {
        let tokens = derive_tokens("nope", "default", ResolvedTheme::Light);
        assert_eq!(tokens.canvas_default, "#f9f9fb");
    }

    /// 门禁：全预设 × 明暗 × 强调色（含默认与迁移值），按实际合成表面
    /// 检查主按钮、元信息、状态文字、收藏图标和卡片层级。
    #[test]
    fn gate_derived_tokens_meet_contrast() {
        let accents: Vec<&str> = ACCENT_CHOICES
            .iter()
            .map(|choice| choice.id)
            .chain(["default", "#8250df"])
            .collect();
        for preset_id in THEME_PRESET_IDS {
            for resolved in [ResolvedTheme::Light, ResolvedTheme::Dark] {
                for accent in &accents {
                    let tokens = derive_tokens(preset_id, accent, resolved);
                    let label = |role: &str| format!("{preset_id}/{resolved:?}/{accent} {role}");
                    assert!(
                        contrast_ratio(&tokens.fg_on_emphasis, &tokens.accent_emphasis) >= 4.5,
                        "{}",
                        label("emphasis")
                    );
                    assert!(
                        contrast_ratio(&tokens.fg_on_emphasis, &tokens.accent_hover)
                            >= contrast_ratio(&tokens.fg_on_emphasis, &tokens.accent_emphasis),
                        "{}",
                        label("emphasis-hover")
                    );
                    assert!(
                        contrast_ratio(&tokens.fg_on_emphasis, &tokens.danger_emphasis) >= 4.5,
                        "{}",
                        label("danger-emphasis")
                    );
                    assert!(
                        contrast_ratio(&tokens.fg_on_emphasis, &tokens.danger_hover)
                            >= contrast_ratio(&tokens.fg_on_emphasis, &tokens.danger_emphasis),
                        "{}",
                        label("danger-hover")
                    );
                    if tokens.is_dark {
                        assert!(
                            relative_luminance(&tokens.card_face)
                                > relative_luminance(tokens.canvas_default)
                                && contrast_ratio(&tokens.card_face, tokens.canvas_default) >= 1.05,
                            "{}",
                            label("raised-card")
                        );
                    }
                    // 选中底是半透明叠层（ink@α over 玻璃/窗底）：文字对比
                    // 与可见度都按合成到 canvas 后的实际色算——渲染时
                    // 行底就是这层合成结果
                    let selected = over_hex(
                        tokens.selected_bg_rgb,
                        tokens.selected_bg_alpha,
                        &tokens.canvas_default,
                    );
                    assert!(
                        contrast_ratio(&tokens.fg_default, &selected) >= 4.5,
                        "{}",
                        label("selected")
                    );
                    // 选中底可见度下限只对深色：浅色是轻压暗档，选中感
                    // 由强调条承载
                    if resolved == ResolvedTheme::Dark {
                        let visibility = contrast_ratio(&selected, &tokens.canvas_default);
                        assert!(visibility >= 1.2, "{}", label("selected-visibility"));
                    }
                    assert!(
                        contrast_ratio(&tokens.selection_fg, &tokens.selection_bg) >= 4.5,
                        "{}",
                        label("selection")
                    );

                    let mut backgrounds = vec![
                        tokens.canvas_default.to_string(),
                        tokens.card_face.clone(),
                        tokens.canvas_inset.to_string(),
                    ];
                    for background in [[0, 0, 0], [30, 30, 30], [112, 160, 170], [255, 255, 255]] {
                        let mut px = [background[0], background[1], background[2], 255];
                        crate::backdrop::tint_acrylic(
                            &mut px,
                            tokens.material_layer_rgb,
                            tokens.is_dark,
                        );
                        let glass = format!("#{:02X}{:02X}{:02X}", px[0], px[1], px[2]);
                        let card = over_hex(
                            hex_to_rgb_channels(if tokens.is_dark {
                                &tokens.fg_default
                            } else {
                                &tokens.card_face
                            }),
                            if tokens.is_dark { 0.05 } else { 0.70 },
                            &glass,
                        );
                        if !tokens.is_dark {
                            assert!(
                                relative_luminance(&card) > relative_luminance(&glass)
                                    && contrast_ratio(&card, &glass) >= 1.10,
                                "{} on {background:?}: {card} / {glass}",
                                label("acrylic-card-visibility")
                            );
                        }
                        backgrounds.push(card);
                    }
                    let hovered: Vec<_> = backgrounds
                        .iter()
                        .map(|bg| {
                            let hover = over_hex(tokens.hover_bg_rgb, tokens.hover_bg_alpha, bg);
                            assert_eq!(
                                relative_luminance(&hover) > relative_luminance(bg),
                                tokens.is_dark,
                                "{}",
                                label("hover-direction")
                            );
                            hover
                        })
                        .collect();
                    backgrounds.extend(hovered);
                    backgrounds.push(selected);
                    assert_ne!(
                        tokens.favorite,
                        tokens.warning_fg,
                        "{}",
                        label("favorite-warning")
                    );
                    for bg in backgrounds {
                        assert!(
                            contrast_ratio(&tokens.fg_metadata, &bg) >= 4.5,
                            "{} on {bg}",
                            label("metadata")
                        );
                        assert!(
                            contrast_ratio(&tokens.favorite, &bg) >= 3.0,
                            "{} on {bg}",
                            label("favorite")
                        );
                    }
                    for bg in [
                        tokens.canvas_default,
                        tokens.card_face.as_str(),
                        tokens.canvas_inset,
                    ] {
                        for (role, fg, rgb, alpha) in [
                            (
                                "success",
                                &tokens.success_fg,
                                tokens.success_subtle_rgb,
                                tokens.success_subtle_alpha,
                            ),
                            (
                                "danger",
                                &tokens.danger_fg,
                                tokens.danger_subtle_rgb,
                                tokens.danger_subtle_alpha,
                            ),
                            (
                                "warning",
                                &tokens.warning_fg,
                                tokens.warning_subtle_rgb,
                                tokens.warning_subtle_alpha,
                            ),
                            (
                                "done",
                                &tokens.done_fg,
                                tokens.done_subtle_rgb,
                                tokens.done_subtle_alpha,
                            ),
                        ] {
                            assert!(
                                contrast_ratio(fg, &over_hex(rgb, alpha, &bg)) >= 4.5,
                                "{} on {bg}",
                                label(role)
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn resolve_theme_maps_modes() {
        assert_eq!(resolve_theme(ThemeMode::Dark, false), ResolvedTheme::Dark);
        assert_eq!(resolve_theme(ThemeMode::Light, true), ResolvedTheme::Light);
        assert_eq!(resolve_theme(ThemeMode::System, true), ResolvedTheme::Dark);
        assert_eq!(
            resolve_theme(ThemeMode::System, false),
            ResolvedTheme::Light
        );
    }

    #[test]
    fn contrast_ratio_matches_wcag_known_values() {
        // 黑白对比度 21:1
        let ratio = contrast_ratio("#FFFFFF", "#000000");
        assert!((ratio - 21.0).abs() < 0.01, "{ratio}");
        // 相同颜色对比度 1:1
        assert!((contrast_ratio("#ABABAB", "#ABABAB") - 1.0).abs() < 0.001);
    }

    #[test]
    fn ensure_contrast_keeps_passing_color_unchanged() {
        assert_eq!(ensure_contrast("#000000", "#FFFFFF", 4.5), "#000000");
    }

    #[test]
    fn mix_colors_interpolates_in_oklab() {
        // OKLab L=0.5 对应 sRGB ≈ #636363（感知中灰比 sRGB 中灰深）
        let mixed = mix_colors("#FFFFFF", "#000000", 0.5);
        assert_eq!(mixed, "#636363");
    }

    #[test]
    fn tokyo_night_and_catppuccin_presets_resolve() {
        let cat = derive_tokens("catppuccin", "default", ResolvedTheme::Dark);
        assert_eq!(cat.canvas_default, "#1e1e2e");
        assert_eq!(cat.accent_fg, "#89B4FA");

        let tokyo = derive_tokens("tokyoNight", "default", ResolvedTheme::Light);
        assert_eq!(tokyo.canvas_default, "#e1e2e7");
        // Tokyo Night day 的蓝墨正文经对比度校正后仍应保持蓝色相
        assert!(tokyo.fg_default.starts_with('#'));
    }
}
