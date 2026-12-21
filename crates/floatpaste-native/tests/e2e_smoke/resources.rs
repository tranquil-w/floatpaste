//! 在已完成鼠标上屏的隔离实例中取样，不访问日常进程。
use super::{onscreen_search_window, wait_until};
use floatpaste_core::platform::windows::single_instance::{
    signal_test_open_search, signal_test_search_escape,
};
use std::{
    os::windows::io::AsRawHandle,
    process::Child,
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{FILETIME, HANDLE},
    System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        Threading::{
            GetGuiResources, GetProcessHandleCount, GetProcessTimes, GR_GDIOBJECTS, GR_USEROBJECTS,
        },
    },
};

#[derive(Debug, Copy, Clone, Default)]
struct Usage {
    private_kib: i64,
    handles: i64,
    gdi: i64,
    user: i64,
}
impl Usage {
    fn growth(self, start: Self) -> Self {
        Self {
            private_kib: self.private_kib - start.private_kib,
            handles: self.handles - start.handles,
            gdi: self.gdi - start.gdi,
            user: self.user - start.user,
        }
    }
    // 粗粒度守卫用于发现明显的累积；保留有符号原值供跨报告比较。
    fn exceeds_budget(self) -> bool {
        self.private_kib > 32 * 1024 || self.handles > 32 || self.gdi > 8 || self.user > 8
    }
}

fn sample(child: &Child) -> (Usage, u64) {
    let process = HANDLE(child.as_raw_handle());
    let mut memory = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = std::mem::size_of_val(&memory) as u32;
    memory.cb = size;
    let mut handles = 0;
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    // Child 持有有效进程句柄，扩展计数器结构的首部与基础结构兼容。
    unsafe {
        K32GetProcessMemoryInfo(process, std::ptr::addr_of_mut!(memory).cast(), size)
            .ok()
            .expect("读取进程私有内存");
        GetProcessHandleCount(process, &mut handles).expect("读取进程句柄");
        GetProcessTimes(
            process,
            &mut FILETIME::default(),
            &mut FILETIME::default(),
            &mut kernel,
            &mut user,
        )
        .expect("读取进程 CPU 时间");
        let gdi = GetGuiResources(process, GR_GDIOBJECTS);
        let objects = GetGuiResources(process, GR_USEROBJECTS);
        assert!(
            objects > 0 && memory.PrivateUsage > 0 && handles > 0,
            "窗口进程资源样本无效"
        );
        (
            Usage {
                private_kib: (memory.PrivateUsage / 1024) as i64,
                handles: handles.into(),
                gdi: gdi.into(),
                user: objects.into(),
            },
            ticks(kernel) + ticks(user),
        )
    }
}

pub(super) fn verify(child: &Child, id: &str) {
    const ROUNDS: usize = 10;
    let cycle = || {
        assert!(signal_test_open_search(id));
        assert!(
            wait_until(Duration::from_secs(5), Duration::from_millis(20), || {
                onscreen_search_window(child.id()).is_some()
            }),
            "资源检测未打开搜索"
        );
        thread::sleep(Duration::from_millis(200));
        assert!(signal_test_search_escape(id));
        assert!(
            wait_until(Duration::from_secs(5), Duration::from_millis(20), || {
                onscreen_search_window(child.id()).is_none()
            }),
            "资源检测未关闭搜索"
        );
        // 覆盖前台看门狗的退出轮询。
        thread::sleep(Duration::from_millis(250));
    };
    cycle();
    let (before, _) = sample(child);
    for _ in 0..ROUNDS {
        cycle();
    }
    let (after, cpu) = sample(child);
    let now = Instant::now();
    thread::sleep(Duration::from_secs(2));
    let (_, end) = sample(child);
    let cpu_pct = (end - cpu) as f64 / 100_000.0 / now.elapsed().as_secs_f64();
    let d = after.growth(before);
    eprintln!("resource_benchmark scenario=search-cycle n={ROUNDS} private_kib={} growth_kib={} handles={} gdi={} user={} idle_cpu_pct={cpu_pct:.3}",after.private_kib,d.private_kib,d.handles,d.gdi,d.user);
    assert!(
        !d.exceeds_budget(),
        "搜索反复开关资源超限 {before:?} -> {after:?}"
    );
    assert!(cpu_pct <= 10.0, "空闲 CPU 超过单核 10%：{cpu_pct:.3}%");
}

#[test]
fn resource_limits_use_growth_not_process_size() {
    let base = Usage {
        private_kib: 100000,
        handles: 500,
        gdi: 80,
        user: 40,
    };
    assert!(!base.growth(base).exceeds_budget());
    assert!(!Usage::default().growth(base).exceeds_budget());
    for end in [
        Usage {
            private_kib: 132769,
            ..base
        },
        Usage {
            handles: 533,
            ..base
        },
        Usage { gdi: 89, ..base },
        Usage { user: 49, ..base },
    ] {
        assert!(end.growth(base).exceeds_budget());
    }
}
