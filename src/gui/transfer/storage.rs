//! Only the sender sees the source path. The receiver creates a private
//! temporary in its own directory and publishes it only after verification.
use directories::UserDirs;
use std::{
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub(super) fn valid_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        matches!(
            stem.strip_prefix(prefix),
            Some("0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        )
    });
    !name.is_empty()
        && name.len() <= 255
        && !device
        && !name.ends_with([' ', '.'])
        && !name
            .chars()
            .any(|c| c.is_control() || "\\/:*?\"<>|".contains(c))
}

pub(super) fn open(path: &Path) -> io::Result<(File, String, u64)> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| valid_name(s))
        .ok_or_else(|| io::Error::other("文件名无效或过长"))?;
    if !path.metadata()?.is_file() {
        return Err(io::Error::other("请选择普通文件"));
    }
    let file = File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("请选择普通文件"));
    }
    Ok((file, name.into(), meta.len()))
}

#[derive(Clone)]
pub(super) struct Folders {
    pub primary: PathBuf,
    pub downloads: Option<PathBuf>,
}
impl Folders {
    pub fn local() -> io::Result<Self> {
        let exe = std::env::current_exe()?;
        let primary = exe
            .parent()
            .ok_or_else(|| io::Error::other("未找到程序目录"))?
            .to_owned();
        let downloads = UserDirs::new().map(|d| {
            d.download_dir()
                .map(Path::to_owned)
                .unwrap_or_else(|| d.home_dir().join("Downloads"))
        });
        Ok(Self { primary, downloads })
    }
    pub fn receive(&self, name: &str) -> io::Result<Download> {
        if !valid_name(name) {
            return Err(io::Error::other("拒绝无效文件名"));
        }
        let temp = NamedTempFile::new_in(&self.primary).or_else(|err| {
            let Some(dir) = &self.downloads else {
                return Err(err);
            };
            if !matches!(
                err.kind(),
                io::ErrorKind::PermissionDenied
                    | io::ErrorKind::ReadOnlyFilesystem
                    | io::ErrorKind::NotFound
                    | io::ErrorKind::NotADirectory
            ) {
                return Err(err);
            }
            std::fs::create_dir_all(dir)?;
            NamedTempFile::new_in(dir)
        })?;
        Ok(Download {
            temp,
            name: name.into(),
        })
    }
}
pub(super) struct Download {
    temp: NamedTempFile,
    name: String,
}
impl Download {
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn simulate_full_disk(&mut self) {
        // Keep the real temporary path and exercise error cleanup without
        // consuming any space on the host filesystem.
        *self.temp.as_file_mut() = File::options().write(true).open("/dev/full").unwrap();
    }
    pub fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.temp.write_all(data)
    }
    pub fn finish(mut self) -> io::Result<PathBuf> {
        self.temp.as_file().sync_all()?;
        let dir = self.temp.path().parent().unwrap().to_owned();
        let path = Path::new(&self.name);
        let stem = path.file_stem().unwrap().to_string_lossy();
        let extension = path
            .extension()
            .map(|s| format!(".{}", s.to_string_lossy()))
            .unwrap_or_default();
        for n in 0..10_000 {
            let dest = if n == 0 {
                dir.join(path)
            } else {
                dir.join(format!("{stem} ({n}){extension}"))
            };
            match self.temp.persist_noclobber(&dest) {
                Ok(_) => return Ok(dest),
                Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
                    self.temp = err.file
                }
                Err(err) => return Err(err.error),
            }
        }
        Err(io::Error::other("同名文件过多"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_are_portable_and_never_escape() {
        for s in [
            "", ".", "..", "../bad", r"..\bad", r"C:\a", "a:b", "a\nb", "nul.txt", "CoM1.exe",
            "AUX .txt", "a.", "a ", "LPT²",
        ] {
            assert!(!valid_name(s), "{s:?}");
        }
        assert!(valid_name("图片 1.中文.png"));
        assert!(valid_name(".gitignore"));
    }
    #[test]
    fn fallback_and_publish_do_not_replace_files_or_leave_partials() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("not-a-dir");
        std::fs::write(&primary, b"keep").unwrap();
        let target = dir.path().join("Downloads");
        let folders = Folders {
            primary,
            downloads: Some(target.clone()),
        };
        let mut incoming = folders.receive("图片.png").unwrap();
        incoming.write(b"new").unwrap();
        let original = target.join("图片.png");
        std::fs::write(&original, b"old").unwrap();
        let saved = incoming.finish().unwrap();
        assert_eq!(saved, target.join("图片 (1).png"));
        assert_eq!(std::fs::read(original).unwrap(), b"old");
        assert_eq!(std::fs::read(saved).unwrap(), b"new");
        drop(folders.receive("cancelled").unwrap());
        assert_eq!(std::fs::read_dir(target).unwrap().count(), 2);
    }
}
