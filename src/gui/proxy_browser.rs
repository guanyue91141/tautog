//! Launch an installed Chromium browser without changing desktop proxy settings.
use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

fn executable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    meta.is_file()
}

fn find_browser() -> io::Result<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<_> = env::split_paths(&path)
        .filter(|d| d.is_absolute())
        .collect();
    #[cfg(windows)]
    let roots: Vec<_> = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .iter()
        .filter_map(env::var_os)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .collect();
    #[cfg(windows)]
    let mut candidates = roots
        .iter()
        .flat_map(|root| {
            let chromium = root.join(r"Chromium\Application");
            [chromium.join("chromium.exe"), chromium.join("chrome.exe")]
        })
        .chain(dirs.iter().map(|d| d.join("chromium.exe")))
        .chain(
            roots
                .iter()
                .map(|r| r.join(r"Google\Chrome\Application\chrome.exe")),
        )
        .chain(dirs.iter().map(|d| d.join("chrome.exe")));
    #[cfg(target_os = "linux")]
    let mut candidates = [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
    ]
    .into_iter()
    .flat_map(|name| dirs.iter().map(move |d| d.join(name)));
    candidates
        .find(|p| executable(p))
        .ok_or_else(|| io::Error::other("未找到 Chromium 或 Google Chrome，请安装浏览器后重试"))
}

fn command(bin: &Path, data_root: &Path, port: u16) -> Command {
    // Chromium forwards new windows to the process owning the profile. Give
    // each proxy port its own profile so a port change takes effect immediately.
    let mut profile = OsString::from("--user-data-dir=");
    profile.push(data_root.join(port.to_string()));
    let mut cmd = Command::new(bin);
    cmd.arg(profile)
        .arg(format!("--proxy-server=socks5://127.0.0.1:{port}"))
        .args([
            "--no-first-run",
            "--no-default-browser-check",
            "--incognito",
            "--new-window",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

pub(super) fn open(port: u16) -> io::Result<()> {
    let bin = find_browser()?;
    let root = super::session::config_file()
        .and_then(|p| p.parent().map(|d| d.join("proxy-browser")))
        .ok_or_else(|| io::Error::other("找不到代理浏览器的用户目录"))?;
    fs::create_dir_all(root.join(port.to_string()))?;
    let mut child = command(&bin, &root, port).arg("about:blank").spawn()?;
    // Reap on Linux without blocking egui or closing the window on disconnect.
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_uses_configured_port_and_separate_profile() {
        let root = Path::new("Test 用户").join("proxy-browser");
        let bin = Path::new("Test Browser").join("chrome");
        for port in [1080, 22080] {
            let cmd = command(&bin, &root, port);
            assert_eq!(cmd.get_program(), bin);
            let args: Vec<_> = cmd.get_args().collect();
            let profile = format!("--user-data-dir={}", root.join(port.to_string()).display());
            assert_eq!(args[0], profile.as_str());
            assert_eq!(
                args[1],
                format!("--proxy-server=socks5://127.0.0.1:{port}").as_str()
            );
            assert!(args.iter().any(|a| *a == "--incognito"));
            assert!(args.iter().any(|a| *a == "--new-window"));
        }
    }
}
