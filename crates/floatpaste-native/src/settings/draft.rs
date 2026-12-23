use super::*;

/* ───────────────── 草稿与保存 ───────────────── */

/// 类别目录 → 下拉选项序号；模式不在目录（异常残留）时回退默认序号
pub(super) fn paste_mode_index(catalog: &[PasteMode], mode: PasteMode, default_index: i32) -> i32 {
    catalog
        .iter()
        .position(|candidate| *candidate == mode)
        .map_or(default_index, |index| index as i32)
}

/// 下拉选项序号 → 类别目录模式；越界（异常残留）时回退类别内置默认
pub(super) fn paste_mode_at(catalog: &[PasteMode], index: i32, fallback: PasteMode) -> PasteMode {
    catalog
        .get(index.max(0) as usize)
        .copied()
        .unwrap_or(fallback)
}

/// 从界面属性收集当前草稿（字段语义对齐旧版 toSettingsPayload）
pub(super) fn current_draft(win: &SettingsWindow) -> UserSetting {
    let launch_on_startup = win.get_launch_on_startup();
    let always_run_elevated = win.get_always_run_elevated();
    let history = clamp_number_text(&win.get_history_limit_text(), 100, 10_000, 1_000)
        .parse::<u32>()
        .unwrap_or(1_000);
    let picker_limit = clamp_number_text(&win.get_picker_limit_text(), 9, 1_000, 50)
        .parse::<u32>()
        .unwrap_or(50);
    let picker_card_height = clamp_number_text(&win.get_picker_card_height_text(), 80, 160, 104)
        .parse::<u32>()
        .unwrap_or(104);
    UserSetting {
        shortcut: win.get_shortcut().to_string(),
        launch_on_startup,
        log_level: LOG_LEVELS
            .get(win.get_log_level() as usize)
            .copied()
            .unwrap_or_default(),
        // 关闭自启动时静默启动强制为 false（对齐 toSettingsPayload）
        silent_on_startup: if launch_on_startup {
            win.get_silent_on_startup()
        } else {
            false
        },
        always_run_elevated,
        history_limit: history,
        history_retention_days: clamp_number_text(&win.get_history_retention_text(), 0, 3650, 0)
            .parse()
            .unwrap_or(0),
        deleted_retention_days: clamp_number_text(&win.get_deleted_retention_text(), 0, 365, 30)
            .parse()
            .unwrap_or(30),
        picker_record_limit: picker_limit,
        picker_card_height,
        picker_header_hint_visible: win.get_picker_header_hint_visible(),
        picker_position_mode: match win.get_position_mode() {
            1 => PickerPositionMode::LastPosition,
            2 => PickerPositionMode::Caret,
            _ => PickerPositionMode::Mouse,
        },
        paste_trigger: match win.get_paste_trigger() {
            1 => PasteTrigger::DoubleClick,
            _ => PasteTrigger::Click,
        },
        secondary_paste: SecondaryPasteDefaults {
            plain_text: paste_mode_at(
                PLAIN_TEXT_PASTE_MODES,
                win.get_secondary_plain(),
                PasteMode::Original,
            ),
            link: (win.get_secondary_link() == 1).then_some(PasteMode::OpenInBrowser),
            path: (win.get_secondary_path() == 1).then_some(PasteMode::RevealInFolder),
            rich_text: paste_mode_at(
                RICH_TEXT_PASTE_MODES,
                win.get_secondary_rich(),
                PasteMode::PlainText,
            ),
            image: paste_mode_at(
                IMAGE_PASTE_MODES,
                win.get_secondary_image(),
                PasteMode::PathText,
            ),
            file: paste_mode_at(
                FILE_PASTE_MODES,
                win.get_secondary_file(),
                PasteMode::PathText,
            ),
        },
        excluded_apps: win
            .get_excluded_apps_text()
            .to_string()
            .split('\n')
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect(),
        restore_clipboard_after_paste: win.get_restore_clipboard(),
        skip_text_file_naming: win.get_skip_text_file_naming(),
        pause_monitoring: win.get_pause_monitoring(),
        pause_until_unix: SAVED.with(|slot| {
            slot.borrow()
                .as_ref()
                .and_then(|saved| saved.pause_until_unix)
        }),
        theme_mode: match win.get_theme_mode() {
            1 => ThemeMode::Light,
            2 => ThemeMode::Dark,
            _ => ThemeMode::System,
        },
        window_material: match win.get_window_material() {
            0 => WindowMaterial::None,
            1 => WindowMaterial::Mica,
            _ => WindowMaterial::Acrylic,
        },
        search_shortcut: win.get_search_shortcut().to_string(),
        search_shortcut_enabled: win.get_search_shortcut_enabled(),
        picker_digit_shortcuts_enabled: win.get_picker_digit_enabled(),
        takeover_winv: win.get_winv_enabled(),
        session_keys: session_keys_from_rows(win),
        theme_preset: theme::THEME_PRESET_IDS
            .get(win.get_theme_preset().max(0) as usize)
            .map(|id| id.to_string())
            .unwrap_or_else(|| "default".to_string()),
        theme_accent: win.get_theme_accent_id().to_string(),
        ..UserSetting::default()
    }
}

/// 快捷键冲突（对齐旧版 shortcutConflict：搜索键启用且与主键相同）
pub(super) fn shortcut_conflict(win: &SettingsWindow) -> bool {
    win.get_search_shortcut_enabled()
        && !win.get_shortcut().trim().is_empty()
        && normalize_shortcut_for_compare(&win.get_shortcut())
            == normalize_shortcut_for_compare(&win.get_search_shortcut())
}

/// 会话键冲突：行间键位重复，或与全局快捷键相同。返回首个冲突的提示
/// 文案（无冲突为 None）。归一口径与全局冲突一致（忽略大小写与修饰键
/// 顺序）
pub(super) fn session_conflict_reason(win: &SettingsWindow) -> Option<String> {
    let keys = session_keys_from_rows(win);
    let entries: Vec<(&str, String)> = SESSION_KEY_DEFS
        .iter()
        .enumerate()
        .map(|(action, (title, _))| (*title, normalize_shortcut_for_compare(keys.field(action))))
        .collect();

    for i in 0..entries.len() {
        for j in (i + 1)..entries.len() {
            if !entries[i].1.is_empty() && entries[i].1 == entries[j].1 {
                return Some(format!(
                    "「{}」与「{}」键位相同。",
                    entries[i].0, entries[j].0
                ));
            }
        }
    }
    let main = normalize_shortcut_for_compare(&win.get_shortcut());
    let search_enabled = win.get_search_shortcut_enabled();
    let search = normalize_shortcut_for_compare(&win.get_search_shortcut());
    for (title, normalized) in &entries {
        if !main.is_empty() && *normalized == main {
            return Some(format!("「{title}」与速贴唤起快捷键相同。"));
        }
        if search_enabled && !search.is_empty() && *normalized == search {
            return Some(format!("「{title}」与搜索窗口快捷键相同。"));
        }
    }
    None
}

/// 会话键行模型（按当前设置构建，打开设置窗口时整体水合）
pub(crate) fn session_key_rows(settings: &UserSetting) -> Vec<SessionKeyRow> {
    SESSION_KEY_DEFS
        .iter()
        .enumerate()
        .map(|(action, (title, description))| {
            let value = settings.session_keys.field(action);
            SessionKeyRow {
                action: action as i32,
                title: (*title).into(),
                description: (*description).into(),
                value: value.into(),
                parts: slint::ModelRc::new(VecModel::from(parts_vec(value))),
                notice: "".into(),
            }
        })
        .collect()
}

/// 界面行 → SessionKeys（保存草稿回读）
pub(super) fn session_keys_from_rows(win: &SettingsWindow) -> SessionKeys {
    let mut keys = SessionKeys::default();
    let model = win.get_session_key_rows();
    for index in 0..model.row_count() {
        if let Some(row) = model.row_data(index) {
            keys.set_field(row.action.max(0) as usize, row.value.to_string());
        }
    }
    keys
}

/// 更新会话键行：value 传 None 表示只改提示（录制取消/拒绝时保留原值）
pub(super) fn update_session_row(
    win: &SettingsWindow,
    action: usize,
    value: Option<&str>,
    notice: Option<&str>,
) {
    let model = win.get_session_key_rows();
    if action >= model.row_count() {
        return;
    }
    if let Some(mut row) = model.row_data(action) {
        if let Some(value) = value {
            row.value = value.into();
            row.parts = slint::ModelRc::new(VecModel::from(parts_vec(value)));
        }
        if let Some(notice) = notice {
            row.notice = notice.into();
        }
        model.set_row_data(action, row);
    }
}

/// 编辑后重置防抖定时器；冲突时拦截保存并置头部提示
pub(super) fn schedule_save(app: &App) {
    let Some(win) = app.settings.upgrade() else {
        return;
    };
    stop_save_timer();
    if shortcut_conflict(&win) {
        win.set_status_kind(STATUS_BLOCKED);
        win.set_status_reasons("快捷键冲突".into());
        win.set_search_shortcut_hint("与「打开速贴」快捷键相同，请换一组；修改尚未保存。".into());
        return;
    }
    if let Some(reason) = session_conflict_reason(&win) {
        win.set_status_kind(STATUS_BLOCKED);
        win.set_status_reasons(reason.into());
        return;
    }
    win.set_search_shortcut_hint("".into());
    let app_cb = app.clone();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::SingleShot, SAVE_DEBOUNCE, move || {
        perform_save(&app_cb)
    });
    SAVE_TIMER.with(|slot| *slot.borrow_mut() = Some(timer));
}

pub(crate) fn set_skip_text_file_naming(app: &App, checked: bool) -> Result<(), AppError> {
    let mut settings = app.core().current_settings()?;
    settings.skip_text_file_naming = checked;
    let saved = app.core().update_settings(settings)?;
    if let Some(win) = app.settings.upgrade() {
        win.set_skip_text_file_naming(saved.skip_text_file_naming);
    }
    SAVED.with(|slot| {
        if let Some(settings) = slot.borrow_mut().as_mut() {
            settings.skip_text_file_naming = saved.skip_text_file_naming;
        }
    });
    crate::picker::refresh_copy(app);
    crate::search::refresh_copy(app);
    Ok(())
}

pub(super) fn stop_save_timer() {
    SAVE_TIMER.with(|slot| *slot.borrow_mut() = None);
}

/// 立即保存当前草稿并应用运行时副作用（防抖回调 / 重试 / Esc flush 共用）
pub(super) fn perform_save(app: &App) {
    let Some(win) = app.settings.upgrade() else {
        return;
    };
    stop_save_timer();
    if shortcut_conflict(&win) || session_conflict_reason(&win).is_some() {
        return;
    }
    let payload = current_draft(&win);
    win.set_status_kind(STATUS_SAVING);
    match app.state.core.update_settings(payload) {
        Ok(saved) => {
            SAVED.with(|slot| *slot.borrow_mut() = Some(saved));
            apply_side_effects(app);
            if let Some(win) = app.settings.upgrade() {
                win.set_status_kind(STATUS_SAVED);
                win.set_save_banner_visible(false);
            }
        }
        Err(error) => {
            warn!("保存设置失败: {error}");
            if let Some(win) = app.settings.upgrade() {
                win.set_status_kind(STATUS_ERROR);
                win.set_save_banner_visible(true);
            }
        }
    }
}

/// Esc 关窗前把防抖中未落盘的修改立即保存（对齐 flushPendingSave）
pub(super) fn flush_pending_save(app: &App) {
    let Some(win) = app.settings.upgrade() else {
        return;
    };
    if shortcut_conflict(&win) || session_conflict_reason(&win).is_some() {
        return;
    }
    let payload = current_draft(&win);
    // JSON 序列化比较（UserSetting 未实现 PartialEq；与旧版
    // isSameSettings 的 JSON.stringify 口径一致）
    let saved_json = SAVED
        .with(|slot| slot.borrow().clone())
        .and_then(|saved| serde_json::to_string(&saved).ok());
    let payload_json = serde_json::to_string(&payload).ok();
    let unchanged = saved_json.is_some() && saved_json == payload_json;
    if unchanged {
        return;
    }
    perform_save(app);
}

/// 录制结果归一化：单字母主键转大写（Slint 侧按下档字母原样上报）
pub(super) enum Captured {
    Value(String),
    Invalid,
    Cancel,
}

pub(super) fn normalize_captured(value: &str) -> Captured {
    if let Some(main) = value.strip_prefix('!') {
        // 非法主键（缺修饰键）：仅产生提示，不改值
        let _ = main;
        return Captured::Invalid;
    }
    if value.is_empty() {
        return Captured::Cancel;
    }
    Captured::Value(uppercase_main_key(value))
}

/// 数字输入钳制：越界或非法值收敛到边界/回退值（对齐 toBoundedNumber）
pub(super) fn clamp_number_text(text: &str, min: u32, max: u32, fallback: u32) -> String {
    let parsed: Option<f64> = text.trim().parse().ok();
    let value = match parsed {
        Some(value) if value.is_finite() => {
            (value.round() as f64).clamp(min as f64, max as f64) as u32
        }
        _ => fallback,
    };
    value.to_string()
}

/// 数字输入提交（回车/失焦）的规范化结果：文本与规范串不一致（空、
/// 越界、带空白或前导零）时返回钳制值供回写并保存，已是规范值则跳过
pub(super) fn normalized_number(text: &str, min: u32, max: u32, fallback: u32) -> Option<String> {
    let clamped = clamp_number_text(text, min, max, fallback);
    (clamped != text).then_some(clamped)
}

/// 数字输入的提交收口：仅当文本需要规范化时回写并安排保存，
/// 未修改的失焦/回车不触发保存
pub(super) fn commit_number_text(
    win: &SettingsWindow,
    app: &App,
    text: &str,
    min: u32,
    max: u32,
    fallback: u32,
    apply: fn(&SettingsWindow, slint::SharedString),
) {
    if let Some(clamped) = normalized_number(text, min, max, fallback) {
        apply(win, clamped.into());
        schedule_save(app);
    }
}

/// 录制结果归一化公共步：单字母主键转大写（Slint 侧按下档字母原样上报）
pub(super) fn uppercase_main_key(value: &str) -> String {
    let mut parts: Vec<String> = value.split('+').map(str::to_string).collect();
    if let Some(last) = parts.last_mut() {
        let chars: Vec<char> = last.chars().collect();
        if chars.len() == 1 && chars[0].is_ascii_alphabetic() {
            *last = chars[0].to_ascii_uppercase().to_string();
        }
    }
    parts.join("+")
}

/// 会话键录制结果归一化：组合本身不可解析时返回 None（录制端正常不会
/// 产生），单字母主键转大写（与全局快捷键录制一致）
pub(super) fn normalize_session_captured(value: &str) -> Option<String> {
    parse_session_combo(value)?;
    Some(uppercase_main_key(value))
}

/// 裸数字键位（无修饰键的 0-9）：数字直达开关开启时保留给 1-9 直达
pub(super) fn is_bare_digit(combo: &str) -> bool {
    parse_session_combo(combo).is_some_and(|parsed| {
        !parsed.ctrl
            && !parsed.alt
            && !parsed.shift
            && !parsed.win
            && parsed.key.chars().all(|char| char.is_ascii_digit())
    })
}

/// 键位串 → 键帽展示拆分（"Ctrl+Enter" → ["Ctrl","Enter"]）
pub(crate) fn parts_vec(value: &str) -> Vec<slint::SharedString> {
    if value.is_empty() {
        Vec::new()
    } else {
        value.split('+').map(slint::SharedString::from).collect()
    }
}

pub(super) fn set_parts(win: &SettingsWindow, search: bool, value: &str) {
    let parts = parts_vec(value);
    if search {
        win.set_search_shortcut_parts(slint::ModelRc::new(VecModel::from(parts)));
    } else {
        win.set_shortcut_parts(slint::ModelRc::new(VecModel::from(parts)));
    }
}

pub(super) fn start_notice_timer(app: &App, search: bool) {
    let app_cb = app.clone();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::SingleShot, NOTICE_TIMEOUT, move || {
        if let Some(win) = app_cb.settings.upgrade() {
            if search {
                win.set_search_notice_text("".into());
            } else {
                win.set_shortcut_notice_text("".into());
            }
        }
    });
    NOTICE_TIMER.with(|slot| *slot.borrow_mut() = Some(timer));
}
