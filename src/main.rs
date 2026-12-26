#![cfg_attr(all(windows, feature = "gui"), windows_subsystem = "windows")]
use std::{env, io};

#[cfg(feature = "gui")]
mod gui;
mod lifecycle;
mod proxy;
#[cfg(target_os = "linux")]
mod pty_reader;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod radio;
#[cfg(windows)]
#[path = "windows.rs"]
mod radio;
#[cfg(feature = "gui")]
mod stop_pipe;
#[cfg(feature = "gui")]
mod terminal_client;
mod terminal_output;
mod transport;
mod wireless;

#[cfg(feature = "gui")]
const CHANNEL: u8 = 23;
pub const PROXY_PORT: u16 = 1080;
fn address(s: &str) -> Option<u64> {
    let mut bytes = s.split(':');
    let mut value = 0;
    for _ in 0..6 {
        let octet = bytes.next()?;
        if octet.len() != 2 || !octet.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        value = value << 8 | u64::from_str_radix(octet, 16).ok()?;
    }
    (bytes.next().is_none() && value != 0 && value != 0xffff_ffff_ffff).then_some(value)
}

fn number(s: &str, min: u8, max: u8) -> io::Result<u8> {
    s.parse()
        .ok()
        .filter(|v| (min..=max).contains(v))
        .ok_or_else(|| io::Error::other(format!("Expected {min}..{max}")))
}

fn main() {
    if let Err(error) = run() {
        eprintln!("错误：{error}");
        std::process::exit(1);
    }
}
fn run() -> io::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    #[cfg(feature = "gui")]
    if args.is_empty() {
        return gui::run();
    }
    #[cfg(feature = "gui")]
    match args.first().map(String::as_str) {
        Some("--terminal-version") if args.len() == 1 => {
            println!("tautog-terminal-v1");
            return Ok(());
        }
        Some("--terminal") => return execute(terminal_client::open(&args[1..])?),
        _ => {}
    }
    if args.len() < 7 {
        return Err(io::Error::other("请在图形界面中选择角色"));
    }
    let [mode, mac, ch, kib, secs, shell, wait] = &args[..7] else {
        unreachable!()
    };
    let mut socks_port: Option<u16> = None;
    let mut allow_proxy = false;
    let mut exit_on_eof = false;
    let mut rest = args[7..].iter();
    while let Some(flag) = rest.next() {
        match flag.as_str() {
            "--socks" => {
                let raw = rest
                    .next()
                    .ok_or_else(|| io::Error::other("缺少 SOCKS5 端口号"))?;
                let port: u16 = raw
                    .parse()
                    .ok()
                    .filter(|p| *p >= 1)
                    .ok_or_else(|| io::Error::other("SOCKS5 端口号无效"))?;
                socks_port = Some(port);
            }
            "--allow-proxy" => allow_proxy = true,
            "--exit-on-eof" => exit_on_eof = true,
            _ => return Err(io::Error::other(format!("未知参数：{flag}"))),
        }
    }
    let chunk = number(kib, 1, 8)?;
    let timeout = number(secs, 3, 120)?;
    let wait = number(wait, 5, 90)?;
    let server = match mode.as_str() {
        "--s2-serve" | "--bt-serve" => true,
        "--s2-client" | "--bt-client" => false,
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "未知工作模式")),
    };
    if server && socks_port.is_some() || !server && allow_proxy {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "代理参数与角色不匹配",
        ));
    }
    #[cfg(feature = "gui")]
    let stop_pipe = stop_pipe::StopReader::receive()?;
    let medium = if mode.starts_with("--s2-") {
        if !wireless::valid_serial(mac) || ch != "v3" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "无线板卡序列号或协议版本无效",
            ));
        }
        transport::Transport::S2(mac.to_owned())
    } else {
        let peer = address(mac)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "蓝牙地址无效"))?;
        let channel = number(ch, 1, 30)?;
        let mut pin = [0; 6];
        io::Read::read_exact(&mut io::stdin().lock(), &mut pin)?;
        if !pin.iter().all(u8::is_ascii_digit) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "必须设置六位固定配对码",
            ));
        }
        transport::Transport::Bluetooth { peer, channel, pin }
    };
    let runtime = transport::SessionRuntime {
        #[cfg(feature = "gui")]
        stop_pipe,
        medium,
        shell: if server {
            Some(number(shell, 0, 2)?)
        } else {
            None
        },
        kib: chunk,
        secs: timeout,
        wait,
        socks_port,
        allow_proxy,
        exit_on_eof: server || exit_on_eof,
    };
    execute(runtime)
}

fn execute(runtime: transport::SessionRuntime) -> io::Result<()> {
    let (reason, message) = runtime.execute();
    lifecycle::emit(lifecycle::Phase::Closing, Some(reason), None, &message);
    if reason.normal() {
        Ok(())
    } else {
        Err(io::Error::other(message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn peer_address() {
        assert_eq!(address("01:23:45:67:89:ab"), Some(0x0123456789ab));
        for s in [
            "",
            "11:22:33",
            "00:00:00:00:00:00",
            "11:22:33:44:55:66:77",
            "11:22:33:44:55:+1",
        ] {
            assert_eq!(address(s), None);
        }
    }
}
