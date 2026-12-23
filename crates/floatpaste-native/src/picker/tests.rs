use super::clamp_preview_with;

/// 确定性排版模型：每个字符（含省略号）占一格，每 CAPACITY 字符折一行，
/// 行高 LINE_HEIGHT。足以驱动裁排语义，不依赖真实字体
const CAPACITY: usize = 10;
const LINE_HEIGHT: f32 = 20.0;

fn fake_measure(text: &str, _width: f32) -> f32 {
    let lines = text.chars().count().div_ceil(CAPACITY).max(1);
    lines as f32 * LINE_HEIGHT
}

fn clamp(text: &str, max_lines: usize, source_truncated: bool) -> String {
    let mut measure = fake_measure;
    clamp_preview_with(
        &mut measure,
        text,
        1000.0,
        source_truncated,
        max_lines as f32 * LINE_HEIGHT,
    )
}

#[test]
fn short_text_passes_through_without_ellipsis() {
    let text = "放得下的短文本";
    assert_eq!(clamp(text, 4, false), text);
}

#[test]
fn long_text_is_clamped_within_budget_with_ellipsis() {
    let text = "a".repeat(CAPACITY * 10);
    let result = clamp(&text, 4, false);
    assert!(result.ends_with('…'));
    assert!(fake_measure(&result, 1000.0) <= 4.0 * LINE_HEIGHT + 0.5);
    // 二分取到最大可放前缀：补一个字符即超预算
    let mut longer = result.trim_end_matches('…').to_string();
    longer.push('a');
    longer.push('…');
    assert!(fake_measure(&longer, 1000.0) > 4.0 * LINE_HEIGHT + 0.5);
}

#[test]
fn preview_does_not_round_up_to_a_partially_visible_line() {
    let text = "中文和英文混排 FloatPaste 速贴预览";
    let height = 2.8 * LINE_HEIGHT;
    let result = clamp_preview_with(&mut fake_measure, text, 1000.0, false, height);
    assert!(result.ends_with('…'));
    assert_eq!(fake_measure(&result, 1000.0), 2.0 * LINE_HEIGHT);
}

#[test]
fn truncated_source_adds_ellipsis_even_when_text_fits() {
    let text = "放得下但源已截断";
    let result = clamp(text, 4, true);
    assert_eq!(result, format!("{text}…"));
}

#[test]
fn trailing_whitespace_is_trimmed_before_ellipsis() {
    let text = "abc   ";
    let result = clamp(text, 4, true);
    assert_eq!(result, "abc…");
}

#[test]
fn budget_too_small_for_any_prefix_returns_bare_ellipsis() {
    // 0 行预算：连「…」都放不下，走空串兜底返回裸省略号
    let result = clamp("任意文本", 0, false);
    assert_eq!(result, "…");
}

#[test]
fn empty_text_returns_empty() {
    assert_eq!(clamp("", 4, false), "");
}
