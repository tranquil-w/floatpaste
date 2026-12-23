use super::{cursor_line_col, resolve_target_position};
use floatpaste_core::platform::windows::picker_position::ScreenRect;

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> ScreenRect {
    ScreenRect {
        left,
        top,
        right,
        bottom,
    }
}

#[test]
fn cursor_line_col_counts_chars_and_clamps_offsets() {
    assert_eq!(cursor_line_col("", 0), (1, 1));
    assert_eq!(cursor_line_col("abc", 0), (1, 1));
    assert_eq!(cursor_line_col("abc", 3), (1, 4));
    assert_eq!(cursor_line_col("a\nb", 3), (2, 2));
    // 换行符之后即新行行首
    assert_eq!(cursor_line_col("a\nb", 2), (2, 1));
    // 中文按字符计列（每字 3 字节）
    assert_eq!(cursor_line_col("中文", 3), (1, 2));
    // offset 落在 char 中间：钳到前一个边界
    assert_eq!(cursor_line_col("中文", 4), (1, 2));
    // offset 越界：钳到文本末尾
    assert_eq!(cursor_line_col("ab", 99), (1, 3));
}

#[test]
fn resolve_target_prefers_same_screen_memory() {
    let work = rect(0, 0, 1920, 1040);
    assert_eq!(
        resolve_target_position(Some((100, 90)), Some(work), Some((work, 800, 600))),
        Some((100, 90))
    );
}

#[test]
fn resolve_target_drops_cross_screen_memory() {
    let main = rect(0, 0, 1920, 1040);
    let second = rect(1920, 0, 3840, 1040);
    // 记忆在另一块屏：弃记忆，落宿主屏工作区中央
    assert_eq!(
        resolve_target_position(Some((2000, 100)), Some(second), Some((main, 800, 600))),
        Some(((1920 - 800) / 2, (1040 - 600) / 2))
    );
}

#[test]
fn resolve_target_rejects_offscreen_memory() {
    let work = rect(0, 0, 1920, 1040);
    // 工作区查询失败（memory_area=None）：弃记忆
    assert_eq!(
        resolve_target_position(Some((5, 5)), None, Some((work, 800, 600))),
        Some(((1920 - 800) / 2, (1040 - 600) / 2))
    );
    // 屏外点按最近屏也能查到工作区，须靠区内判断拦下停屏坐标
    assert_eq!(
        resolve_target_position(Some((-32000, -32000)), Some(work), Some((work, 800, 600))),
        Some(((1920 - 800) / 2, (1040 - 600) / 2))
    );
}

#[test]
fn resolve_target_memory_survives_without_anchor() {
    let work = rect(0, 0, 1920, 1040);
    // 宿主信息缺失时不做屏匹配，记忆保底
    assert_eq!(
        resolve_target_position(Some((10, 20)), Some(work), None),
        Some((10, 20))
    );
    // 全部缺失：无可用位置，保持停屏
    assert_eq!(resolve_target_position(None, None, None), None);
}
