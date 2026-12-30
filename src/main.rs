#![cfg_attr(all(windows, feature = "gui"), windows_subsystem = "windows")]
use std::{env, io};

mod desktop;
#[cfg(feature = "gui")]
mod gui;
mod lifecycle;
mod proxy;
#[cfg(target_os = "linux")]
mod pty_reader;
mod public;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod radio;
#[cfg(windows)]
#[path = "windows.rs"]
mod radio;
#[cfg(feature = "gui")]
mod stop_pipe;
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

fn parse_pin(bytes: &[u8]) -> io::Result<[u8; 6]> {
    bytes
        .try_into()
        .ok()
        .filter(|pin: &[u8; 6]| pin.iter().all(u8::is_ascii_digit))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "固定配对码必须为六位数字"))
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
            println!("tautog-desktop-v3");
            return Ok(());
        }
        _ => {}
    }
    if matches!(
        args.first().map(String::as_str),
        Some("--public-join" | "--public-stop" | "--public-serve" | "--public-client")
    ) {
        return public_session(&args);
    }
    if args.len() < 7 {
        return Err(io::Error::other("请在图形界面中选择角色"));
    }
    let [mode, mac, ch, kib, secs, shell, wait] = &args[..7] else {
        unreachable!()
    };
    let mut socks_port: Option<u16> = None;
    let mut allow_proxy = false;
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
        let pin = parse_pin(&pin)?;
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
        exit_on_eof: server,
    };
    execute(runtime)
}

fn public_session(args: &[String]) -> io::Result<()> {
    match args.first().map(String::as_str) {
        Some("--public-join") if args.len() == 2 => return public::join_env(&args[1]),
        Some("--public-stop") if args.len() == 2 => return public::stop_board(&args[1]),
        Some("--public-serve") | Some("--public-client") => {}
        _ => return Err(io::Error::other("公网参数无效")),
    }
    let runtime = parse_public_runtime(args)?;
    #[cfg(feature = "gui")]
    let runtime = transport::SessionRuntime {
        stop_pipe: stop_pipe::StopReader::receive()?,
        ..runtime
    };
    #[cfg(feature = "gui")]
    let managed = runtime.stop_pipe.is_some();
    #[cfg(not(feature = "gui"))]
    let managed = false;
    // The desktop owns the gateway across worker restarts. A standalone CLI
    // invocation instead restores its own board when it finishes.
    if !managed && let transport::Transport::PublicServer { usage, .. } = &runtime.medium {
        let owner = usage.clone();
        return owner.finish_cli(execute(runtime));
    }
    execute(runtime)
}

fn parse_public_runtime(args: &[String]) -> io::Result<transport::SessionRuntime> {
    let server = match args.first().map(String::as_str) {
        Some("--public-serve") => true,
        Some("--public-client") => false,
        _ => return Err(io::Error::other("公网参数无效")),
    };
    let (medium, shell, chunk, timeout, wait, socks_port, allow_proxy) = if server {
        if args.len() < 6 {
            return Err(io::Error::other("公网服务参数不足"));
        }
        let mut allow_proxy = false;
        for flag in &args[6..] {
            match flag.as_str() {
                "--allow-proxy" if !allow_proxy => allow_proxy = true,
                _ => return Err(io::Error::other(format!("未知参数：{flag}"))),
            }
        }
        (
            transport::Transport::PublicServer {
                serial: args[1].clone(),
                usage: public::BoardUse::default(),
            },
            Some(number(&args[4], 0, 2)?),
            number(&args[2], 1, 8)?,
            number(&args[3], 3, 120)?,
            number(&args[5], 5, 90)?,
            None,
            allow_proxy,
        )
    } else {
        if args.len() < 5 {
            return Err(io::Error::other("公网客户端参数不足"));
        }
        if !public::valid_name(&args[1]) {
            return Err(io::Error::other("请选择公网主机"));
        }
        let mut socks_port = None;
        let mut rest = args[5..].iter();
        while let Some(flag) = rest.next() {
            match flag.as_str() {
                "--socks" if socks_port.is_none() => {
                    let raw = rest
                        .next()
                        .ok_or_else(|| io::Error::other("缺少 SOCKS5 端口号"))?;
                    let port: u16 = raw
                        .parse()
                        .ok()
                        .filter(|port| *port >= 1)
                        .ok_or_else(|| io::Error::other("SOCKS5 端口号无效"))?;
                    socks_port = Some(port);
                }
                _ => return Err(io::Error::other(format!("未知参数：{flag}"))),
            }
        }
        (
            transport::Transport::PublicClient {
                name: args[1].clone(),
            },
            None,
            number(&args[2], 1, 8)?,
            number(&args[3], 3, 120)?,
            number(&args[4], 5, 90)?,
            socks_port,
            false,
        )
    };
    if server && !wireless::valid_serial(&args[1]) {
        return Err(io::Error::other("请选择本机无线板卡"));
    }
    Ok(transport::SessionRuntime {
        #[cfg(feature = "gui")]
        stop_pipe: None,
        medium,
        shell,
        kib: chunk,
        secs: timeout,
        wait,
        socks_port,
        allow_proxy,
        exit_on_eof: server,
    })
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
    fn public_commands_enforce_role_and_parameter_bounds() {
        let parse = |args: &str| {
            parse_public_runtime(
                &args
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>(),
            )
        };
        let server = parse("--public-serve 001122334455 1 3 2 90 --allow-proxy").unwrap();
        assert_eq!(
            (server.kib, server.secs, server.shell, server.wait),
            (1, 3, Some(2), 90)
        );
        assert!(server.allow_proxy && server.exit_on_eof);
        let client = parse("--public-client 测试机 8 120 5 --socks 1080").unwrap();
        assert_eq!((client.socks_port, client.shell), (Some(1080), None));
        for bad in [
            "",
            "--public-join",
            "--public-stop serial extra",
            "--public-serve serial 8 15 2 18",
            "--public-serve 001122334455 1 3 3 90",
            "--public-serve 001122334455 1 3 2 90 --allow-proxy --allow-proxy",
            "--public-serve 001122334455 1 3 2 90 --socks 1080",
            "--public-client demo 0 15 18",
            "--public-client demo 8 15 91",
            "--public-client demo 8 15 18 --allow-proxy",
            "--public-client demo 8 15 18 --socks 0",
            "--public-client demo 8 15 18 --socks 12 --socks 12",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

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
