use super::*;

/// 暂停必须立即生效，并且不被其他草稿中的快捷键冲突阻塞。
pub(crate) fn set_monitoring_paused(app: &App, paused: bool) {
    save_monitoring_pause(app, paused, None);
}

pub(super) fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(super) fn remaining_minutes(until: Option<u64>) -> i32 {
    until
        .map(|end| {
            end.saturating_sub(now_seconds())
                .div_ceil(60)
                .min(i32::MAX as u64) as i32
        })
        .unwrap_or(0)
}

/// 启动时和定时器唤醒时复核持久化截止时间。休眠、重启不延长暂停。
pub(crate) fn resume_pause_timer(app: &App) {
    PAUSE_TIMER.with(|slot| *slot.borrow_mut() = None);
    let settings = app.state.current_settings();
    let Some(until) = settings
        .pause_until_unix
        .filter(|_| settings.pause_monitoring)
    else {
        return;
    };
    let remaining = until.saturating_sub(now_seconds());
    if remaining == 0 {
        save_monitoring_pause(app, false, None);
        return;
    }
    if let Some(win) = app.settings.upgrade() {
        win.set_pause_remaining(remaining_minutes(Some(until)));
    }
    let app = app.clone();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::SingleShot,
        Duration::from_secs(remaining.min(30)),
        move || resume_pause_timer(&app),
    );
    PAUSE_TIMER.with(|slot| *slot.borrow_mut() = Some(timer));
}

pub(super) fn save_monitoring_pause(app: &App, paused: bool, until: Option<u64>) {
    let result = app.core().current_settings().and_then(|mut settings| {
        settings.pause_monitoring = paused;
        settings.pause_until_unix = until;
        app.core().update_settings(settings)
    });
    match result {
        Ok(saved) => {
            if let Some(win) = app.settings.upgrade() {
                win.set_pause_monitoring(saved.pause_monitoring);
                win.set_pause_remaining(remaining_minutes(saved.pause_until_unix));
            }
            SAVED.with(|slot| {
                if let Some(settings) = slot.borrow_mut().as_mut() {
                    settings.pause_monitoring = saved.pause_monitoring;
                    settings.pause_until_unix = saved.pause_until_unix;
                }
            });
            crate::picker::refresh_copy(app);
            crate::search::refresh_copy(app);
            crate::tray::update_monitoring_state(saved.pause_monitoring);
            crate::tray_menu::refresh_monitoring(app, &saved);
            resume_pause_timer(app);
            info!(
                pause_monitoring = saved.pause_monitoring,
                "监听状态已立即保存"
            );
        }
        Err(error) => {
            warn!(error = %error, "切换监听失败");
            if let Some(win) = app.settings.upgrade() {
                let current = app.state.current_settings();
                win.set_pause_monitoring(current.pause_monitoring);
                win.set_pause_remaining(remaining_minutes(current.pause_until_unix));
                win.set_privacy_notice("切换监听失败，请重试。".into());
            }
            crate::tray::notify_failure("切换监听失败，请重试。");
        }
    }
}

pub(super) fn request_clear_history(app: &App) {
    if let Some(win) = app.settings.upgrade() {
        if crate::editor::editor_is_active(app) {
            win.set_privacy_notice("请先保存或放弃编辑并关闭编辑窗口，再清除历史。".into());
            return;
        }
        if !win.get_clear_history_busy() {
            win.set_clear_history_dialog_open(true);
        }
    }
}

pub(super) fn clear_history(app: &App) {
    let Some(win) = app.settings.upgrade() else {
        return;
    };
    if !win.get_clear_history_dialog_open()
        || win.get_clear_history_busy()
        || crate::editor::editor_is_active(app)
    {
        return;
    }
    win.set_clear_history_busy(true);
    let app = app.clone();
    std::thread::spawn(move || {
        let generation = app.core().privacy_generation();
        let result =
            floatpaste_core::services::clip_service::ClipService::clear_history(app.core());
        let _ = slint::invoke_from_event_loop(move || {
            if app.core().privacy_generation() != generation {
                crate::picker::discard_history_view(&app);
                crate::search::discard_history_view(&app);
                crate::editor::discard_history_view(&app);
                crate::text_file::close(false);
                crate::undo_delete::clear(&app);
                crate::thumbnails::clear();
                crate::tooltip::discard_history_view(&app);
            }
            let Some(win) = app.settings.upgrade() else {
                return;
            };
            win.set_clear_history_busy(false);
            win.set_clear_history_dialog_open(false);
            match result {
                Ok(result) => {
                    let mut message =
                        "历史已清除，设置、系统剪贴板及用户源文件已保留。".to_string();
                    if result.pending_images > 0 {
                        message.push_str(&format!(
                            "仍有 {} 个应用图片待重试清理。",
                            result.pending_images
                        ));
                    }
                    if result.pending_text_files > 0 {
                        message.push_str(&format!(
                            "仍有 {} 组文本附件待清理，可重试清除历史。",
                            result.pending_text_files
                        ));
                    }
                    if !result.storage_compacted {
                        message.push_str("数据库压缩未完成；不影响历史移除。 ");
                    }
                    win.set_privacy_notice(message.into());
                }
                Err(error) => {
                    warn!(error = %error, "清除历史未全部完成");
                    win.set_privacy_notice("清除未全部完成，请重试；图片清理任务会保留。".into());
                }
            }
            reload_tags(&app, &win);
        });
    });
}

pub(super) fn request_cleanup_products(app: &App) {
    let Some(win) = app.settings.upgrade() else {
        return;
    };
    if crate::editor::editor_is_active(app) {
        win.set_privacy_notice("请先保存或放弃编辑并关闭编辑窗口，再清理运行产物。".into());
        return;
    }
    if win.get_clear_history_busy() {
        win.set_privacy_notice("正在清除历史，请等清除完成后再清理运行产物。".into());
        return;
    }
    if win.get_cleanup_busy() {
        return;
    }
    match crate::system::cleanup_targets() {
        Ok(targets) => {
            win.set_cleanup_targets_text(format_cleanup_targets(&targets).into());
            win.set_cleanup_dialog_open(true);
        }
        Err(error) => {
            warn!(error = %error, "解析运行产物位置失败");
            win.set_privacy_notice("无法解析运行产物位置，请重试。".into());
        }
    }
}

pub(super) fn confirm_cleanup_products(app: &App) {
    let Some(win) = app.settings.upgrade() else {
        return;
    };
    if !win.get_cleanup_dialog_open()
        || win.get_cleanup_busy()
        || crate::editor::editor_is_active(app)
    {
        return;
    }
    win.set_cleanup_busy(true);
    match start_cleanup() {
        Ok(()) => {
            info!("清理运行产物已确认，退出当前实例交由清理辅助进程接管");
            // 走托盘退出相同的收尾：main 在事件循环退出后停监听、停热键
            app.state.core.begin_quit();
            let _ = slint::quit_event_loop();
        }
        Err(error) => {
            warn!(error = %error, "启动清理辅助进程失败");
            win.set_cleanup_busy(false);
            win.set_cleanup_dialog_open(false);
            win.set_privacy_notice("未能启动清理，本实例未退出，请重试。".into());
        }
    }
}

/// 构建清理计划并启动脱离的辅助进程；本实例随后退出，由辅助进程等待
/// 互斥量释放后删除产物目录并重启主程序。
pub(super) fn start_cleanup() -> Result<(), AppError> {
    use floatpaste_core::launch_mode;
    use floatpaste_core::services::runtime_cleanup::{self, CleanupPlan};

    let targets = crate::system::cleanup_targets()?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| AppError::Message(error.to_string()))?
        .as_millis();
    let temp = std::env::temp_dir();
    let plan_path = temp.join(format!(
        "floatpaste-cleanup-plan-{}-{stamp}.json",
        std::process::id()
    ));
    let report_path = temp.join(format!(
        "floatpaste-cleanup-report-{}-{stamp}.json",
        std::process::id()
    ));
    let plan = CleanupPlan {
        targets,
        report_path,
    };
    runtime_cleanup::write_plan(&plan_path, &plan)?;
    let executable = std::env::current_exe()?;
    let spawn_result = std::process::Command::new(executable)
        .arg(launch_mode::CLEANUP_RUN_ARG)
        .arg(&plan_path)
        .arg(std::process::id().to_string())
        .spawn();
    if let Err(error) = spawn_result {
        // 本实例留在运行中：不留孤儿计划文件，报告错误回弹 UI
        let _ = std::fs::remove_file(&plan_path);
        return Err(AppError::from(error));
    }
    info!(plan = %plan_path.display(), "清理辅助进程已启动");
    Ok(())
}

/// 确认框正文：逐行列出实际将删除的位置与内容说明
pub(super) fn format_cleanup_targets(
    targets: &[floatpaste_core::services::runtime_cleanup::CleanupTarget],
) -> String {
    targets
        .iter()
        .map(|target| {
            let note = match target.kind {
                floatpaste_core::services::runtime_cleanup::CleanupTargetKind::LegacyData => {
                    "（旧版本数据目录；不清理会在下次启动重新迁入）"
                }
                floatpaste_core::services::runtime_cleanup::CleanupTargetKind::FallbackLogs => {
                    "（主数据目录不可用时的日志回退位置）"
                }
                floatpaste_core::services::runtime_cleanup::CleanupTargetKind::Data => {
                    "（历史数据库、设置、图片、文本附件、日志）"
                }
            };
            format!("- {}{note}", target.path.display())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// E2E 驱动：合并请求与确认，走设置页同一条回调路径（确认框交互本身
/// 依赖真实点击，自动化经此入口覆盖后续全链路）
pub(crate) fn run_cleanup_products_for_test(app: &App) {
    request_cleanup_products(app);
    confirm_cleanup_products(app);
}
