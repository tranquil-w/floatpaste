use super::*;

#[test]
fn session_reset_never_reuses_an_inflight_query_sequence() {
    let mut state = QueryState {
        seq: 1,
        keyword: "旧关键词".into(),
        filter: 3,
        ..Default::default()
    };
    let old_request = state.seq;
    state.reset_session();
    state.seq += 1; // 新会话发起首个查询。
    assert_ne!(state.seq, old_request, "旧响应不得命中新会话请求");
    assert!(state.keyword.is_empty());
    assert_eq!(state.filter, 0);
}

#[test]
fn query_maps_filter_and_sort() {
    let query = build_query("  关键词 ", 3, 0, &["工作".to_string()], 50, false);
    assert_eq!(query.keyword, "  关键词 ");
    assert_eq!(query.filters.clip_type, Some(ClipType::Image));
    assert_eq!(query.filters.text_kind, None);
    assert_eq!(
        query.filters.tag_names.as_deref(),
        Some(["工作".to_string()].as_slice())
    );
    assert!(matches!(query.sort, SearchSort::RelevanceDesc));
    assert_eq!(query.offset, 50);
    assert_eq!(query.limit, PAGE_SIZE);

    let query = build_query("", 0, 0, &[], 0, true);
    assert!(matches!(query.sort, SearchSort::RecentDesc));
    assert_eq!(query.filters.favorited_only, Some(true));
}

#[test]
fn query_maps_text_kind_sub_filter_only_under_text_filter() {
    let query = build_query("", 2, 2, &[], 0, false);
    assert_eq!(query.filters.clip_type, Some(ClipType::Text));
    assert_eq!(query.filters.text_kind, Some(TextKind::Link));

    // 用途细分只在文本筛选下参与查询；索引 0 与越界值都是不筛选
    let query = build_query("", 2, 0, &[], 0, false);
    assert_eq!(query.filters.clip_type, Some(ClipType::Text));
    assert_eq!(query.filters.text_kind, None);

    let query = build_query("", 0, 2, &[], 0, false);
    assert_eq!(query.filters.clip_type, None);
    assert_eq!(query.filters.text_kind, None);
}

#[test]
fn favorites_toggle_preserves_type_kind_and_combines_with_tags() {
    let mut state = super::QueryState::default();
    state.select_filter(2);
    state.text_kind = 2;
    state.tags.push("工作".into());
    state.select_filter(1);
    let query = build_query(
        "关键词",
        state.filter,
        state.text_kind,
        &state.tags,
        50,
        state.favorited_only,
    );
    assert_eq!(query.filters.favorited_only, Some(true));
    assert_eq!(query.filters.clip_type, Some(ClipType::Text));
    assert_eq!(query.filters.text_kind, Some(TextKind::Link));
    assert_eq!(query.filters.tag_names, Some(vec!["工作".into()]));
    assert_eq!(query.offset, 50);
    state.select_filter(1);
    assert!(!state.favorited_only);
    assert_eq!(state.text_kind, 2);
    state.select_filter(1);
    state.select_filter(3);
    assert!(state.favorited_only);
    assert_eq!(state.filter, 3);
    assert_eq!(state.text_kind, 0);
}

#[test]
fn preview_newlines_flatten_to_spaces() {
    assert_eq!(flatten_preview_newlines("a\r\nb\nc"), "a b c");
    assert_eq!(flatten_preview_newlines("无换行"), "无换行");
}

#[test]
fn session_action_resolves_default_combinations() {
    let settings = UserSetting::default();
    // Slint 事件文本：Return=\u{a}、Escape=\u{1b}、UpArrow=\u{F700}
    assert_eq!(
        resolve_session_action(&settings, "\u{a}", false, false, false, false),
        3
    );
    assert_eq!(
        resolve_session_action(&settings, "\u{a}", true, false, false, false),
        4
    );
    assert_eq!(
        resolve_session_action(&settings, "e", true, false, false, false),
        5
    );
    assert_eq!(
        resolve_session_action(&settings, "\u{1b}", false, false, false, false),
        7
    );
    assert_eq!(
        resolve_session_action(&settings, "\u{F700}", false, false, false, false),
        1
    );
    assert_eq!(
        resolve_session_action(&settings, "\u{F701}", false, false, false, false),
        2
    );
    assert_eq!(
        resolve_session_action(&settings, "d", true, false, false, false),
        6
    );
    assert_eq!(
        resolve_session_action(&settings, "\u{7f}", false, false, false, false),
        8
    );
    // 未配置组合放行（0）；d 是 Ctrl+D 的键名但无修饰，修饰键
    // 集合不一致也不命中
    assert_eq!(
        resolve_session_action(&settings, "d", false, false, false, false),
        0
    );
}

#[test]
fn session_action_follows_customized_keys_case_insensitively() {
    let settings = UserSetting {
        session_keys: floatpaste_core::domain::settings::SessionKeys {
            confirm: "Alt+Enter".to_string(),
            dismiss: "Q".to_string(),
            open_actions: "Ctrl+Shift+K".to_string(),
            ..floatpaste_core::domain::settings::SessionKeys::default()
        },
        ..UserSetting::default()
    };
    assert_eq!(
        resolve_session_action(&settings, "\n", false, true, false, false),
        3
    );
    assert_eq!(
        resolve_session_action(&settings, "q", false, false, false, false),
        7
    );
    assert_eq!(
        resolve_session_action(&settings, "k", true, false, true, false),
        9
    );
    // 旧默认键位不再命中
    assert_eq!(
        resolve_session_action(&settings, "\u{1b}", false, false, false, false),
        0
    );
    assert_eq!(
        resolve_session_action(&settings, "k", true, false, false, false),
        0
    );
}

#[test]
fn event_key_name_rejects_multi_char_text() {
    assert_eq!(event_key_name("ab"), None);
    assert_eq!(event_key_name("剪"), None);
    assert_eq!(event_key_name("\u{a}"), Some("Enter".to_string()));
}
