use std::{io, process::Command};
#[derive(Default)]
pub struct Info {
    pub local: String,
    pub adapter: Option<u64>,
    pub peers: Vec<(String, String)>,
    pub peers_error: Option<String>,
    pub(super) list_cached: bool,
    pub suspend: Option<bool>,
    pub ready: bool,
    #[cfg(target_os = "linux")]
    pub fast: Option<bool>,
}

impl Info {
    // A refresh may have multiple observations (e.g. before and after
    // authorization). Keep the newest complete list, even when it is empty.
    pub(super) fn retain_list(&mut self, previous: &mut Self) {
        if self.peers_error.is_some()
            && !self.list_cached
            && self.adapter.is_some()
            && self.adapter == previous.adapter
            && (previous.peers_error.is_none() || previous.list_cached)
        {
            self.peers = std::mem::take(&mut previous.peers);
            self.list_cached = true;
        }
    }

    pub(super) fn require_ready(&self) -> io::Result<()> {
        if self.ready {
            Ok(())
        } else {
            Err(io::Error::other(
                self.peers_error
                    .clone()
                    .unwrap_or_else(|| "蓝牙未就绪，请检查适配器后刷新".into()),
            ))
        }
    }

    // Publish only complete enumerations. The GUI owns the last good list
    // and can reuse it when the same adapter has a transient query failure.
    fn paired(&mut self, peers: io::Result<Vec<(String, String)>>) {
        match peers {
            Ok(peers) => self.peers = peers,
            Err(e) => self.peers_error = Some(format!("读取配对列表失败 · {e}")),
        }
    }
}

pub fn cmd(name: &str) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(name);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x08000000);
    }
    c
}

fn output(c: &mut Command) -> io::Result<String> {
    let r = c.output()?;
    if !r.status.success() {
        let s = String::from_utf8_lossy(&r.stderr);
        return Err(io::Error::other(if s.trim().is_empty() {
            format!("操作失败 {}", r.status)
        } else {
            s.trim().to_owned()
        }));
    }
    Ok(String::from_utf8_lossy(&r.stdout).trim().into())
}

#[cfg(target_os = "linux")]
mod os {
    use super::*;
    use std::{
        fs,
        io::Write,
        path::PathBuf,
        process::{Child, Stdio},
    };
    fn control() -> Option<PathBuf> {
        let path = fs::canonicalize("/sys/class/bluetooth/hci0").ok()?;
        let parent = path
            .ancestors()
            .find(|p| p.join("idVendor").exists() && p.join("idProduct").exists())?;
        Some(parent.join("power/control"))
    }
    fn ctl(args: &[&str]) -> io::Result<String> {
        output(
            cmd("timeout")
                .arg("6")
                .arg("bluetoothctl")
                .args(args)
                .env("LC_ALL", "C"),
        )
    }
    fn fast_state(output: &str) -> Option<bool> {
        let current = output
            .lines()
            .find_map(|line| line.trim().strip_prefix("current settings:"))?;
        Some(
            current
                .split_whitespace()
                .any(|flag| flag == "fast-connectable"),
        )
    }
    #[test]
    fn fast_state_requires_current_settings() {
        assert_eq!(fast_state("supported settings: fast-connectable"), None);
        assert_eq!(fast_state("current settings: powered"), Some(false));
        assert_eq!(
            fast_state("  current settings: powered fast-connectable bondable"),
            Some(true)
        );
    }
    pub fn info() -> Info {
        let mut info = Info {
            local: "未发现 hci0".into(),
            ..Info::default()
        };
        if let Some(path) = control() {
            info.suspend = fs::read_to_string(path).ok().and_then(|v| match v.trim() {
                "auto" => Some(true),
                "on" => Some(false),
                _ => None,
            });
        }
        let Ok(controller) = fs::read_to_string("/sys/class/bluetooth/hci0/address")
            .or_else(|_| output(cmd("hciconfig").arg("hci0")))
        else {
            return info;
        };
        let Some(mac) = controller
            .split_whitespace()
            .find(|s| crate::address(s).is_some())
        else {
            return info;
        };
        info.adapter = crate::address(mac);
        info.local = format!("hci0   {mac}");
        discover(&mut info, service_status(), ctl);
        if let Ok(s) = output(cmd("sudo").args(["-n", "/usr/bin/btmgmt", "-i", "hci0", "info"])) {
            info.fast = fast_state(&s);
        }
        info
    }

    fn service_status() -> io::Result<()> {
        output(cmd("systemctl").args(["is-active", "--quiet", "bluetooth"]))
            .map(|_| ())
            .map_err(|e| io::Error::other(format!("蓝牙服务未运行或状态查询失败 · {e}")))
    }

    fn discover(
        info: &mut Info,
        service: io::Result<()>,
        mut query: impl FnMut(&[&str]) -> io::Result<String>,
    ) {
        // Any failure after identifying the controller invalidates this scan.
        // Only a completed BlueZ query may publish an empty device list.
        let result = service.and_then(|()| {
            let state = query(&["show"])?;
            info.ready = match state
                .lines()
                .find_map(|line| line.trim().strip_prefix("Powered:"))
                .map(str::trim)
            {
                Some("yes") => true,
                Some("no") => false,
                _ => return Err(io::Error::other("无法读取蓝牙开关状态")),
            };
            paired_devices(query)
        });
        info.paired(result);
    }

    #[test]
    fn unavailable_service_and_incomplete_state_are_not_empty_lists() {
        let mut info = Info::default();
        discover(
            &mut info,
            Err(io::Error::other("service unavailable")),
            |_| panic!("service down"),
        );
        assert!(
            info.peers_error
                .as_deref()
                .unwrap()
                .contains("service unavailable")
        );
        for status in ["No default controller available", "Powered: unknown"] {
            let mut info = Info::default();
            discover(&mut info, Ok(()), |args| {
                assert_eq!(args, ["show"]);
                Ok(status.into())
            });
            assert!(!info.ready && info.peers_error.is_some());
        }
        let mut info = Info::default();
        discover(&mut info, Ok(()), |args| {
            Ok(if args == ["show"] {
                "Controller AA:BB:CC:DD:EE:FF\n\tPowered: yes".into()
            } else {
                String::new()
            })
        });
        assert!(info.ready && info.peers_error.is_none() && info.peers.is_empty());
    }

    // BlueZ exposes different query verbs across supported Linux desktops.
    fn paired_devices(
        mut query: impl FnMut(&[&str]) -> io::Result<String>,
    ) -> io::Result<Vec<(String, String)>> {
        fn parse(text: String) -> io::Result<Vec<(String, String)>> {
            text.lines()
                .filter(|s| !s.trim().is_empty())
                .map(|line| {
                    let device = line
                        .trim()
                        .strip_prefix("Device ")
                        .ok_or_else(|| io::Error::other("无法识别蓝牙查询结果"))?;
                    let (mac, name) = device.split_once(' ').unwrap_or((device, device));
                    if crate::address(mac).is_none() {
                        return Err(io::Error::other("配对设备地址无效"));
                    }
                    Ok((mac.to_owned(), name.to_owned()))
                })
                .collect()
        }
        let first = query(&["paired-devices"]).and_then(parse);
        if first.as_ref().is_ok_and(|peers| !peers.is_empty()) {
            return first;
        }
        match query(&["devices", "Paired"]).and_then(parse) {
            Ok(peers) => Ok(peers),
            Err(e) => first.map_err(|prior| io::Error::other(format!("{prior} · {e}"))),
        }
    }
    #[test]
    fn distinguish_empty_from_failed_discovery() {
        assert!(paired_devices(|_| Err(io::ErrorKind::TimedOut.into())).is_err());
        assert!(paired_devices(|_| Ok("Invalid command".into())).is_err());
        assert!(paired_devices(|_| Ok(String::new())).unwrap().is_empty());
        let found = paired_devices(|args| {
            if args.len() == 1 {
                Err(io::ErrorKind::Unsupported.into())
            } else {
                Ok("Device AA:BB:CC:DD:EE:FF Desk".into())
            }
        })
        .unwrap();
        assert_eq!(found[0].1, "Desk");
    }
    // Only fixed system tools and hci0's resolved USB power attribute are passed to polkit.
    fn admin(args: &[&str], input: &str) -> io::Result<()> {
        for launcher in ["sudo", "pkexec"] {
            let mut c = cmd(launcher);
            if launcher == "sudo" {
                c.arg("-n");
            }
            let mut p = match c
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
            {
                Err(_) if launcher == "sudo" => continue,
                p => p?,
            };
            let result = p.stdin.take().unwrap().write_all(input.as_bytes());
            let r = p.wait_with_output()?;
            if r.status.success() {
                return result;
            }
            if launcher == "pkexec" {
                return Err(io::Error::other(format!(
                    "需要管理员授权  {}",
                    String::from_utf8_lossy(&r.stderr)
                )));
            }
        }
        Err(io::Error::other("需要管理员授权"))
    }
    pub fn toggle_suspend(on: bool) -> io::Result<()> {
        let path = control().ok_or_else(|| io::Error::other("找不到 hci0 对应的 USB 电源设置"))?;
        let path = path
            .to_str()
            .ok_or_else(|| io::Error::other("USB 路径无效"))?;
        admin(&["/usr/bin/tee", path], if on { "auto\n" } else { "on\n" })
    }
    pub fn enable() -> io::Result<()> {
        if !std::path::Path::new("/sys/class/bluetooth/hci0").exists() {
            return Err(io::Error::other("未检测到 hci0，请检查蓝牙适配器与驱动"));
        }
        if service_status().is_err() {
            admin(&["/bin/systemctl", "start", "bluetooth"], "")?;
        }
        for _ in 0..12 {
            if ctl(&["show"]).is_ok_and(|s| s.contains("Powered: yes")) {
                if output(cmd("hciconfig").arg("hci0"))
                    .is_ok_and(|s| s.split_whitespace().any(|v| v == "PSCAN"))
                {
                    return Ok(());
                }
                return admin(&["/usr/bin/btmgmt", "-i", "hci0", "connectable", "on"], "");
            }
            let _ = ctl(&["power", "on"]);
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        Err(io::Error::other("蓝牙未开启，请检查系统蓝牙开关和权限"))
    }
    pub fn fast(on: bool) -> io::Result<()> {
        admin(
            &[
                "/usr/bin/btmgmt",
                "-i",
                "hci0",
                "fast-conn",
                if on { "on" } else { "off" },
            ],
            "",
        )
    }
    pub fn settings() -> io::Result<()> {
        let mut child = cmd("blueman-manager").spawn()?;
        std::thread::spawn(move || child.wait());
        Ok(())
    }
    #[derive(Default)]
    pub struct Awake(Option<Child>);
    impl Awake {
        pub fn active(&self) -> bool {
            self.0.is_some()
        }
        pub fn toggle(&mut self) -> io::Result<()> {
            if let Some(mut p) = self.0.take() {
                drop(p.stdin.take());
                p.wait()?;
                return Ok(());
            }
            let child = cmd("systemd-inhibit")
                .args([
                    "--what=sleep",
                    "--who=bt-ssh",
                    "--why=Bluetooth terminal",
                    "cat",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()?;
            self.0 = Some(child);
            Ok(())
        }
        pub fn failed(&mut self) -> bool {
            if let Some(p) = &mut self.0
                && p.try_wait().ok().flatten().is_some()
            {
                self.0 = None;
                return true;
            }
            false
        }
    }
    impl Drop for Awake {
        fn drop(&mut self) {
            if self.active() {
                let _ = self.toggle();
            }
        }
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use std::{mem::size_of, ptr::null_mut};
    use windows_sys::Win32::{
        Devices::Bluetooth::*,
        Foundation::{CloseHandle, ERROR_NO_MORE_ITEMS, GetLastError},
        System::Power::*,
    };
    fn enumeration_end<T>(code: u32, complete: T) -> io::Result<T> {
        match code {
            ERROR_NO_MORE_ITEMS => Ok(complete),
            other => Err(io::Error::from_raw_os_error(other as i32)),
        }
    }

    fn paired_devices(
        params: &BLUETOOTH_DEVICE_SEARCH_PARAMS,
    ) -> io::Result<Vec<(String, String)>> {
        let mut peers = Vec::new();
        let mut d = BLUETOOTH_DEVICE_INFO {
            dwSize: size_of::<BLUETOOTH_DEVICE_INFO>() as _,
            ..Default::default()
        };
        unsafe {
            let devices = BluetoothFindFirstDevice(params, &mut d);
            if devices.is_null() {
                enumeration_end(GetLastError(), peers)
            } else {
                let end = loop {
                    peers.push((format_mac(d.Address.Anonymous.ullLong), name(&d.szName)));
                    if BluetoothFindNextDevice(devices, &mut d) == 0 {
                        break GetLastError();
                    }
                };
                BluetoothFindDeviceClose(devices);
                enumeration_end(end, peers)
            }
        }
    }

    #[test]
    fn paired_list_requires_normal_end_even_after_first_device() {
        use windows_sys::Win32::Foundation::ERROR_INVALID_HANDLE;
        for peers in [
            vec![],
            vec![("AA:BB:CC:DD:EE:FF".to_owned(), "Desk".to_owned())],
        ] {
            let mut failed = Info::default();
            failed.paired(enumeration_end(ERROR_INVALID_HANDLE, peers.clone()));
            assert!(failed.peers_error.is_some());
            assert!(failed.peers.is_empty());
            let mut complete = Info::default();
            complete.paired(enumeration_end(ERROR_NO_MORE_ITEMS, peers.clone()));
            assert!(complete.peers_error.is_none());
            assert_eq!(complete.peers, peers);
        }
    }

    fn format_mac(mac: u64) -> String {
        mac.to_be_bytes()[2..]
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(":")
    }
    fn name(s: &[u16]) -> String {
        String::from_utf16_lossy(&s[..s.iter().position(|b| *b == 0).unwrap_or(s.len())])
    }
    pub fn enable() -> io::Result<()> {
        output(cmd("powershell.exe").args(["-NoProfile","-NonInteractive","-Command",r#"
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Runtime.WindowsRuntime
$null=[Windows.Devices.Radios.Radio,Windows.System.Devices,ContentType=WindowsRuntime]
$asTask=[System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object { $_.Name -eq 'AsTask' -and $_.IsGenericMethod -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1' } | Select-Object -First 1
function Wait-RadioOperation($operation,[type]$type) {
    $task=$asTask.MakeGenericMethod($type).Invoke($null,@($operation))
    if(!$task.Wait(8000)){throw 'Radio timeout'}
    $task.Result
}
$radios=@(Wait-RadioOperation ([Windows.Devices.Radios.Radio]::GetRadiosAsync()) ([System.Collections.Generic.IReadOnlyList[Windows.Devices.Radios.Radio]]) | Where-Object Kind -eq Bluetooth)
if(!$radios.Count){throw 'No Bluetooth radio'}
if(!($radios | Where-Object State -eq On)){
    if($radios.Count -ne 1){throw 'No unique radio'}
    $access=[Windows.Devices.Radios.RadioAccessStatus]
    if((Wait-RadioOperation ([Windows.Devices.Radios.Radio]::RequestAccessAsync()) $access) -ne 'Allowed'){throw 'Radio access denied'}
    if((Wait-RadioOperation ($radios[0].SetStateAsync('On')) $access) -ne 'Allowed'){throw 'Radio power denied'}
}
"#])).map(|_| ()).map_err(|_|io::Error::other("自动启用失败，请检查 Windows 蓝牙开关与无线电权限"))
    }
    // Refuse ambiguous power settings on systems with several USB radios.
    const DEVICE: &str = r#"$ErrorActionPreference='Stop'
 $radios=@(Get-PnpDevice -PresentOnly -Class Bluetooth | Where-Object { $_.Status -eq 'OK' -and $_.InstanceId -like 'USB\*' })
 if($radios.Count -ne 1){throw 'Expected one USB Bluetooth adapter'}
 $id=$radios[0].InstanceId+'_0'
 $item=@(Get-CimInstance -Namespace root/wmi -ClassName MSPower_DeviceEnable | Where-Object InstanceName -eq $id)
 if($item.Count -ne 1){throw 'Power control unavailable'}
 "#;
    fn powershell(action: &str) -> io::Result<String> {
        output(cmd("powershell.exe").args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("{DEVICE}\n{action}"),
        ]))
    }
    pub fn info() -> Info {
        let mut info = Info {
            local: "未发现蓝牙适配器".into(),
            ..Default::default()
        };
        unsafe {
            let mut handle = null_mut();
            let f = BluetoothFindFirstRadio(
                &BLUETOOTH_FIND_RADIO_PARAMS {
                    dwSize: size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as _,
                },
                &mut handle,
            );
            if f.is_null() {
                if let Err(error) = enumeration_end(GetLastError(), ()) {
                    info.local = "蓝牙适配器查询失败".into();
                    info.peers_error = Some(format!("读取蓝牙适配器失败 · {error}"));
                }
                return info;
            }
            BluetoothFindRadioClose(f);
            let mut radio = BLUETOOTH_RADIO_INFO {
                dwSize: size_of::<BLUETOOTH_RADIO_INFO>() as _,
                ..Default::default()
            };
            let status = BluetoothGetRadioInfo(handle, &mut radio);
            if status == 0 {
                let mac = format_mac(radio.address.Anonymous.ullLong);
                info.adapter = crate::address(&mac);
                info.local = format!("{}   {mac}", name(&radio.szName));
                info.ready = true;
                info.paired(paired_devices(&BLUETOOTH_DEVICE_SEARCH_PARAMS {
                    dwSize: size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as _,
                    hRadio: handle,
                    fReturnAuthenticated: 1,
                    ..Default::default()
                }));
            } else {
                info.local = "蓝牙适配器查询失败".into();
                let error = io::Error::from_raw_os_error(status as i32);
                info.peers_error = Some(format!("读取蓝牙适配器失败 · {error}"));
            }
            CloseHandle(handle);
        }
        if !info.ready {
            return info;
        }
        info.suspend = powershell("$item[0].Enable")
            .ok()
            .and_then(|s| match s.as_str() {
                "True" => Some(true),
                "False" => Some(false),
                _ => None,
            });
        info
    }
    pub fn toggle_suspend(on: bool) -> io::Result<()> {
        let value = if on { "$true" } else { "$false" };
        powershell(&format!(
            "Set-CimInstance -InputObject $item[0] -Property @{{Enable={value}}} -ErrorAction Stop"
        ))
        .map_err(|_| io::Error::other("更改适配器省电失败，请检查驱动和管理员权限"))?;
        Ok(())
    }
    pub fn settings() -> io::Result<()> {
        output(cmd("explorer.exe").arg("ms-settings:bluetooth")).or_else(|e| {
            if e.to_string().contains("exit code: 1") {
                Ok(String::new())
            } else {
                Err(e)
            }
        })?;
        Ok(())
    }
    #[derive(Default)]
    pub struct Awake(bool);
    impl Awake {
        pub fn active(&self) -> bool {
            self.0
        }
        pub fn toggle(&mut self) -> io::Result<()> {
            let flags = if self.0 {
                ES_CONTINUOUS
            } else {
                ES_CONTINUOUS | ES_SYSTEM_REQUIRED
            };
            if unsafe { SetThreadExecutionState(flags) } == 0 {
                return Err(io::Error::last_os_error());
            }
            self.0 = !self.0;
            Ok(())
        }
        pub fn failed(&mut self) -> bool {
            false
        }
    }
    impl Drop for Awake {
        fn drop(&mut self) {
            if self.0 {
                let _ = self.toggle();
            }
        }
    }
}
pub use os::*;

pub fn apply_setting(
    apply: impl FnOnce() -> io::Result<()>,
    inspect: impl FnOnce() -> Info,
    confirm: impl FnOnce(&Info) -> io::Result<String>,
) -> (Info, io::Result<String>) {
    let submitted = apply();
    let info = inspect();
    let result = submitted.and_then(|()| confirm(&info));
    (info, result)
}

pub fn confirm_setting(name: &str, desired: bool, state: Option<bool>) -> io::Result<String> {
    match state {
        None => Ok(format!("{name}设置已提交，未能读取当前状态")),
        Some(actual) if actual != desired => Err(io::Error::other(format!("{name}状态未改变"))),
        Some(true) => Ok(format!("已开启{name}")),
        Some(false) => Ok(format!("已关闭{name}")),
    }
}

#[test]
fn setting_feedback_uses_one_snapshot_and_preserves_submission_errors() {
    for state in [None, Some(false), Some(true)] {
        let (info, result) = apply_setting(
            || Ok(()),
            || Info {
                suspend: state,
                ..Default::default()
            },
            |info| confirm_setting("休眠", false, info.suspend),
        );
        assert_eq!(info.suspend, state);
        match state {
            None => assert!(result.unwrap().contains("未能读取")),
            Some(true) => assert!(result.unwrap_err().to_string().contains("未改变")),
            Some(false) => assert!(result.unwrap().contains("已关闭")),
        }
    }
    let (_, result) = apply_setting(
        || Err(io::Error::other("denied")),
        Info::default,
        |_| panic!("failed"),
    );
    assert_eq!(result.unwrap_err().to_string(), "denied");
}

pub fn startup() -> (Info, io::Result<String>) {
    configure_adapter(enable(), info, toggle_suspend)
}
fn configure_adapter(
    power: io::Result<()>,
    mut inspect: impl FnMut() -> Info,
    suspend: impl FnOnce(bool) -> io::Result<()>,
) -> (Info, io::Result<String>) {
    let mut current = inspect();
    let result = (|| {
        power?;
        current.require_ready()?;
        if current.suspend == Some(true) {
            let submitted = suspend(false);
            let mut refreshed = inspect();
            refreshed.retain_list(&mut current);
            current = refreshed;
            submitted?;
            current.require_ready()?;
        }
        if let Some(error) = &current.peers_error {
            return Err(io::Error::other(error.clone()));
        }
        match current.suspend {
            Some(false) => Ok(format!(
                "蓝牙已启用，休眠已关闭，已配对 {} 台设备",
                current.peers.len()
            )),
            Some(true) => Err(io::Error::other("蓝牙已启用，关闭休眠失败，请检查权限")),
            None => Err(io::Error::other("蓝牙已启用，未找到唯一可控的蓝牙电源设置")),
        }
    })();
    (current, result)
}

#[test]
fn startup_validates_the_final_snapshot_after_authorization() {
    let mut reads = 0;
    let (final_state, status) = configure_adapter(
        Ok(()),
        || {
            reads += 1;
            Info {
                ready: reads == 1,
                suspend: Some(reads == 1),
                ..Default::default()
            }
        },
        |on| {
            assert!(!on);
            Ok(())
        },
    );
    assert_eq!(reads, 2);
    assert!(!final_state.ready);
    assert!(status.unwrap_err().to_string().contains("未就绪"));
    let (_, status) = configure_adapter(
        Ok(()),
        || Info {
            ready: false,
            suspend: Some(true),
            ..Default::default()
        },
        |_| panic!("must not request power control while offline"),
    );
    assert!(status.is_err());
}

#[test]
fn startup_preserves_the_latest_complete_list_on_a_failed_reread() {
    for peers in [
        vec![],
        vec![("11:22:33:44:55:66".to_owned(), "current".to_owned())],
    ] {
        let mut snapshots = [
            Info {
                ready: true,
                adapter: Some(1),
                suspend: Some(true),
                peers: peers.clone(),
                ..Default::default()
            },
            Info {
                ready: true,
                adapter: Some(1),
                suspend: Some(false),
                peers_error: Some("read failed".into()),
                ..Default::default()
            },
        ]
        .into_iter();
        let (mut info, status) =
            configure_adapter(Ok(()), || snapshots.next().unwrap(), |_| Ok(()));
        assert_eq!(status.unwrap_err().to_string(), "read failed");
        assert!(info.list_cached && info.peers_error.is_some());
        let mut older = Info {
            adapter: Some(1),
            peers: vec![("AA:BB:CC:DD:EE:FF".into(), "old".into())],
            ..Default::default()
        };
        info.retain_list(&mut older);
        assert_eq!(info.peers, peers);
    }
}

#[test]
fn startup_failure_preserves_first_error_and_skips_power_change() {
    let (_, result) = configure_adapter(
        Err(io::Error::other("enable failed")),
        || Info {
            ready: true,
            suspend: Some(true),
            ..Info::default()
        },
        |_| panic!("unexpected second authorization"),
    );
    assert_eq!(result.unwrap_err().to_string(), "enable failed");
}
