use super::*;

/// 保存后的运行时联动（对齐旧壳 SettingsService::apply_runtime_side_effects；
/// 托盘「切换监听」等外部路径也复用）：
/// 热键重注册 + 自启动同步 + 主题 token 全窗重应用 + 预览模型刷新。
/// 托盘菜单文案右键现建，无需推送刷新。
pub fn apply_side_effects(app: &App) {
    let settings = app.state.current_settings();
    crate::tooltip::cancel(app);
    crate::search::refresh_copy(app);
    crate::picker::refresh_copy(app);
    crate::editor::refresh_copy(app);
    crate::tray::update_monitoring_state(settings.pause_monitoring);
    crate::sync_global_hotkeys(app);
    // 自启任务同步（后台线程，串行锁防并发重建；失败异步回滚开关）
    spawn_autostart_sync(app, true);
    let resolved = reapply_theme_and_material(app);
    if let Some(win) = app.settings.upgrade() {
        rebuild_preview_models(&win, &settings, resolved);
        // 保存路径可能改变快捷键（含 Win+V 接管），注册结果即时呈现
        let failures = app.state.hotkey_failures();
        refresh_hotkey_status_hints(&win, &failures);
    }
}

/// 主题（设置或系统明暗）变化后的全窗重应用：token 写入 + 补挂常驻
/// 设置/编辑窗的材质，并刷新「最近应用的系统明暗」快照（供
/// [`on_system_theme_changed`] 对通知去重）。主线程调用，设置保存路径
/// 与系统明暗监听共用。
pub(super) fn reapply_theme_and_material(app: &App) -> theme::ResolvedTheme {
    let settings = app.state.current_settings();
    let system_dark = theme::system_prefers_dark();
    let resolved = theme::resolve_theme(settings.theme_mode.clone(), system_dark);
    let tokens = theme::derive_tokens(&settings.theme_preset, &settings.theme_accent, resolved);
    theme_bridge::reapply_theme(app, &tokens);
    // 明暗切换后可见窗的 DWM 材质按新明暗重挂：Mica/Acrylic 的 tint
    // 明暗跟随 DWMWA_USE_IMMERSIVE_DARK_MODE，仅换 token 不重挂会让
    // 可见窗残留旧明暗的材质底（浅色下透出深色 Mica，实测灰环）。
    // 停屏窗在各自 show 路径重挂，此处补挂常驻的设置/编辑/搜索窗
    // （改材质档位时对可见窗即时生效）
    if let Some(win) = app.settings.upgrade() {
        let hwnd = app.state.settings_hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            win.set_material_active(overlay::apply_material(app, hwnd));
        }
    }
    if let Some(win) = app.editor.upgrade() {
        let hwnd = app.state.editor_hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            win.set_material_active(overlay::apply_material(app, hwnd));
        }
    }
    if let Some(win) = app.search.upgrade() {
        let hwnd = app.state.search_hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            win.set_material_active(overlay::apply_material(app, hwnd));
        }
    }
    LAST_SYSTEM_DARK.with(|slot| *slot.borrow_mut() = Some(system_dark));
    resolved
}

// 最近一次主题应用时读到的系统明暗快照（与设置窗同主线程）：系统切
// 明暗时监听通知连发多轮，按快照去重，未变的翻转不重挂可见窗材质
thread_local! {
    static LAST_SYSTEM_DARK: std::cell::RefCell<Option<bool>> =
        const { std::cell::RefCell::new(None) };
}

/// 系统明暗变化通知抵达主线程（监听器见
/// `platform::windows::theme_change`）：仅在跟随系统模式下行动；
/// 设置窗可见时预览同步刷新
pub(crate) fn on_system_theme_changed(app: &App) {
    let settings = app.state.current_settings();
    if !matches!(settings.theme_mode, ThemeMode::System) {
        return;
    }
    let system_dark = theme::system_prefers_dark();
    if LAST_SYSTEM_DARK.with(|slot| *slot.borrow() == Some(system_dark)) {
        return;
    }
    let resolved = reapply_theme_and_material(app);
    if let Some(win) = app.settings.upgrade() {
        rebuild_preview_models(&win, &settings, resolved);
    }
}

/// explorer 已重启（托盘 TaskbarCreated 广播）：系统对 Win+V 的持有
/// 状态随之翻转——接管开启则延迟补注册；若重启引导对话框还开着则收起
pub fn on_explorer_restarted(app: &App) {
    if let Some(win) = app.settings.upgrade() {
        win.set_winv_dialog_open(false);
    }
    if !app.state.current_settings().takeover_winv {
        return;
    }
    // 广播早于系统释放热键完成，延迟一站再注册；定时器挂线程局部
    // 保活，重复广播只保留最后一枚
    let app_resync = app.clone();
    EXPLORER_RESYNC_TIMER.with(|slot| {
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(1500),
            move || apply_side_effects(&app_resync),
        );
        *slot.borrow_mut() = Some(timer);
    });
}

/// 全局快捷键注册失败的用户可见反馈（1409=组合被其他程序占用）。
/// 空串 = 该键位注册正常。Win+V 被系统占用时按接管开关状态给出指引。
pub(super) fn refresh_hotkey_status_hints(win: &SettingsWindow, failures: &[(u32, u32)]) {
    let uses_winv = |text: &str| {
        floatpaste_core::platform::windows::hotkey::parse_hotkey(text)
            == floatpaste_core::platform::windows::hotkey::parse_hotkey("Win+V")
    };
    let text_for = |id: u32, text: &str| {
        failures
            .iter()
            .find(|(failed_id, _)| *failed_id == id)
            .map(|(_, code)| {
                if *code == crate::ERROR_HOTKEY_OCCUPIED && uses_winv(text) {
                    if win.get_winv_enabled() {
                        "Win+V 为系统保留组合，接管尚未生效：重启资源管理器后即可使用（见下方「Win+V 唤起速贴」）。".to_string()
                    } else {
                        "Win+V 为系统保留组合：需先开启下方「Win+V 唤起速贴」接管后方可使用。".to_string()
                    }
                } else if *code == crate::ERROR_HOTKEY_OCCUPIED {
                    "注册失败：组合键已被其他程序占用，请换一组组合。".to_string()
                } else {
                    "注册失败，请重试或换一组组合。".to_string()
                }
            })
            .unwrap_or_default()
    };
    win.set_main_hotkey_status(text_for(crate::HOTKEY_ID_MAIN, &win.get_shortcut()).into());
    win.set_search_hotkey_status(
        text_for(crate::HOTKEY_ID_SEARCH, &win.get_search_shortcut()).into(),
    );
}

/* ───────────────── 预览模型（主题预设卡 / 强调色） ───────────────── */

/// 重建主题预设卡与强调色色点模型：预览颜色用 core derive_tokens 按
/// 「该预设 + 当前强调色 + 当前明暗模式」派生，所见即所得（对齐
/// ThemePresetPicker 的 resolveSemanticTokens 用法）。
pub(super) fn rebuild_preview_models(
    win: &SettingsWindow,
    settings: &UserSetting,
    resolved: ResolvedTheme,
) {
    let preset_index = theme::THEME_PRESET_IDS
        .iter()
        .position(|id| *id == settings.theme_preset)
        .unwrap_or(0);
    let preset_names = [
        ("默认", "简洁的中性灰配色。"),
        ("Catppuccin", "柔和低饱和的社区配色，亮暗为 Latte / Mocha。"),
        ("Tokyo Night", "蓝墨夜色风格，亮暗为 day / night。"),
    ];
    let cards: Vec<PresetCard> = theme::THEME_PRESET_IDS
        .iter()
        .enumerate()
        .map(|(index, id)| {
            let tokens = theme::derive_tokens(id, &settings.theme_accent, resolved);
            let (name, description) = preset_names.get(index).copied().unwrap_or((*id, ""));
            PresetCard {
                name: name.into(),
                description: description.into(),
                canvas_default: hex_color(&tokens.canvas_default),
                canvas_subtle: hex_color(&tokens.canvas_subtle),
                border_muted: hex_color(tokens.border_muted),
                fg_default: hex_color(&tokens.fg_default),
                fg_muted: hex_color(&tokens.fg_muted),
                accent_emphasis: hex_color(&tokens.accent_emphasis),
                fg_on_emphasis: hex_color(&tokens.fg_on_emphasis),
                selected: index == preset_index,
            }
        })
        .collect();
    win.set_preset_cards(slint::ModelRc::new(VecModel::from(cards)));

    // 强调色：跟随预设 + 8 档安全列表（旧版迁移保留的自定义 hex 显示为
    // 无选中态，点任一档即覆盖）
    let dark = matches!(resolved, ResolvedTheme::Dark);
    let mut swatches = vec![AccentSwatch {
        id: "default".into(),
        hex: hex_color(&theme::resolve_accent_hex(
            "default",
            &settings.theme_preset,
            resolved,
        )),
        selected: settings.theme_accent == "default",
    }];
    swatches.extend(theme::ACCENT_CHOICES.iter().map(|choice| AccentSwatch {
        id: choice.id.into(),
        hex: hex_color(if dark { choice.dark } else { choice.light }),
        selected: settings.theme_accent == choice.id,
    }));
    win.set_accent_swatches(slint::ModelRc::new(VecModel::from(swatches)));
}
