//! 文本上屏生成的附件缓存；独立 UUID 目录避免同名覆盖，发布后保留七天。
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use uuid::Uuid;
use windows::{
    core::PCWSTR,
    Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVE_FILE_FLAGS},
};

use crate::domain::error::AppError;

const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Debug, PartialEq, Eq)]
pub enum TextFileDestination {
    Temporary(String),
    Selected(PathBuf),
}

impl TextFileDestination {
    pub fn parse(value: &str) -> Result<Self, AppError> {
        use std::path::{Component, Prefix};

        if !value.contains(['/', '\\', ':']) {
            return Ok(Self::Temporary(normalize_file_name(value)?));
        }
        let path = Path::new(value);
        if !path.is_absolute()
            || !matches!(path.components().next(), Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::UNC(_, _)))
            || value
                .split(['/', '\\'])
                .any(|part| matches!(part, "." | ".."))
            || path.components().any(|part| {
                matches!(part, Component::Normal(name)
                if name.to_string_lossy().contains([':', '\0']))
            })
        {
            return Err(AppError::Message(
                "请输入文件名或完整路径，例如 D:\\笔记\\文本.txt。".into(),
            ));
        }
        let leaf = value.rsplit(['/', '\\']).next().unwrap_or_default();
        let name = normalize_file_name(
            path.file_name()
                .and_then(|name| name.to_str())
                .filter(|name| *name == leaf)
                .unwrap_or_default(),
        )?;
        Ok(Self::Selected(path.with_file_name(name)))
    }
}

pub fn automatic_file_name(extension: &str) -> Result<String, AppError> {
    normalize_file_name(&format!("文本-{}.{extension}", Uuid::new_v4()))
}

/// 先在同目录写完整文件，再移动到目标；无覆盖授权时由系统拒绝同名竞争。
pub fn save_selected_file(path: &Path, text: &str, overwrite: bool) -> Result<(), AppError> {
    use std::os::windows::ffi::OsStrExt;

    super::input_limits::validate_text(text)?;
    let tmp = path.with_file_name(format!(".floatpaste-{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| {
        let encode = |path: &Path| {
            path.as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>()
        };
        let from = encode(&tmp);
        let to = encode(path);
        let flags = if overwrite {
            MOVEFILE_REPLACE_EXISTING
        } else {
            MOVE_FILE_FLAGS(0)
        };
        // 同目录移动无需跨卷回退，失败时原目标保持原样。
        unsafe { MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), flags) }
            .map_err(|error| std::io::Error::from_raw_os_error(error.code().0 & 0xffff))
    });
    if let Err(error) = result {
        if let Err(cleanup) = fs::remove_file(&tmp) {
            tracing::warn!(error = %cleanup, "清理未完成的文本附件失败");
        }
        return Err(error.into());
    }
    Ok(())
}

pub fn normalize_file_name(name: &str) -> Result<String, AppError> {
    let invalid =
        || AppError::Message("请输入有效文件名，不能包含路径、控制字符或 Windows 保留名称".into());
    if name.is_empty()
        || name.trim().is_empty()
        || name.ends_with([' ', '.'])
        || name
            .chars()
            .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
    {
        return Err(invalid());
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    }) {
        return Err(invalid());
    }
    let result = if Path::new(name).extension().is_none() {
        format!("{name}.txt")
    } else {
        name.to_string()
    };
    if result.encode_utf16().count() > 255 {
        return Err(AppError::Message(
            "文件名过长，请缩短到 255 个 UTF-16 码元以内".into(),
        ));
    }
    Ok(result)
}

#[derive(Clone)]
pub struct TextFileStorage {
    root: PathBuf,
    gate: Arc<Mutex<()>>,
}

impl TextFileStorage {
    pub(crate) fn new(base: &Path) -> Self {
        Self {
            root: base.join("text-files"),
            gate: Arc::default(),
        }
    }

    pub fn create(&self, name: &str, text: &str) -> Result<PathBuf, AppError> {
        let name = normalize_file_name(name)?;
        super::input_limits::validate_text(text)?;
        let _gate = self.gate.lock()?;
        fs::create_dir_all(&self.root)?;
        real_directory(&self.root)?;
        let dir = self.root.join(Uuid::new_v4().to_string());
        fs::create_dir(&dir)?;
        let path = dir.join(name);
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            file.write_all(text.as_bytes())?;
            file.flush()?;
            Ok::<_, AppError>(())
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&path);
            let _ = fs::remove_dir(&dir);
            return Err(error);
        }
        Ok(path)
    }

    /// 仅撤销本次未能发布的附件，不触及用户选定的路径。
    pub fn discard(&self, path: &Path) -> Result<(), AppError> {
        let _gate = self.gate.lock()?;
        let dir = path
            .parent()
            .filter(|dir| dir.parent() == Some(self.root.as_path()))
            .ok_or_else(|| AppError::Message("拒绝清理非应用附件路径".into()))?;
        self.remove_directory(dir)
    }

    /// 清除历史时清空；日常清理只回收超过七天的附件。失败项留待下轮重试。
    pub fn cleanup(&self, all: bool) -> Result<usize, AppError> {
        self.cleanup_at(all, SystemTime::now())
    }

    fn cleanup_at(&self, all: bool, now: SystemTime) -> Result<usize, AppError> {
        let _gate = self.gate.lock()?;
        if !self.root.try_exists()? {
            return Ok(0);
        }
        real_directory(&self.root)?;
        let mut pending = 0;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if Uuid::parse_str(&entry.file_name().to_string_lossy()).is_err() {
                continue;
            }
            let result = (|| {
                let metadata = real_directory(&entry.path())?;
                if all || now.duration_since(metadata.modified()?).unwrap_or_default() >= RETENTION
                {
                    self.remove_directory(&entry.path())?;
                }
                Ok::<_, AppError>(())
            })();
            if let Err(error) = result {
                pending += 1;
                tracing::warn!(error = %error, "应用文本附件清理失败，将于下轮重试");
            }
        }
        Ok(pending)
    }

    fn remove_directory(&self, dir: &Path) -> Result<(), AppError> {
        real_directory(&self.root)?;
        real_directory(dir)?;
        if dir.parent() != Some(self.root.as_path())
            || dir
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| Uuid::parse_str(s).ok())
                .is_none()
        {
            return Err(AppError::Message("拒绝清理非应用附件目录".into()));
        }
        // 不递归、不跟随重解析点；目录内只允许本功能生成的普通文件。
        let entries = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
        for entry in &entries {
            let metadata = fs::symlink_metadata(entry.path())?;
            if !metadata.is_file() || metadata.file_attributes() & 0x400 != 0 {
                return Err(AppError::Message("附件目录含非普通文件，拒绝清理".into()));
            }
        }
        for entry in entries {
            fs::remove_file(entry.path())?;
        }
        fs::remove_dir(dir)?;
        Ok(())
    }
}

fn real_directory(path: &Path) -> Result<fs::Metadata, AppError> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_attributes() & 0x400 != 0 {
        return Err(AppError::Message(
            "附件目录不是普通目录，拒绝读写或清理".into(),
        ));
    }
    Ok(metadata)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_file_destination_distinguishes_names_and_absolute_paths() {
        assert_eq!(
            TextFileDestination::parse("笔记").unwrap(),
            TextFileDestination::Temporary("笔记.txt".into())
        );
        for path in [r"D:\笔记\文本.md", r"\\服务器\共享\文本.md"] {
            assert_eq!(
                TextFileDestination::parse(path).unwrap(),
                TextFileDestination::Selected(path.into())
            );
        }
        for invalid in [
            r"笔记\文本.txt",
            r"D:文本.txt",
            r"D:\笔记\",
            r"D:\笔记\CON.txt",
            r"D:\笔记\..\文本.txt",
            r"D:\目录:流\文本.txt",
            r"\\.\C:\文本.txt",
        ] {
            assert!(TextFileDestination::parse(invalid).is_err(), "{invalid}");
        }
        let first = automatic_file_name("md").unwrap();
        assert!(first.ends_with(".md"));
        assert_ne!(first, automatic_file_name("md").unwrap());
    }

    #[test]
    fn selected_file_is_replaced_only_after_explicit_confirmation() {
        let dir = std::env::temp_dir().join(format!("floatpaste-selected-{}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("文本.md");
        save_selected_file(&path, "原文", false).unwrap();
        let error = save_selected_file(&path, "新内容", false).unwrap_err();
        assert!(
            matches!(error, AppError::Io(err) if err.kind() == std::io::ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "原文");
        save_selected_file(&path, "新内容", true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "新内容");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn file_names_preserve_extensions_and_reject_windows_paths_and_devices() {
        assert_eq!(normalize_file_name("文本").unwrap(), "文本.txt");
        for name in ["文本.txt", "笔记.md", "示例.py", "配置.json", "a.b.csv"] {
            assert_eq!(normalize_file_name(name).unwrap(), name);
        }
        for name in [
            "",
            " ",
            ".",
            "..",
            "a.",
            "a ",
            "../a",
            "C:\\a.txt",
            "a:b",
            "a\n.txt",
            "CON.txt",
            "lpt1.py",
            "COM¹",
            "AUX",
            "NUL.json",
        ] {
            assert!(normalize_file_name(name).is_err(), "{name:?}");
        }
        assert!(normalize_file_name(&"中".repeat(256)).is_err());
        assert_eq!(
            normalize_file_name(&"中".repeat(251))
                .unwrap()
                .encode_utf16()
                .count(),
            255
        );
        assert!(normalize_file_name(&"😀".repeat(126)).is_err());
    }

    #[test]
    fn generated_files_preserve_bytes_isolate_names_and_expire_without_touching_sources() {
        let base = std::env::temp_dir().join(format!("floatpaste-text-files-{}", Uuid::new_v4()));
        fs::create_dir(&base).unwrap();
        let storage = TextFileStorage::new(&base);
        let text = "中文 😀\r\n    缩进  \n```py\nprint(1)\n```";
        let first = storage.create("代码.py", text).unwrap();
        let second = storage.create("代码.py", "第二次").unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read(&first).unwrap(), text.as_bytes());
        let source = base.join("用户源文件.txt");
        fs::write(&source, "保留").unwrap();
        assert!(storage.discard(&source).is_err());
        storage.cleanup(false).unwrap();
        assert!(first.exists());
        storage
            .cleanup_at(
                false,
                SystemTime::now() + RETENTION + Duration::from_secs(1),
            )
            .unwrap();
        assert!(!first.exists());
        assert!(!second.exists());
        assert_eq!(fs::read_to_string(source).unwrap(), "保留");
        let third = storage.create("文本", text).unwrap();
        assert_eq!(third.file_name().unwrap(), "文本.txt");
        storage.cleanup(true).unwrap();
        assert!(!third.exists());
        fs::remove_dir_all(base).unwrap();
    }
}
