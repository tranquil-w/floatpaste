//! 速贴与搜索共用的上屏执行流；窗口模块保留各自的会话与隐藏实现。
//!
//! 顺序：捕获快照 → 趁属主窗口存活发布 → 结束来源会话 → 后台等待 90ms
//! → 恢复目标焦点 → 等待 60ms 并核验序列号后注入 → 调度恢复 → mark_used。
//! 发布失败保留来源窗口；仅写剪贴板时不隐藏、不注入。等待不占串行门。
//! 例外：命名窗口确认（TextFile）时本进程持有前台，恢复目标须在收起
//! 命名窗前同步完成并等激活落地；普通速贴路径的目标始终持前台，
//! 后台盲还即可生效。

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use floatpaste_core::domain::clip_item::{ClipItemDetail, PasteMode, PasteOption, TextKind};
use floatpaste_core::domain::error::AppError;
use floatpaste_core::platform::windows::active_app::ActiveAppResolver;
use floatpaste_core::platform::windows::clipboard_formats::clipboard_sequence;
use floatpaste_core::platform::windows::elevation;
use floatpaste_core::platform::windows::shell_open;
use floatpaste_core::services::paste_support::{self, InjectionOutcome};
use floatpaste_core::services::text_file_storage::{automatic_file_name, TextFileDestination};
use tracing::{debug, info, warn};

use crate::app::App;
use crate::app_state::TargetSession;
use crate::{picker, search};

const RESTORE_DELAY: Duration = Duration::from_millis(90);
const INJECT_DELAY: Duration = Duration::from_millis(60);
static NEXT_PASTE_OPERATION_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// 每个来源窗口最多允许一份在途异步载荷读取，取消或结束会话时失效。
    static PENDING_LOAD: [Cell<Option<u64>>; 2] = const { [Cell::new(None), Cell::new(None)] };
}

fn source_slot(source: PasteSource) -> usize {
    match source {
        PasteSource::Picker => 0,
        PasteSource::Search => 1,
    }
}

fn has_pending_load(source: PasteSource) -> bool {
    PENDING_LOAD.with(|slots| slots[source_slot(source)].get().is_some())
}

fn set_pending_load(source: PasteSource, token: Option<u64>) {
    PENDING_LOAD.with(|slots| slots[source_slot(source)].set(token));
}

fn take_matching_pending(source: PasteSource, token: u64) -> bool {
    PENDING_LOAD.with(|slots| {
        let slot = &slots[source_slot(source)];
        if slot.get() == Some(token) {
            slot.set(None);
            true
        } else {
            false
        }
    })
}

pub(crate) fn cancel_pending(source: PasteSource) {
    set_pending_load(source, None);
}

fn should_continue_async_paste(
    app: &App,
    source: PasteSource,
    source_epoch: u64,
    privacy_generation: u64,
) -> bool {
    let core = app.core();
    if core.is_quitting()
        || core.session_locked()
        || core.privacy_generation() != privacy_generation
    {
        return false;
    }
    match source {
        PasteSource::Picker => {
            app.state.is_picker_active() && app.state.picker_session_epoch() == source_epoch
        }
        PasteSource::Search => {
            app.state.is_search_active() && app.state.search_session_epoch() == source_epoch
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PasteSource {
    Picker,
    Search,
}

#[derive(Debug, Clone, Copy)]
enum PasteOutcome {
    Injected,
    AdminPublished,
    ClipboardChanged,
    Failed(&'static str),
}

fn paste_target_requires_elevation(target_window_hwnd: Option<isize>) -> bool {
    let Some(target_hwnd) = target_window_hwnd else {
        return false;
    };
    !elevation::is_current_process_elevated() && elevation::is_window_process_elevated(target_hwnd)
}

fn notify_admin_target_once(app: &App, restore_clipboard: bool) {
    if app.state.mark_admin_target_notified() {
        crate::tray::notify_admin_target(restore_clipboard);
    }
}

/// 「打开所在文件夹」：不是剪贴板形态，不经发布与注入。在资源管理器中
/// 定位条目引用的第一个仍存在的路径（多选跨目录没有单一所在目录）；
/// 定位成功才收来源窗口，失败保留窗口并把错误交回调用方提示。资源
/// 管理器接管前台，不还原速贴呼出前的目标窗口。
fn reveal_item_location(
    app: &App,
    detail: &ClipItemDetail,
    source: PasteSource,
) -> Result<(), AppError> {
    let existing = first_existing_path(detail)?;
    shell_open::reveal_in_explorer(existing)?;
    hide_after_external_action(app, source);
    Ok(())
}

fn first_existing_path(detail: &ClipItemDetail) -> Result<&str, AppError> {
    let paths: Vec<&str> = match detail.r#type.as_str() {
        "file" => detail.file_paths.iter().map(String::as_str).collect(),
        "text"
            if floatpaste_core::services::text_kind::detect_text_kind(&detail.full_text)
                == TextKind::Path =>
        {
            detail.full_text.trim().lines().map(str::trim).collect()
        }
        _ => return Err(AppError::Message("条目不包含有效路径".into())),
    };
    for path in paths {
        // 访问被拒等读取错误必须保留，不能当成文件已删除。
        if std::path::Path::new(path).try_exists()? {
            return Ok(path);
        }
    }
    Err(AppError::Message("文件已被移动或删除".into()))
}

fn hide_after_external_action(app: &App, source: PasteSource) {
    match source {
        PasteSource::Picker if app.state.is_picker_active() => picker::dismiss(app, false),
        PasteSource::Search => search::hide(app, false),
        _ => {}
    }
}

/// 窗口层失败提示的统一文案：「打开所在文件夹」失败不是上屏失败，
/// 前缀按动作名区分，两窗口共用
pub(crate) fn failure_notice(mode: PasteMode, error: &AppError) -> String {
    let action = match mode {
        PasteMode::RevealInFolder => "打开所在文件夹失败",
        PasteMode::OpenInBrowser => "在浏览器中打开失败",
        _ => "上屏失败",
    };
    format!("{action}：{error}")
}

pub(crate) fn paste_item(
    app: &App,
    id: &str,
    option: PasteOption,
    source: PasteSource,
    force_naming: bool,
) -> Result<(), AppError> {
    if option.mode == PasteMode::TextFile
        && (force_naming || !app.core().current_settings()?.skip_text_file_naming)
    {
        return crate::text_file::open(app, id, option, source);
    }
    let destination = if option.mode == PasteMode::TextFile {
        let extension = app.core().repository.load_last_text_file_extension()?;
        let name = automatic_file_name(extension.as_deref().unwrap_or("txt")).map_err(|error| {
            AppError::Message(format!(
                "无法自动命名，请选择「命名后粘贴为文件…」：{error}"
            ))
        })?;
        Some(TextFileDestination::Temporary(name))
    } else {
        None
    };
    match paste_item_impl(app, id, option, source, destination.as_ref(), None) {
        Err(AppError::OperationCancelled) => Ok(()),
        result => result,
    }
}

/// 速贴与搜索常规单条上屏入口：后台线程执行只读数据库查询，回到事件循环
/// 校验会话代际与隐私代际后再趁属主窗口存活发布剪贴板与收窗。
pub(crate) fn start_paste_item(
    app: &App,
    id: &str,
    option: PasteOption,
    source: PasteSource,
    force_naming: bool,
) {
    if app.core().session_locked() || app.core().is_quitting() {
        return;
    }
    if option.mode == PasteMode::TextFile
        && (force_naming || !app.state.current_settings().skip_text_file_naming)
    {
        if let Err(error) = crate::text_file::open(app, id, option.clone(), source) {
            warn!(?source, "打开文本文件命名窗口失败: {error}");
            crate::tray::notify_failure(&failure_notice(option.mode, &error));
        }
        return;
    }
    if has_pending_load(source) {
        debug!(?source, "已有在途上屏读取，忽略重复触发");
        return;
    }
    let token = crate::app_state::next_session_id();
    set_pending_load(source, Some(token));
    let privacy_generation = app.core().privacy_generation();
    let source_epoch = match source {
        PasteSource::Picker => app.state.picker_session_epoch(),
        PasteSource::Search => app.state.search_session_epoch(),
    };
    let app_cb = app.clone();
    let core = app.core().clone();
    let id_owned = id.to_owned();
    let option_cb = option.clone();
    if let Err(error) = thread::Builder::new()
        .name("paste-load".into())
        .spawn(move || {
            let loaded = (|| {
                let destination = if option_cb.mode == PasteMode::TextFile {
                    let extension = core.repository.load_last_text_file_extension()?;
                    let name = automatic_file_name(extension.as_deref().unwrap_or("txt")).map_err(
                        |error| {
                            AppError::Message(format!(
                                "无法自动命名，请选择「命名后粘贴为文件…」：{error}"
                            ))
                        },
                    )?;
                    Some(TextFileDestination::Temporary(name))
                } else {
                    None
                };
                let detail = core.repository.get_item_for_paste(&id_owned)?;
                Ok::<_, AppError>((detail, destination))
            })();
            let _ = slint::invoke_from_event_loop(move || {
                if !take_matching_pending(source, token) {
                    return;
                }
                if !should_continue_async_paste(&app_cb, source, source_epoch, privacy_generation) {
                    info!(?source, source_epoch, "会话或隐私状态已变化，取消延迟上屏");
                    return;
                }
                let result = loaded.and_then(|(detail, destination)| {
                    execute_loaded_paste(
                        &app_cb,
                        detail,
                        option_cb.clone(),
                        source,
                        destination.as_ref(),
                        privacy_generation,
                        false,
                    )
                });
                match result {
                    Ok(()) | Err(AppError::OperationCancelled) => {}
                    Err(error) => {
                        warn!(?source, "粘贴失败: {error}");
                        crate::tray::notify_failure(&failure_notice(option_cb.mode, &error));
                    }
                }
            });
        })
    {
        set_pending_load(source, None);
        warn!(?source, "启动上屏读取线程失败，回退同步读取: {error}");
        if let Err(error) = paste_item(app, id, option.clone(), source, force_naming) {
            warn!(?source, "粘贴失败: {error}");
            crate::tray::notify_failure(&failure_notice(option.mode, &error));
        }
    }
}

pub(crate) fn paste_named_text_file(
    app: &App,
    id: &str,
    option: PasteOption,
    source: PasteSource,
    destination: &TextFileDestination,
    generation: u64,
    loaded_detail: Option<ClipItemDetail>,
) -> Result<(), AppError> {
    if app.core().session_locked() {
        info!(?source, "锁屏期间取消上屏");
        return Err(AppError::OperationCancelled);
    }
    let detail = match loaded_detail {
        Some(detail) => detail,
        None => app.core().repository.get_item_for_paste(id)?,
    };
    execute_loaded_paste(
        app,
        detail,
        option,
        source,
        Some(destination),
        generation,
        true,
    )
}

fn paste_item_impl(
    app: &App,
    id: &str,
    option: PasteOption,
    source: PasteSource,
    file: Option<&TextFileDestination>,
    naming_generation: Option<u64>,
) -> Result<(), AppError> {
    let privacy_generation = naming_generation.unwrap_or_else(|| app.core().privacy_generation());
    if app.core().session_locked() {
        info!(?source, "锁屏期间取消上屏");
        return Err(AppError::OperationCancelled);
    }
    let detail = app.core().repository.get_item_for_paste(id)?;
    execute_loaded_paste(
        app,
        detail,
        option,
        source,
        file,
        privacy_generation,
        naming_generation.is_some(),
    )
}

fn execute_loaded_paste(
    app: &App,
    detail: ClipItemDetail,
    option: PasteOption,
    source: PasteSource,
    file: Option<&TextFileDestination>,
    privacy_generation: u64,
    named: bool,
) -> Result<(), AppError> {
    if option.mode == PasteMode::RevealInFolder {
        return reveal_item_location(app, &detail, source);
    }
    if option.mode == PasteMode::OpenInBrowser {
        if detail.r#type != "text" {
            return Err(AppError::Message("只有链接文本可以在浏览器中打开".into()));
        }
        shell_open::open_url(&detail.full_text)?;
        hide_after_external_action(app, source);
        return Ok(());
    }
    publish(
        app,
        detail,
        option,
        source,
        file,
        privacy_generation,
        named,
        None,
    )
}

pub(crate) fn publish_batch(
    app: &App,
    detail: ClipItemDetail,
    generation: u64,
    ticket: crate::batch::Ticket,
) -> Result<(), AppError> {
    let option = PasteOption {
        restore_clipboard_after_paste: app.state.current_settings().restore_clipboard_after_paste,
        paste_to_target: true,
        mode: PasteMode::Original,
    };
    publish(
        app,
        detail,
        option,
        PasteSource::Search,
        None,
        generation,
        false,
        Some(ticket),
    )
}

#[allow(clippy::too_many_arguments)]
fn publish(
    app: &App,
    detail: ClipItemDetail,
    option: PasteOption,
    source: PasteSource,
    file: Option<&TextFileDestination>,
    privacy_generation: u64,
    named: bool,
    mut batch: Option<crate::batch::Ticket>,
) -> Result<(), AppError> {
    let id = detail.id.as_str();
    let (session, owner_hwnd) = match source {
        PasteSource::Picker => (
            app.state.picker_session(),
            app.state.picker_hwnd.load(Ordering::SeqCst),
        ),
        PasteSource::Search => {
            let session = app.state.search_session();
            (
                TargetSession {
                    session_id: session.session_id,
                    target_window_hwnd: session.target_window_hwnd,
                    target_focus_hwnd: None,
                },
                app.state.search_hwnd.load(Ordering::SeqCst),
            )
        }
    };
    // 命名窗口确认后会销毁；剪贴板及延迟恢复仍由常驻的来源窗口持有。
    let owner_hwnd = (owner_hwnd != 0).then_some(owner_hwnd);
    let admin_target =
        option.paste_to_target && paste_target_requires_elevation(session.target_window_hwnd);
    let operation_id = NEXT_PASTE_OPERATION_ID.fetch_add(1, Ordering::Relaxed);
    let operation_gate = paste_support::lock_paste_operation()?;
    let previous_clipboard = paste_support::capture_snapshot_if_needed(&option)?;
    let publication = if let Some(destination) = file {
        paste_support::publish_text_file_if_current(
            app.core(),
            &detail,
            destination,
            owner_hwnd,
            previous_clipboard.as_ref(),
            privacy_generation,
        )
    } else {
        paste_support::publish_item_if_current(
            app.core(),
            &detail,
            option.mode,
            owner_hwnd,
            previous_clipboard.as_ref(),
            Some(privacy_generation),
        )
    };
    let written_sequence = match publication {
        Err(AppError::OperationCancelled) => {
            info!(?source, operation_id, "隐私状态已变化，取消剪贴板发布");
            return Err(AppError::OperationCancelled);
        }
        result => result?,
    };
    drop(operation_gate);

    if admin_target {
        notify_admin_target_once(app, option.restore_clipboard_after_paste);
    }
    if !option.paste_to_target {
        app.core().repository.mark_used(id)?;
        return Ok(());
    }

    // 发布成功后才结束来源会话。搜索先恢复目标再停屏，速贴由后台恢复。
    // 命名窗口确认时本进程持前台，归还规则与顺序依据见
    // ActiveAppResolver::restore_foreground_settled——速贴来源此前只靠
    // 后台线程延迟盲还，是「粘贴为文件」偶现焦点恢复失败的根因；
    // 搜索来源已在 search::hide(true) 内完成同样动作。
    match source {
        PasteSource::Picker if named => {
            if let Some(target_hwnd) = session.target_window_hwnd {
                let settled = ActiveAppResolver::restore_foreground_settled(target_hwnd);
                debug!(
                    ?source,
                    session_id = session.session_id,
                    operation_id,
                    settled,
                    "命名上屏归还目标前台"
                );
            }
        }
        PasteSource::Picker if app.state.is_picker_active() => picker::dismiss(app, false),
        PasteSource::Search => search::hide(app, true),
        _ => {}
    }

    let core = app.core().clone();
    let app_for_result = app.clone();
    let ids = batch
        .as_ref()
        .map(|ticket| ticket.ids.clone())
        .unwrap_or_else(|| vec![id.to_owned()]);
    let session_id = session.session_id;
    let failure_hint = paste_support::paste_failure_hint(option.restore_clipboard_after_paste);
    thread::spawn(move || {
        let started = std::time::Instant::now();
        let outcome = match session.target_window_hwnd {
            Some(target_hwnd) => {
                thread::sleep(RESTORE_DELAY);
                if core.is_quitting() {
                    info!(
                        ?source,
                        session_id,
                        operation_id,
                        outcome = "quitting",
                        "退出时取消上屏"
                    );
                    return;
                }
                if core.session_locked() || core.privacy_generation() != privacy_generation {
                    info!(
                        ?source,
                        session_id, operation_id, "隐私状态已变化，取消上屏"
                    );
                    return;
                }
                if clipboard_sequence() != written_sequence {
                    info!(
                        ?source,
                        session_id,
                        operation_id,
                        outcome = "cancelled",
                        "剪贴板已变化，取消上屏"
                    );
                    return;
                }
                if ActiveAppResolver::restore_foreground_window_with_focus(
                    target_hwnd,
                    session.target_focus_hwnd,
                ) {
                    // 速贴的目标可能是挂起的搜索窗口，须回到事件循环恢复输入。
                    if source == PasteSource::Picker
                        && target_hwnd == app_for_result.state.search_hwnd.load(Ordering::SeqCst)
                    {
                        let app_for_resume = app_for_result.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            search::resume_input(&app_for_resume);
                        });
                    }
                    if admin_target {
                        PasteOutcome::AdminPublished
                    } else {
                        thread::sleep(INJECT_DELAY);
                        if core.is_quitting() {
                            info!(
                                ?source,
                                session_id,
                                operation_id,
                                outcome = "quitting",
                                "退出时取消上屏"
                            );
                            return;
                        }
                        match paste_support::trigger_ctrl_v_if_current(
                            &core,
                            privacy_generation,
                            written_sequence,
                            session_id,
                            operation_id,
                        ) {
                            Ok(InjectionOutcome::Injected) => PasteOutcome::Injected,
                            Ok(InjectionOutcome::ClipboardChanged) => {
                                PasteOutcome::ClipboardChanged
                            }
                            Ok(InjectionOutcome::PrivacyChanged) => {
                                info!(
                                    ?source,
                                    session_id, operation_id, "隐私状态已变化，取消上屏注入"
                                );
                                return;
                            }
                            Err(error) => {
                                warn!(?source, session_id, operation_id, error = %error, "上屏注入失败");
                                PasteOutcome::Failed("未能自动粘贴。")
                            }
                        }
                    }
                } else {
                    PasteOutcome::Failed("未能切回目标窗口。")
                }
            }
            None => PasteOutcome::Failed("未找到需要粘贴的窗口。"),
        };

        if core.session_locked() || core.privacy_generation() != privacy_generation {
            info!(
                ?source,
                session_id, operation_id, "隐私状态已变化，取消上屏后续操作"
            );
            return;
        }
        if let Some(snapshot) = previous_clipboard {
            if let Err(error) = paste_support::schedule_clipboard_restore(
                &core,
                snapshot,
                owner_hwnd,
                session_id,
                operation_id,
                written_sequence,
                privacy_generation,
            ) {
                warn!(?source, session_id, operation_id, error = %error, "上屏后安排剪贴板恢复失败");
            }
        }

        // 保留原有活动时间契约：恢复目标前取消不更新；进入后续尝试则更新，
        // 即使目标恢复/注入失败或在注入前最后一次核验时发现新复制。
        if let Some(ticket) = batch.as_mut() {
            ticket.completed = matches!(
                outcome,
                PasteOutcome::Injected | PasteOutcome::AdminPublished
            );
        }
        for id in ids {
            if let Err(error) = core.repository.mark_used(&id) {
                warn!(?source, session_id, operation_id, error = %error, "上屏后更新条目使用时间失败");
            }
        }
        let (status, failure) = match outcome {
            PasteOutcome::Injected => ("injected", None),
            PasteOutcome::AdminPublished => ("published_admin", None),
            PasteOutcome::ClipboardChanged => ("cancelled", None),
            PasteOutcome::Failed(reason) => ("failed", Some(reason)),
        };
        if let Some(reason) = failure {
            warn!(
                ?source,
                session_id,
                operation_id,
                outcome = status,
                reason,
                elapsed_ms = started.elapsed().as_millis(),
                "上屏流程失败"
            );
        } else {
            info!(
                ?source,
                session_id,
                operation_id,
                outcome = status,
                elapsed_ms = started.elapsed().as_millis(),
                "上屏流程完成"
            );
        }
        if let Err(error) = slint::invoke_from_event_loop(move || {
            if app_for_result.core().is_quitting() {
                return;
            }
            if let Some(message) = failure.filter(|_| !admin_target) {
                crate::tray::notify_failure(&format!("{message}{failure_hint}"));
            }
            if source == PasteSource::Picker {
                picker::notify_pasted(&app_for_result);
            }
        }) {
            warn!(?source, session_id, operation_id, error = %error, "上屏结果回传 UI 失败");
        }
    });

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use floatpaste_core::{
        repository::sqlite_repository::SqliteRepository,
        services::{history_service::HistoryService, image_storage::ImageStorage},
        state::CoreState,
    };

    #[test]
    fn path_actions_use_full_text_and_first_existing_path() {
        let dir = std::env::temp_dir().join(format!(
            "floatpaste-path-action-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let core = CoreState::new(
            SqliteRepository::new(&dir.join("db.sqlite")).unwrap(),
            ImageStorage::new(dir.clone()).unwrap(),
            Default::default(),
        );
        let target = dir.join("中文 😀.txt");
        std::fs::write(&target, "保留用户文件").unwrap();
        let target = target.to_str().unwrap();
        let text = format!(" {}\r\n  {target} \r\n", dir.join("missing.txt").display());
        let item = HistoryService::ingest_text(&core, &text, None)
            .unwrap()
            .unwrap();
        let mut detail = core.repository.get_item_for_paste(&item.id).unwrap();
        detail.content_preview = "摘要不得用作路径".into();
        assert_eq!(first_existing_path(&detail).unwrap(), target);
        detail.full_text = format!("{target}\n这不是路径");
        assert!(
            first_existing_path(&detail).is_err(),
            "混合正文不得部分打开"
        );
        detail.r#type = "file".into();
        detail.file_paths = vec![
            dir.join("missing.txt").to_string_lossy().into_owned(),
            target.into(),
        ];
        assert_eq!(first_existing_path(&detail).unwrap(), target);
        std::fs::remove_file(target).unwrap();
        assert!(first_existing_path(&detail)
            .unwrap_err()
            .to_string()
            .contains("移动或删除"));
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn async_paste_guard_rejects_stale_epoch_or_privacy_change() {
        let dir = std::env::temp_dir().join(format!(
            "floatpaste-async-guard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let core = CoreState::new(
            SqliteRepository::new(std::path::Path::new(":memory:")).unwrap(),
            ImageStorage::new(dir.clone()).unwrap(),
            Default::default(),
        );
        let app = App {
            state: std::sync::Arc::new(crate::app_state::SharedState::new(core)),
            picker: Default::default(),
            tooltip: Default::default(),
            tray_menu: Default::default(),
            search: Default::default(),
            editor: Default::default(),
            settings: Default::default(),
        };

        let picker_epoch = app.state.begin_picker_activation();
        let search_epoch = app.state.begin_search_activation();
        let privacy = app.core().privacy_generation();
        assert!(should_continue_async_paste(
            &app,
            PasteSource::Picker,
            picker_epoch,
            privacy
        ));
        assert!(should_continue_async_paste(
            &app,
            PasteSource::Search,
            search_epoch,
            privacy
        ));

        let next_picker_epoch = app.state.begin_picker_activation();
        assert!(!should_continue_async_paste(
            &app,
            PasteSource::Picker,
            picker_epoch,
            privacy
        ));
        assert!(should_continue_async_paste(
            &app,
            PasteSource::Picker,
            next_picker_epoch,
            privacy
        ));

        app.core().set_session_locked(true).unwrap();
        assert!(!should_continue_async_paste(
            &app,
            PasteSource::Picker,
            next_picker_epoch,
            privacy
        ));
        assert!(!should_continue_async_paste(
            &app,
            PasteSource::Search,
            search_epoch,
            privacy
        ));
        app.core().set_session_locked(false).unwrap();
        assert!(!should_continue_async_paste(
            &app,
            PasteSource::Picker,
            next_picker_epoch,
            privacy
        ));
        let new_privacy = app.core().privacy_generation();
        assert!(should_continue_async_paste(
            &app,
            PasteSource::Picker,
            next_picker_epoch,
            new_privacy
        ));

        app.state.end_picker_activation();
        assert!(!should_continue_async_paste(
            &app,
            PasteSource::Picker,
            next_picker_epoch,
            new_privacy
        ));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn async_paste_pending_prevents_reentry_and_releases_on_cancel() {
        cancel_pending(PasteSource::Picker);
        cancel_pending(PasteSource::Search);
        assert!(!has_pending_load(PasteSource::Picker));
        assert!(!has_pending_load(PasteSource::Search));

        set_pending_load(PasteSource::Picker, Some(10));
        assert!(has_pending_load(PasteSource::Picker));
        assert!(!has_pending_load(PasteSource::Search));
        assert!(!take_matching_pending(PasteSource::Picker, 9));
        assert!(has_pending_load(PasteSource::Picker));
        assert!(take_matching_pending(PasteSource::Picker, 10));
        assert!(!has_pending_load(PasteSource::Picker));

        set_pending_load(PasteSource::Search, Some(20));
        cancel_pending(PasteSource::Search);
        assert!(!has_pending_load(PasteSource::Search));
        assert!(!take_matching_pending(PasteSource::Search, 20));
    }
}
