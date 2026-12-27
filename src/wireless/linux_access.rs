//! Linux USB discovery and per-enumeration access. Never elevate the GUI,
//! transport worker or shell. Only setfacl runs with administrator rights.
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Node {
    sys: PathBuf,
    bus: u16,
    device: u16,
    pub serial: String,
}

pub(super) fn nodes(target: Option<&str>) -> io::Result<Vec<Node>> {
    let root = Path::new("/sys/bus/usb/devices");
    if !root.exists() {
        return Ok(Vec::new());
    }
    Ok(fs::read_dir(root)?
        .flatten()
        .filter_map(|entry| Node::read(entry.path(), target))
        .collect())
}

fn denied(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message.to_owned())
}

impl Node {
    fn read(sys: PathBuf, target: Option<&str>) -> Option<Self> {
        let attr = |name: &str| {
            fs::read_to_string(sys.join(name))
                .ok()
                .map(|s| s.trim().to_owned())
        };
        if attr("idVendor")? != "03f0" || attr("idProduct")? != "52b1" {
            return None;
        }
        let interface = format!("{}:1.0", sys.file_name()?.to_str()?);
        if attr(&format!("{interface}/bInterfaceClass"))? != "07"
            || attr(&format!("{interface}/bInterfaceSubClass"))? != "00"
            || attr(&format!("{interface}/bInterfaceProtocol"))? != "00"
        {
            return None;
        }
        let serial = attr("serial")?.to_ascii_uppercase();
        if !super::valid_serial(&serial) || target.is_some_and(|s| !serial.eq_ignore_ascii_case(s))
        {
            return None;
        }
        let bus = attr("busnum")?.parse().ok()?;
        let device = attr("devnum")?.parse().ok()?;
        if !(1..=999).contains(&bus) || !(1..=127).contains(&device) {
            return None;
        }
        Some(Self {
            sys,
            bus,
            device,
            serial,
        })
    }

    fn matches(&self, meta: &Metadata) -> bool {
        let minor = (u32::from(self.bus) - 1) * 128 + u32::from(self.device) - 1;
        meta.file_type().is_char_device()
            && meta.rdev() == libc::makedev(189, minor)
            && Self::read(self.sys.clone(), None).as_ref() == Some(self)
    }

    pub fn open(&self, manual: bool, check: &impl Fn() -> io::Result<()>) -> io::Result<File> {
        let path = format!("/dev/bus/usb/{:03}/{:03}", self.bus, self.device);
        let open = || {
            OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
        };
        match open() {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
            result => return result,
        }
        // Pin the inode, including while a desktop prompt is open. Never give
        // a privileged program a path supplied by the caller or a USB string.
        let pin = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
            .open(&path)?;
        let before = pin.metadata()?;
        if !self.matches(&before) || !self.expected_identity() {
            return Err(denied(
                "无法核实 S2 板卡身份，未授予 USB 权限，请检查固件或重新插入",
            ));
        }
        let key = (before.rdev(), before.ino());
        let mut last = FAILED
            .try_lock()
            .map_err(|_| io::Error::new(io::ErrorKind::ResourceBusy, "正在申请 USB 权限"))?;
        check()?;
        if !manual
            && let Some((failed, message)) = &*last
            && *failed == key
        {
            return Err(denied(message));
        }
        if let Err(e) = grant(&pin, manual, check) {
            if e.kind() == io::ErrorKind::PermissionDenied {
                *last = Some((key, e.to_string()));
            }
            return Err(e);
        }
        check()?;
        let file = open().map_err(|e| {
            if e.kind() == io::ErrorKind::PermissionDenied {
                *last = Some((key, RETRY.to_owned()));
                denied(RETRY)
            } else {
                e
            }
        })?;
        let now = file.metadata()?;
        if now.ino() != before.ino() || now.dev() != before.dev() || !self.matches(&now) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "USB 板卡已变化，请刷新",
            ));
        }
        *last = None;
        Ok(file)
    }

    fn expected_identity(&self) -> bool {
        [
            ("manufacturer", "HP"),
            ("product", "Printer"),
            ("bcdDevice", "0201"),
        ]
        .iter()
        .all(|(key, expected)| {
            fs::read_to_string(self.sys.join(key)).is_ok_and(|v| v.trim() == *expected)
        })
    }
}

// Background scans still try an ordinary open every time, but never repeat
// a failed sudo request for the same attached board. Refresh is explicit.
type FailedGrant = ((u64, u64), String);
static FAILED: Mutex<Option<FailedGrant>> = Mutex::new(None);
const RETRY: &str = "USB 权限不足，请点「刷新」完成系统授权，或请管理员授予当前用户板卡读写权限";

fn grant(pin: &File, manual: bool, check: &impl Fn() -> io::Result<()>) -> io::Result<()> {
    let uid = unsafe { libc::getuid() };
    if uid == 0 || uid != unsafe { libc::geteuid() } {
        return Err(denied("无法打开 USB 设备，请检查系统访问限制"));
    }
    let tool = "/usr/bin/setfacl";
    if !Path::new(tool).is_file() {
        return Err(denied(
            "USB 授权需要 setfacl，请安装 acl 软件包后点「刷新」",
        ));
    }
    let entry = format!("u:{uid}:rw");
    authorize(manual, |program, options, secs| {
        let handle = pin.try_clone()?;
        let pinned = format!("/proc/{}/fd/{}", std::process::id(), handle.as_raw_fd());
        let mut cmd = Command::new(program);
        cmd.args(options).args([tool, "-m", &entry, "--", &pinned]);
        wait(&mut cmd, handle, Duration::from_secs(secs), check)
    })
}

fn authorize(
    manual: bool,
    mut run: impl FnMut(&str, &[&str], u64) -> io::Result<bool>,
) -> io::Result<()> {
    if run("/usr/bin/sudo", &["-n", "--"], 2)? {
        return Ok(());
    }
    if !manual {
        return Err(denied(RETRY));
    }
    if run("/usr/bin/pkexec", &["--disable-internal-agent"], 60)? {
        Ok(())
    } else {
        Err(denied(
            "未获得 USB 授权，请检查系统授权服务或 sudo 权限后点「刷新」",
        ))
    }
}

fn wait(
    cmd: &mut Command,
    handle: File,
    timeout: Duration,
    check: &impl Fn() -> io::Result<()>,
) -> io::Result<bool> {
    check()?;
    let mut child = match cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    let start = Instant::now();
    loop {
        let state = check().and_then(|_| child.try_wait());
        match state {
            Ok(Some(status)) => return Ok(status.success()),
            Ok(None) if start.elapsed() < timeout => thread::sleep(Duration::from_millis(25)),
            other => {
                // An elevated launcher may no longer accept our signals. Never
                // block the scanner on waitpid, or recycle its procfs fd early.
                let stopped = child.kill().is_ok();
                thread::spawn(move || {
                    let _ = child.wait();
                    drop(handle);
                });
                other?;
                if stopped {
                    return Ok(false);
                }
                return Err(denied("申请 USB 权限超时，请点「刷新」重试"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_refresh_can_prompt_after_silent_failure() {
        for manual in [false, true] {
            for silent in [false, true] {
                let mut calls = 0;
                let result = authorize(manual, |program, options, _| {
                    calls += 1;
                    if calls == 1 {
                        assert_eq!(program, "/usr/bin/sudo");
                        assert_eq!(options, ["-n", "--"]);
                        Ok(silent)
                    } else {
                        assert_eq!(program, "/usr/bin/pkexec");
                        assert_eq!(options, ["--disable-internal-agent"]);
                        Ok(true)
                    }
                });
                assert_eq!(result.is_ok(), silent || manual);
                assert_eq!(calls, if manual && !silent { 2 } else { 1 });
            }
        }
        let e = authorize(true, |_, _, _| Ok(false)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn authorization_wait_obeys_stop_and_deadline() {
        let checks = std::cell::Cell::new(0);
        let stop = || {
            checks.set(checks.get() + 1);
            if checks.get() == 1 {
                Ok(())
            } else {
                Err(io::ErrorKind::ConnectionAborted.into())
            }
        };
        let mut sleep = Command::new("/bin/sleep");
        sleep.arg("10");
        let handle = || File::open("/dev/null").unwrap();
        let error = wait(&mut sleep, handle(), Duration::from_secs(3), &stop).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        assert!(!wait(&mut sleep, handle(), Duration::ZERO, &|| Ok(())).unwrap());
        assert!(
            !wait(
                &mut Command::new("/dev/null"),
                handle(),
                Duration::ZERO,
                &|| Ok(())
            )
            .unwrap()
        );
    }

    #[test]
    fn sysfs_filters_serial_interface_revision_and_replacement() {
        let root = std::env::temp_dir().join(format!("s2-test-{:016x}", rand::random::<u64>()));
        fs::create_dir(&root).unwrap();
        let sys = root.join("2-1");
        let interface = sys.join("2-1:1.0");
        fs::create_dir_all(&interface).unwrap();
        for (name, value) in [
            ("idVendor", "03f0"),
            ("idProduct", "52b1"),
            ("manufacturer", "HP"),
            ("product", "Printer"),
            ("bcdDevice", "0201"),
            ("busnum", "2"),
            ("devnum", "8"),
            ("serial", "001122AABBCC\n"),
        ] {
            fs::write(sys.join(name), value).unwrap();
        }
        for (name, value) in [
            ("bInterfaceClass", "07"),
            ("bInterfaceSubClass", "00"),
            ("bInterfaceProtocol", "00"),
        ] {
            fs::write(interface.join(name), value).unwrap();
        }
        let node = Node::read(sys.clone(), Some("001122aabbcc")).unwrap();
        assert!(node.expected_identity());
        assert!(!node.matches(&fs::metadata("/dev/null").unwrap()));
        assert!(Node::read(sys.clone(), Some("000000000000")).is_none());
        fs::write(sys.join("bcdDevice"), "0000").unwrap();
        assert!(!node.expected_identity());
        fs::write(sys.join("devnum"), "128").unwrap();
        assert!(Node::read(sys.clone(), None).is_none());
        fs::write(sys.join("devnum"), "8").unwrap();
        fs::write(interface.join("bInterfaceClass"), "03").unwrap();
        assert!(Node::read(sys, None).is_none());
        fs::remove_dir_all(root).unwrap();
    }
}
