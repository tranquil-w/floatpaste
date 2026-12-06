//! 桌面测试的前置拦截。L2 入口、L3 冒烟与交互延迟测试会读写系统剪贴板、
//! 抢占前台并发送键鼠输入，只允许在 Windows Sandbox 或显式放行的隔离会话里运行。

fn is_allowed(username: Option<&str>, host_opt_in: Option<&str>) -> bool {
    username.is_some_and(|name| name.eq_ignore_ascii_case("WDAGUtilityAccount"))
        || host_opt_in == Some("1")
}

pub(crate) fn assert_allowed(stage: &str) {
    let username = std::env::var("USERNAME").ok();
    let host_opt_in = std::env::var("FLOATPASTE_ALLOW_HOST_DESKTOP_TESTS").ok();
    if !is_allowed(username.as_deref(), host_opt_in.as_deref()) {
        panic!(
            "{stage} 已拦截。此测试会读写系统剪贴板、抢占前台、发送键鼠输入。\n\
             完整检查：pwsh -NoProfile -File scripts/check.ps1\n\
             只跑桌面测试：powershell -NoProfile -File .\\scripts\\test-sandbox.ps1\n\
             在隔离的 Windows 会话直接运行时，设置 FLOATPASTE_ALLOW_HOST_DESKTOP_TESTS=1，\
             使用统一检查入口时传入 -NoSandbox。"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::is_allowed;

    #[test]
    fn allows_sandbox_username_ignoring_case() {
        assert!(is_allowed(Some("WDAGUtilityAccount"), None));
        assert!(is_allowed(Some("wdagutilityaccount"), None));
    }

    #[test]
    fn allows_explicit_host_opt_in() {
        assert!(is_allowed(Some("developer"), Some("1")));
    }

    #[test]
    fn rejects_missing_or_invalid_host_opt_in() {
        assert!(!is_allowed(Some("developer"), None));
        assert!(!is_allowed(Some("developer"), Some("true")));
        assert!(!is_allowed(None, None));
    }
}
