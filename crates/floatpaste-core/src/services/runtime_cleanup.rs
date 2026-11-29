//! 运行产物清理：应用退出后由辅助进程按计划删除产物目录，不跟随重解析点，
//! 结果写入报告文件供重启后的实例展示。
//!
//! 执行契约：数据目录（数据库及旁车、设置、图片、文本附件、日志）必须最后
//! 删除；旧版本数据目录删除失败时中止数据目录删除，避免重启后旧数据经
//! 迁移逻辑重新迁入。日志回退目录失败只残留旧日志，不影响其余项。
use std::{
    fs::{self},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::domain::error::AppError;

/// 产物类别；序号即删除顺序（旧目录 → 回退日志 → 数据目录）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CleanupTargetKind {
    LegacyData,
    FallbackLogs,
    Data,
}

impl CleanupTargetKind {
    /// 报告与确认框使用的稳定标识。
    pub fn label(self) -> &'static str {
        match self {
            Self::LegacyData => "legacy-data",
            Self::FallbackLogs => "fallback-logs",
            Self::Data => "data",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanupTarget {
    pub path: PathBuf,
    pub kind: CleanupTargetKind,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CleanupPlan {
    pub targets: Vec<CleanupTarget>,
    pub report_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanupItemResult {
    pub path: String,
    pub kind: String,
    pub removed: bool,
    pub error: Option<String>,
}

impl CleanupItemResult {
    /// 汇总给用户的一句说明；空表示全部清理完成。
    pub fn failure_summary(results: &[CleanupItemResult]) -> Option<String> {
        let failures = results.iter().filter(|item| !item.removed);
        let mut message = String::new();
        for item in failures {
            if !message.is_empty() {
                message.push('；');
            }
            message.push_str(&match &item.error {
                Some(error) => format!("{}（{error}）", item.path),
                None => item.path.clone(),
            });
        }
        (!message.is_empty()).then_some(message)
    }
}

/// 写计划文件；调用方写成功后才允许启动辅助进程。
pub fn write_plan(path: &Path, plan: &CleanupPlan) -> Result<(), AppError> {
    let encoded = serde_json::to_vec(plan)?;
    fs::write(path, encoded)?;
    Ok(())
}

/// 读取计划文件；解析失败按错误返回，辅助进程不得猜测目录。
pub fn read_plan(path: &Path) -> Result<CleanupPlan, AppError> {
    let encoded = fs::read(path)?;
    Ok(serde_json::from_slice(&encoded)?)
}

/// 写报告文件；辅助进程在删除动作结束后调用，失败时只留 stderr 痕迹
/// （报告写不出时重启实例读不到报告，按无报告处理）。
pub fn write_report(path: &Path, results: &[CleanupItemResult]) -> Result<(), AppError> {
    let encoded = serde_json::to_vec(results)?;
    fs::write(path, encoded)?;
    Ok(())
}

/// 读取报告文件；路径或内容不可读时返回错误，调用方不展示气泡。
pub fn read_report(path: &Path) -> Result<Vec<CleanupItemResult>, AppError> {
    let encoded = fs::read(path)?;
    Ok(serde_json::from_slice(&encoded)?)
}

/// 按类别顺序执行清理。全部目录删除完成后才写报告；旧版本数据目录删除
/// 失败时数据目录标记跳过（保留原状），其余失败不影响后续项。
pub fn execute(plan: &CleanupPlan) -> Vec<CleanupItemResult> {
    let mut ordered = plan.targets.clone();
    ordered.sort_by_key(|target| match target.kind {
        CleanupTargetKind::LegacyData => 0,
        CleanupTargetKind::FallbackLogs => 1,
        CleanupTargetKind::Data => 2,
    });

    let mut results = Vec::with_capacity(ordered.len());
    let mut preserve_data = false;
    for target in ordered {
        if preserve_data && target.kind == CleanupTargetKind::Data {
            results.push(CleanupItemResult {
                path: target.path.to_string_lossy().into_owned(),
                kind: target.kind.label().into(),
                removed: false,
                error: Some(
                    "旧版本数据目录未能清理，已保留数据目录，避免旧数据在下次启动重新迁入".into(),
                ),
            });
            continue;
        }
        // 瞬时占用（旧实例句柄尚未完全释放等）按短间隔重试，仍失败才落报告
        let mut outcome = Err(AppError::Message("清理未执行".into()));
        for attempt in 0..3 {
            outcome = remove_tree_no_reparse(&target.path);
            if outcome.is_ok() {
                break;
            }
            if attempt < 2 {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
        let removed = outcome.is_ok();
        if !removed && target.kind == CleanupTargetKind::LegacyData {
            preserve_data = true;
        }
        results.push(CleanupItemResult {
            path: target.path.to_string_lossy().into_owned(),
            kind: target.kind.label().into(),
            removed,
            error: outcome.err().map(|error| error.to_string()),
        });
    }
    results
}

/// 受限递归删除：任何一层遇到重解析点（符号链接、挂载点）只移除链接
/// 本身，不进入其目标；顶层必须是普通目录或已不存在。
fn remove_tree_no_reparse(path: &Path) -> Result<(), AppError> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if !metadata.is_dir() {
            return Err(AppError::Message(format!(
                "清理目标不是目录：{}",
                path.display()
            )));
        }
        if metadata.file_attributes() & 0x400 != 0 {
            // 顶层已被替换为链接：移除链接本身即达成清理，不跟随。
            fs::remove_dir(path)?;
            return Ok(());
        }
        remove_children(path)?;
        fs::remove_dir(path)?;
    }
    // 已不存在的目标按清理成功处理（占用失败后的重试路径依赖该语义）。
    Ok(())
}

fn remove_children(dir: &Path) -> Result<(), AppError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let entry_path = entry.path();
        let metadata = fs::symlink_metadata(&entry_path)?;
        if metadata.file_attributes() & 0x400 != 0 {
            // 链接类条目（符号链接、junction）只移除自身，不跟随目标；按
            // 原始属性的目录位选删除 API——std 把链接类 is_dir 判为 false
            if metadata.file_attributes() & 0x10 != 0 {
                fs::remove_dir(&entry_path)?;
            } else {
                fs::remove_file(&entry_path)?;
            }
            continue;
        }
        if metadata.is_dir() {
            remove_children(&entry_path)?;
            fs::remove_dir(&entry_path)?;
        } else {
            fs::remove_file(&entry_path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn unique_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "floatpaste-cleanup-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn plan_and_report_round_trip_preserve_paths_and_kinds() {
        let dir = unique_dir("protocol");
        let plan_path = dir.join("plan.json");
        let report_path = dir.join("report.json");
        let plan = CleanupPlan {
            targets: vec![
                CleanupTarget {
                    path: dir.join("旧目录"),
                    kind: CleanupTargetKind::LegacyData,
                },
                CleanupTarget {
                    path: dir.join("数据"),
                    kind: CleanupTargetKind::Data,
                },
            ],
            report_path: report_path.clone(),
        };
        write_plan(&plan_path, &plan).unwrap();
        let parsed = read_plan(&plan_path).unwrap();
        assert_eq!(parsed.targets.len(), 2);
        assert_eq!(parsed.targets[0].kind, CleanupTargetKind::LegacyData);
        assert_eq!(parsed.report_path, report_path);

        let results = vec![CleanupItemResult {
            path: r"D:\数据".into(),
            kind: "data".into(),
            removed: false,
            error: Some("被占用".into()),
        }];
        write_report(&report_path, &results).unwrap();
        let loaded = read_report(&report_path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].error.as_deref(), Some("被占用"));
        assert_eq!(
            CleanupItemResult::failure_summary(&loaded).as_deref(),
            Some(r"D:\数据（被占用）")
        );
        let ok = vec![CleanupItemResult {
            path: r"D:\数据".into(),
            kind: "data".into(),
            removed: true,
            error: None,
        }];
        assert_eq!(CleanupItemResult::failure_summary(&ok), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn execute_removes_nested_content_and_orders_targets_before_data() {
        let dir = unique_dir("execute");
        let legacy = dir.join("com.floatpaste");
        let fallback = dir.join("FloatPaste");
        let data = dir.join("floatpaste");
        for root in [&legacy, &fallback, &data] {
            fs::create_dir_all(root.join("logs/深/层")).unwrap();
            fs::write(root.join("logs/深/层/a.log"), "a").unwrap();
            fs::write(root.join("floatpaste.db"), "db").unwrap();
        }
        let plan = CleanupPlan {
            // 故意乱序传入，执行必须仍按 旧目录 → 回退日志 → 数据目录。
            targets: vec![
                CleanupTarget {
                    path: data.clone(),
                    kind: CleanupTargetKind::Data,
                },
                CleanupTarget {
                    path: legacy.clone(),
                    kind: CleanupTargetKind::LegacyData,
                },
                CleanupTarget {
                    path: fallback.clone(),
                    kind: CleanupTargetKind::FallbackLogs,
                },
            ],
            report_path: dir.join("report.json"),
        };
        let results = execute(&plan);
        assert_eq!(results.len(), 3);
        assert!(results
            .iter()
            .all(|item| item.removed && item.error.is_none()));
        assert_eq!(results[0].kind, "legacy-data");
        assert_eq!(results[2].kind, "data");
        assert!(!legacy.exists() && !fallback.exists() && !data.exists());

        // 已不存在的目标按清理成功处理。
        let results = execute(&plan);
        assert!(results.iter().all(|item| item.removed));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn legacy_failure_preserves_data_directory_in_report() {
        let dir = unique_dir("abort");
        let legacy = dir.join("com.floatpaste");
        let data = dir.join("floatpaste");
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("floatpaste.db"), "保留").unwrap();
        // 用非目录路径替换旧目录目标，制造顶层拒绝（模拟占用失败）。
        let legacy_file = dir.join("com.floatpaste.file");
        fs::write(&legacy_file, "x").unwrap();

        let plan = CleanupPlan {
            targets: vec![
                CleanupTarget {
                    path: legacy_file.clone(),
                    kind: CleanupTargetKind::LegacyData,
                },
                CleanupTarget {
                    path: data.clone(),
                    kind: CleanupTargetKind::Data,
                },
            ],
            report_path: dir.join("report.json"),
        };
        let results = execute(&plan);
        assert!(!results[0].removed);
        assert!(!results[1].removed);
        assert!(results[1].error.as_deref().unwrap().contains("重新迁入"));
        assert!(data.join("floatpaste.db").exists());
        assert!(legacy_file.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reparse_entries_are_removed_without_following_targets() {
        let dir = unique_dir("reparse");
        let data = dir.join("floatpaste");
        let outside = dir.join("外部数据");
        fs::create_dir_all(data.join("images")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("用户文件.txt"), "保留").unwrap();

        // 目录重解析点：junction 不需要特权，指向外部目录。
        let junction = data.join("images-link");
        let code = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .status()
            .unwrap();
        assert!(code.success(), "mklink /J 应可用");
        assert!(junction.join("用户文件.txt").exists());

        let plan = CleanupPlan {
            targets: vec![CleanupTarget {
                path: data.clone(),
                kind: CleanupTargetKind::Data,
            }],
            report_path: dir.join("report.json"),
        };
        let results = execute(&plan);
        assert!(results.iter().all(|item| item.removed), "{results:?}");
        assert!(!data.exists());
        // 链接已随树移除，但目标目录内容必须原样保留。
        assert_eq!(
            fs::read_to_string(outside.join("用户文件.txt")).unwrap(),
            "保留"
        );

        fs::remove_dir_all(&dir).unwrap();
    }
}
