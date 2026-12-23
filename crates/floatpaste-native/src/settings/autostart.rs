use super::*;

/// 自启任务同步的串行锁：并发触发的同步在锁上排队，醒来后重读最新设置，
/// 一次同步即收敛到最新期望
pub(super) static AUTOSTART_SYNC_LOCK: Mutex<()> = Mutex::new(());

/// 自启任务同步失败时回滚哪个开关：Launch=开机自启，Elevated=管理员启动
pub(super) enum AutostartError {
    Launch(String),
    Elevated(String),
}

impl std::fmt::Display for AutostartError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Launch(message) | Self::Elevated(message) => formatter.write_str(message),
        }
    }
}

/// 在后台线程把自启任务同步到设置期望的状态（行为逻辑：
/// 任务计划是开机自启的唯一载体，「开机自启」决定任务有无、「以管理员
/// 权限启动」决定任务 RunLevel，两开关独立互不牵动）。失败时异步回滚
/// 对应开关并提示。`allow_prompt`：缺 HIGHEST 任务时是否允许经 UAC 弹窗
/// 补装（启动期传 false，只记录留待用户改动设置时同步）。
pub fn spawn_autostart_sync(app: &App, allow_prompt: bool) {
    let app_cb = app.clone();
    std::thread::spawn(move || {
        // E2E 隔离钩子：自启同步操作的是真实系统的 Run 键与任务计划，
        // 不随 APPDATA 重定向隔离，被测实例必须整体跳过
        if std::env::var("FLOATPASTE_SKIP_AUTOSTART_SYNC").as_deref() == Ok("1") {
            return;
        }
        let _guard = AUTOSTART_SYNC_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let settings = app_cb.state.current_settings();
        if let Err(error) = sync_autostart_task(&settings, allow_prompt) {
            warn!("自启任务同步失败: {error}");
            let app = app_cb.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(win) = app.settings.upgrade() else {
                    return;
                };
                match &error {
                    AutostartError::Launch(message) => {
                        warn!("开机自启设置失败: {message}");
                        win.set_launch_on_startup(false);
                        win.set_elevated_status_text("开机自启设置失败，请稍后重试".into());
                    }
                    AutostartError::Elevated(message) => {
                        warn!("管理员自启设置失败: {message}");
                        win.set_always_run_elevated(false);
                        win.set_elevated_status_text("设置失败，请稍后重试".into());
                    }
                }
                // 回滚后的期望再落盘，保存后的联动会按回滚值收敛任务状态
                schedule_save(&app);
            });
        }
    });
}

/// 按设置同步自启任务（调用方须在后台线程；UAC 重入在此阻塞等待）
pub(super) fn sync_autostart_task(
    settings: &UserSetting,
    allow_prompt: bool,
) -> Result<(), AutostartError> {
    // Run 键自启已退役（载体统一为任务计划）：无条件清理存量条目
    let _ = startup::sync_run_entry(startup::RUN_ENTRY_NAME, None);

    let expected_arguments = if settings.silent_on_startup {
        "--silent".to_string()
    } else {
        String::new()
    };
    let snapshot =
        elevated_task::query().map_err(|error| AutostartError::Launch(error.to_string()))?;

    // 关自启 = 无任务（提权偏好保留，下次开启自启时按其生效）
    if !settings.launch_on_startup {
        if snapshot.present {
            elevated_task::uninstall()
                .map_err(|error| AutostartError::Launch(error.to_string()))?;
        }
        return Ok(());
    }
    // 普通自启 = LUA 任务；已是期望形态则不动（避免无谓重建）
    if !settings.always_run_elevated {
        if snapshot.present && !snapshot.highest && snapshot.arguments == expected_arguments {
            return Ok(());
        }
        return install_autostart_task(&expected_arguments, false)
            .map_err(|error| AutostartError::Launch(error.to_string()));
    }
    // 提权自启 = HIGHEST 任务
    if snapshot.present && snapshot.highest && snapshot.arguments == expected_arguments {
        return Ok(());
    }
    if elevation::is_current_process_elevated() {
        return install_autostart_task(&expected_arguments, true)
            .map_err(|error| AutostartError::Elevated(error.to_string()));
    }
    if !allow_prompt {
        info!("管理员自启任务待确认（需 UAC），跳过启动期同步");
        return Ok(());
    }
    let mut arguments = launch_mode::SETUP_ELEVATED_AUTOSTART_ARG.to_string();
    if !expected_arguments.is_empty() {
        arguments.push(' ');
        arguments.push_str(&expected_arguments);
    }
    let exe =
        std::env::current_exe().map_err(|error| AutostartError::Elevated(error.to_string()))?;
    let code = elevation::run_elevated_and_wait(&exe.to_string_lossy(), &arguments)
        .map_err(|error| AutostartError::Elevated(error.to_string()))?;
    if code != 0 {
        return Err(AutostartError::Elevated(format!(
            "任务计划操作未完成（退出码 {code}）"
        )));
    }
    Ok(())
}

pub(super) fn install_autostart_task(arguments: &str, highest: bool) -> Result<(), AppError> {
    let exe = std::env::current_exe()?;
    elevated_task::install(&exe.to_string_lossy(), arguments, highest)
}
