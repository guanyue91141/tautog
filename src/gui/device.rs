use std::{io, process::Command};
#[derive(Default)]
pub struct Info {
    pub local: String,
    pub peers: Vec<(String, String)>,
    pub suspend: Option<bool>,
    pub ready: bool,
    #[cfg(target_os = "linux")]
    pub fast: Option<bool>,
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
        info.local = format!("hci0   {}", mac.trim());
        if !cmd("systemctl")
            .args(["is-active", "--quiet", "bluetooth"])
            .status()
            .is_ok_and(|r| r.success())
        {
            return info;
        }
        let s = ctl(&["show"]).unwrap_or_default();
        info.ready = s.contains("Powered: yes");
        if let Ok(s) = output(cmd("sudo").args(["-n", "/usr/bin/btmgmt", "-i", "hci0", "info"])) {
            info.fast = fast_state(&s);
        }
        // BlueZ 5.50 uses paired-devices. Newer releases use devices Paired.
        let list = ctl(&["paired-devices"]).unwrap_or_default();
        let paired = if list.lines().any(|line| line.starts_with("Device ")) {
            list
        } else {
            ctl(&["devices", "Paired"]).unwrap_or_default()
        };
        for line in paired.lines() {
            if let Some((mac, name)) = line.strip_prefix("Device ").and_then(|s| s.split_once(' '))
                && crate::address(mac).is_some()
            {
                info.peers.push((mac.to_owned(), name.to_owned()));
            }
        }
        info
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
        if !cmd("systemctl")
            .args(["is-active", "--quiet", "bluetooth"])
            .status()
            .is_ok_and(|r| r.success())
        {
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
    use windows_sys::Win32::{Devices::Bluetooth::*, Foundation::CloseHandle, System::Power::*};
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
                return info;
            }
            BluetoothFindRadioClose(f);
            let mut radio = BLUETOOTH_RADIO_INFO {
                dwSize: size_of::<BLUETOOTH_RADIO_INFO>() as _,
                ..Default::default()
            };
            if BluetoothGetRadioInfo(handle, &mut radio) == 0 {
                info.local = format!(
                    "{}   {}",
                    name(&radio.szName),
                    format_mac(radio.address.Anonymous.ullLong)
                );
                info.ready = true;
            }
            let params = BLUETOOTH_DEVICE_SEARCH_PARAMS {
                dwSize: size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as _,
                hRadio: handle,
                fReturnAuthenticated: 1,
                ..Default::default()
            };
            let mut d = BLUETOOTH_DEVICE_INFO {
                dwSize: size_of::<BLUETOOTH_DEVICE_INFO>() as _,
                ..Default::default()
            };
            let devices = BluetoothFindFirstDevice(&params, &mut d);
            if !devices.is_null() {
                loop {
                    info.peers
                        .push((format_mac(d.Address.Anonymous.ullLong), name(&d.szName)));
                    if BluetoothFindNextDevice(devices, &mut d) == 0 {
                        break;
                    }
                }
                BluetoothFindDeviceClose(devices);
            }
            CloseHandle(handle);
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

pub fn startup() -> (Info, io::Result<String>) {
    let power = enable();
    let mut current = info();
    let result = (|| {
        if !current.ready {
            power?;
            return Err(io::Error::other("蓝牙未就绪，请检查适配器后刷新"));
        }
        if current.suspend == Some(true) {
            toggle_suspend(false)?;
            current = info();
        }
        power?;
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
