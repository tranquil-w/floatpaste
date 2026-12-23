use super::*;

pub(super) fn sync_history_flags(win: &EditorWindow) {
    let (can_undo, can_redo) = DRAFT_HISTORY.with(|history| {
        let history = history.borrow();
        (history.can_undo(), history.can_redo())
    });
    win.set_can_undo(can_undo);
    win.set_can_redo(can_redo);
}

/// 载入条目详情并填充界面（同步读库：单条查询延迟可忽略，省去加载态）
pub(super) fn load_session(app: &App, win: &EditorWindow, item_id: &str) {
    win.invoke_close_cleanup_menu();
    DRAFT_HISTORY.with(|history| history.borrow_mut().reset("".into()));
    sync_history_flags(win);
    win.set_is_text(false);
    win.set_has_html(false);
    win.set_monospace(false);
    win.set_draft_text("".into());
    win.set_saved_text("".into());
    win.set_item_missing(false);
    win.set_load_failed(false);
    win.set_error_text("".into());
    win.set_notice_text("".into());
    win.set_image_loading(false);
    win.set_image_failed(false);
    win.set_has_image(false);
    let detail = app.core().repository.get_item_detail(item_id);
    let detail = match detail {
        Ok(detail) => detail,
        Err(error) => {
            warn!("读取条目详情失败: {error}");
            win.set_has_session(true);
            match error {
                AppError::ItemNotFound => win.set_item_missing(true),
                _ => win.set_load_failed(true),
            }
            focus_loaded(win);
            return;
        }
    };

    win.set_has_session(true);
    win.set_item_missing(false);
    win.set_is_text(detail.r#type == "text");
    win.set_has_html(detail.has_html);
    win.set_monospace(detail.r#type == "text" && detail.text_kind == TextKind::Code);
    win.set_meta_source(
        detail
            .source_app
            .clone()
            .unwrap_or_else(|| "未知来源".into())
            .into(),
    );
    win.set_meta_time(
        format_relative_time_or_unused(
            detail
                .last_used_at
                .as_deref()
                .or(Some(detail.created_at.as_str())),
        )
        .into(),
    );
    win.set_meta_extra(build_meta_extra(&detail).into());

    if detail.r#type == "text" {
        let full = detail.full_text.clone();
        win.set_char_count(full.chars().count() as i32);
        // set-selection-offsets 要 UTF-8 字节偏移（Slint 内置语义），
        // Slint 侧拿不到字节长度（只有 character-count），由这里供给
        win.set_draft_byte_len(full.len() as i32);
        let draft: slint::SharedString = full.as_str().into();
        DRAFT_HISTORY.with(|history| history.borrow_mut().reset(draft.clone()));
        sync_history_flags(win);
        win.set_draft_text(draft);
        win.set_saved_text(full.into());
    } else {
        // 非文本条目：预览区只读，无草稿
        win.set_char_count(0);
        win.set_draft_text("".into());
        win.set_saved_text("".into());
        sync_history_flags(win);
    }

    // 图片大图：后台解码原始像素，事件循环侧构造 slint::Image
    if detail.r#type == "image" {
        // image-path 仅供「打开」按钮消费，shell_open 需要能独立存在的
        // 绝对路径；解码仍用库内相对原值（resolve 拒绝绝对路径）
        let absolute = detail
            .image_path
            .as_deref()
            .and_then(|p| app.core().image_storage.resolve_existing_image_path(p).ok())
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        win.set_image_path(absolute.into());
        load_image_preview(app, win, &detail);
    }
    let paths: Vec<slint::SharedString> =
        detail.file_paths.iter().map(|p| p.clone().into()).collect();
    win.set_file_paths(slint::ModelRc::new(std::rc::Rc::new(VecModel::from(paths))));

    set_tags_model(win, &detail.tags);
    refresh_all_tags(app);
    rebuild_suggestions_for(app, "");

    focus_loaded(win);
}

/// 焦点收尾（数据全部就绪后调用）：序号自增驱动文本编辑区 changed 重新
/// 聚焦并把光标置尾——自增必须在 draft/char-count 写入之后，changed 里
/// 读到的才是本条目值；同窗口再次打开时编辑区 init 不再执行，重开路径
/// 全靠这条链路。非文本/缺失条目没有输入框，焦点先落在窗口级 FocusScope
/// 接收 Esc/Ctrl+S，文本条目的输入框随后由编辑区 init/changed 抢走
pub(super) fn focus_loaded(win: &EditorWindow) {
    win.set_session_seq(win.get_session_seq() + 1);
    win.invoke_focus_root_scope();
}

pub(super) fn load_image_preview(app: &App, win: &EditorWindow, detail: &ClipItemDetail) {
    let Some(path) = detail.image_path.clone() else {
        win.set_image_failed(true);
        return;
    };
    win.set_image_loading(true);
    let core = app.core().clone();
    let app_cb = app.clone();
    let item_id = detail.id.clone();
    std::thread::spawn(move || {
        let raw = thumbnails::load_full_image_raw(&core, &path);
        let _ = slint::invoke_from_event_loop(move || {
            // 会话可能已切换条目或关闭：过期解码结果直接丢弃，避免覆盖
            // 后开条目的预览态（对齐 search.rs 的 still_selected 守卫）
            if !app_cb
                .state
                .editor_session()
                .is_some_and(|session| session.item_id == item_id)
            {
                return;
            }
            let Some(win) = app_cb.editor.upgrade() else {
                return;
            };
            win.set_image_loading(false);
            match raw.map(thumbnails::image_from_rgba) {
                Some(image) => {
                    win.set_image_preview(image);
                    win.set_has_image(true);
                }
                None => win.set_image_failed(true),
            }
        });
    });
}

/// 顶部元信息附加段：图片附尺寸，文件附个数与总大小
pub(super) fn build_meta_extra(detail: &ClipItemDetail) -> String {
    let mut parts: Vec<String> = Vec::new();
    if detail.r#type == "image" {
        if let (Some(width), Some(height)) = (detail.image_width, detail.image_height) {
            parts.push(format!("{width} × {height}"));
        }
    }
    if detail.r#type == "file" && detail.file_count > 0 {
        parts.push(format!("{} 个文件", detail.file_count));
    }
    let size_bytes = if detail.r#type == "file" {
        detail.total_size.or(detail.file_size)
    } else {
        detail.file_size
    };
    if let Some(label) = format_file_size(size_bytes) {
        parts.push(label);
    }
    parts.join(" · ")
}

// ── 保存 / 关闭 / 删除 ────────────────────────────────────

pub fn text_edited(app: &App, text: &str) {
    if let Some(win) = app.editor.upgrade() {
        win.set_char_count(text.chars().count() as i32);
        win.set_draft_byte_len(text.len() as i32);
    }
}

pub(super) fn apply_draft(
    app: &App,
    win: &EditorWindow,
    text: slint::SharedString,
    selection: Selection,
) {
    text_edited(app, text.as_str());
    win.set_draft_text(text);
    win.set_restore_anchor(selection.anchor);
    win.set_restore_cursor(selection.cursor);
    win.set_restore_selection_seq(win.get_restore_selection_seq() + 1);
}

pub(super) fn cleanup_draft(app: &App, action: EditorCleanup, selection: Selection) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    if !win.get_is_text() || app.state.editor_session().is_none() || win.get_close_confirm_open() {
        return;
    }
    let draft = win.get_draft_text();
    let selected = selection.anchor != selection.cursor;
    let range = if selected {
        selection.anchor.min(selection.cursor) as usize
            ..selection.anchor.max(selection.cursor) as usize
    } else {
        0..draft.len()
    };
    let Some(text) = draft.get(range.clone()) else {
        return;
    };
    let Some(replacement) = text_cleanup::clean(action, text) else {
        show_notice(app, "无法合并这些 PowerShell 续行，请检查反引号和引号");
        return;
    };
    if replacement == text {
        return;
    }
    let (text, selection) = DRAFT_HISTORY.with(|history| {
        let mut history = history.borrow_mut();
        history.sync(draft.clone());
        history.replace(range, &replacement, selection, selected)
    });
    sync_history_flags(&win);
    apply_draft(app, &win, text, selection);
}

/// 光标移动（含载入置尾触发）：按 UTF-8 byte offset 计算行列写回底栏。
/// offset 由 Slint 侧从 TextInput 内部属性读出，异常值按边界钳制
pub(super) fn cursor_moved(app: &App, text: &str, byte_offset: i32) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let (line, col) = cursor_line_col(text, byte_offset.max(0) as usize);
    win.set_cursor_line(line as i32);
    win.set_cursor_col(col as i32);
}

/// 行列计算（1 起）：列按字符数（中英文同权），offset 越界或落在
/// char 中间时向前钳到合法边界
pub(super) fn cursor_line_col(text: &str, byte_offset: usize) -> (usize, usize) {
    let mut offset = byte_offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &text[..offset];
    let line = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let col = before[line_start..].chars().count() + 1;
    (line, col)
}

/// 用系统默认程序打开路径（图片预览「打开」按钮 / 文件路径行点击）。
/// 外部程序会抢走前台，属预期行为；失败以错误条提示
pub fn open_externally(app: &App, path: &str) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    if let Err(error) = floatpaste_core::platform::windows::shell_open::open_path(path) {
        warn!("打开路径失败: {error}");
        win.set_notice_text("".into());
        win.set_error_text("无法打开该文件".into());
    }
}

/// 文件条目：按行索引取路径打开
pub fn open_file_path_at(app: &App, index: usize) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    let Some(path) = win.get_file_paths().row_data(index).map(|s| s.to_string()) else {
        return;
    };
    open_externally(app, &path);
}

pub fn save(app: &App) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    if !win.get_is_text() {
        return;
    }
    let Some(session) = app.state.editor_session() else {
        return;
    };
    let draft = win.get_draft_text().to_string();
    match ClipService::update_text(&app.core(), &session.item_id, &draft) {
        Ok(detail) => {
            win.set_has_html(detail.has_html);
            // 对齐旧版 markSaved(draftText)：草稿即视为已保存基线。
            // UI 侧 saved-text 必须同步回写，否则 is-dirty（draft!=saved）
            // 恒为真，保存后 Esc 仍会弹"未保存"确认框
            win.set_saved_text(draft.into());
            win.set_notice_text("".into());
            win.set_error_text("".into());
            refresh_lists(app);
        }
        Err(error) => {
            warn!("保存条目失败: {error}");
            win.set_notice_text("".into());
            win.set_error_text("保存失败，请重试".into());
        }
    }
}

/// 确认框"保存并关闭"：保存成功才关闭，失败留在编辑器（对齐旧版）
pub fn save_then_close(app: &App) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    if !win.get_is_text() {
        close_editor(app, "confirm_save_close");
        return;
    }
    save(app);
    // 保存失败时 error 条已展示且 saved 仍是旧值（dirty 保持），不关闭
    if !win.get_is_dirty() {
        close_editor(app, "confirm_save_close");
    }
}

pub fn request_close(app: &App) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    if win.get_is_dirty() {
        win.set_close_confirm_open(true);
        return;
    }
    close_editor(app, "request_close");
}

pub fn cancel_confirm(app: &App) {
    if let Some(win) = app.editor.upgrade() {
        win.set_close_confirm_open(false);
    }
}

pub fn close_editor(app: &App, source: &str) {
    let preparing = PENDING_REVEAL.with_borrow(Option::is_some);
    cancel_reveal();
    DRAFT_HISTORY.with(|history| history.borrow_mut().reset("".into()));
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    sync_history_flags(&win);
    // 关闭来源诊断：排查「编辑窗闪开即关」（打开后亚秒级返回速贴）
    info!(
        session_id = ?app.state.editor_session().map(|session| session.session_id),
        source,
        dirty = win.get_is_dirty(),
        "关闭 Editor"
    );
    win.set_close_confirm_open(false);
    win.invoke_close_cleanup_menu();
    win.set_error_text("".into());
    // 在停屏前读取几何，准备期取消不更新记忆。
    let hwnd = app.state.editor_hwnd.load(Ordering::SeqCst);
    let position = win.window().position();
    if !preparing && window_control::is_window_visible(hwnd) {
        remember_window_size(hwnd, win.window().scale_factor());
    }
    if !preparing && (position.x, position.y) != (-32000, -32000) {
        LAST_POSITION.set(Some((position.x, position.y)));
    }
    // 停屏：真隐藏（任务栏按钮与 Alt+Tab 随可见性消失）+ 平移屏外。
    // 不走 Slint hide——SLINT_DESTROY_WINDOW_ON_HIDE 下 hide 即销毁
    // winit 窗口，下次打开重建是首开无材质、透明首帧等问题的根源；
    // Win32 隐藏对 Slint 不可见，Slint 端保持「已显示」，表面内容有效
    win32_ext::set_window_visible(hwnd, false);
    win.window()
        .set_position(slint::PhysicalPosition::new(-32000, -32000));
    // winit 移动最大化窗口时会还原窗口，并可能重新带回可见样式。
    if window_control::is_window_visible(hwnd) {
        win32_ext::set_window_visible(hwnd, false);
    }
    if let Err(error) = win32_ext::set_window_cloaked(hwnd, false) {
        warn!("编辑窗口停屏后解除首帧遮罩失败: {error}");
    }
    hide_and_restore_source(app);
}

/// 标题栏 X 关闭：脏 → 弹确认框拦截；干净 → 放行隐藏（返回流程同上）
pub fn window_close_requested(app: &App) {
    let Some(win) = app.editor.upgrade() else {
        return;
    };
    if win.get_is_dirty() {
        win.set_close_confirm_open(true);
        return;
    }
    close_editor(app, "titlebar_x");
}

pub fn delete_requested(app: &App) {
    let Some(session) = app.state.editor_session() else {
        return;
    };
    let armed = DELETE_ARMED.with(|slot| slot.get());
    if !armed {
        // 首次点击进入待确认态，3 秒未确认自动解除（对齐 useArmedConfirm）
        DELETE_ARMED.with(|slot| slot.set(true));
        let token = DELETE_TOKEN.with(|slot| {
            slot.set(slot.get() + 1);
            slot.get()
        });
        if let Some(win) = app.editor.upgrade() {
            win.set_delete_armed(true);
        }
        let app_cb = app.clone();
        slint::Timer::single_shot(Duration::from_millis(DELETE_ARM_TIMEOUT_MS), move || {
            if DELETE_TOKEN.with(|slot| slot.get()) != token {
                return;
            }
            DELETE_ARMED.with(|slot| slot.set(false));
            if let Some(win) = app_cb.editor.upgrade() {
                win.set_delete_armed(false);
            }
        });
        return;
    }

    DELETE_ARMED.with(|slot| slot.set(false));
    DELETE_TOKEN.with(|slot| slot.set(slot.get() + 1));
    if let Some(win) = app.editor.upgrade() {
        win.set_delete_armed(false);
    }
    match crate::undo_delete::delete(app, &session.item_id) {
        Ok(()) => {
            refresh_lists(app);
            close_editor(app, "deleted");
        }
        Err(error) => {
            warn!("删除条目失败: {error}");
            if let Some(win) = app.editor.upgrade() {
                win.set_notice_text("".into());
                win.set_error_text("删除失败，请重试".into());
            }
        }
    }
}

pub(super) fn reset_delete_arm(win: &EditorWindow) {
    DELETE_ARMED.with(|slot| slot.set(false));
    DELETE_TOKEN.with(|slot| slot.set(slot.get() + 1));
    win.set_delete_armed(false);
}
