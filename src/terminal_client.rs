//! The stdio terminal uses the desktop's saved target. A caller never chooses
//! a driver, starts a server, or inherits the GUI's optional proxy listener.
use crate::{
    gui::Config,
    transport::{SessionRuntime, Transport},
    wireless,
};
use std::io::{self, Read};

pub fn open(args: &[String]) -> io::Result<SessionRuntime> {
    let supplied = match args {
        [] => None,
        [flag] if flag == "--pin-stdin" => {
            let mut bytes = [0; 6];
            io::stdin().lock().read_exact(&mut bytes)?;
            Some(bytes)
        }
        _ => return Err(io::Error::other("终端参数无效")),
    };
    client(Config::load()?, supplied, || {
        let scan = wireless::discover_for_session()?;
        match scan.boards.as_slice() {
            [b] if scan.partial_error.is_none() => Ok(b.serial.clone()),
            [] => Err(io::Error::other("请接入本机无线板卡")),
            _ => Err(io::Error::other("请在上位机中选择要使用的无线板卡")),
        }
    })
}

fn client(
    cfg: Config,
    supplied: Option<[u8; 6]>,
    discover: impl FnOnce() -> io::Result<String>,
) -> io::Result<SessionRuntime> {
    // The stdio prefix is part of the caller's input contract, independent
    // of which transport the desktop configuration selects.
    let supplied = supplied.map(|pin| crate::parse_pin(&pin)).transpose()?;
    let medium = if cfg.wireless {
        let board = if cfg.board.is_empty() {
            discover()?
        } else {
            cfg.board
        };
        if !wireless::valid_serial(&board) {
            return Err(io::Error::other("请在上位机中重新选择无线板卡"));
        }
        Transport::S2(board)
    } else {
        let peer = crate::address(cfg.mac.trim())
            .ok_or_else(|| io::Error::other("请在上位机中选择已配对的蓝牙设备"))?;
        let pin = supplied
            .or_else(|| crate::parse_pin(cfg.saved_code()?.as_bytes()).ok())
            .ok_or_else(|| io::Error::other("请提供该设备的六位固定码，或在上位机中记住配对码"))?;
        Transport::Bluetooth {
            peer,
            channel: cfg.channel,
            pin,
        }
    };
    Ok(SessionRuntime {
        medium,
        shell: None,
        kib: cfg.chunk,
        secs: cfg.timeout,
        wait: cfg.connect,
        socks_port: None,
        allow_proxy: false,
        exit_on_eof: true,
        stop_pipe: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_scan() -> io::Result<String> {
        panic!("a configured target must never fall back to a different device")
    }

    #[test]
    fn uses_only_the_selected_peers_client_code() {
        let mut cfg = Config::default();
        cfg.mac = "AA:BB:CC:DD:EE:FF".into();
        cfg.server = true;
        cfg.proxy_enabled = true;
        cfg.allow_proxy = true;
        cfg.channel = 19;
        cfg.fixed_code = "012345".into();
        assert!(client(cfg.clone(), None, no_scan).is_err());
        cfg.remember(Some("000012"));
        for (explicit, expected) in [(None, *b"000012"), (Some(*b"098765"), *b"098765")] {
            let s = client(cfg.clone(), explicit, no_scan).unwrap();
            assert!(s.exit_on_eof && s.shell.is_none() && !s.allow_proxy && s.socks_port.is_none());
            assert!(
                matches!(s.medium, Transport::Bluetooth {peer:0xaabbccddeeff, channel:19,pin} if pin == expected)
            );
        }
        assert!(client(cfg.clone(), Some(*b"01abc5"), no_scan).is_err());
        cfg.mac = "11:22:33:44:55:66".into();
        assert!(client(cfg, None, no_scan).is_err());
    }

    #[test]
    fn rejects_invalid_stdio_pin_before_target_lookup() {
        for wireless in [true, false] {
            let mut cfg = Config::default();
            cfg.wireless = wireless;
            for invalid in [*b"1abc56", *b"00001\n", [0xff; 6]] {
                let error = client(cfg.clone(), Some(invalid), no_scan)
                    .err()
                    .expect("bad prefix accepted");
                assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            }
        }
    }

    #[test]
    fn uses_saved_board_or_discovers_once_without_a_pin() {
        let mut cfg = Config::default();
        cfg.wireless = true;
        let s = client(cfg.clone(), None, || Ok("123456ABCDEF".into())).unwrap();
        assert!(matches!(s.medium, Transport::S2(b) if b == "123456ABCDEF"));
        assert!(client(cfg.clone(), None, || Err(io::Error::other("ambiguous"))).is_err());
        cfg.board = "123456abcdef".into();
        let s = client(cfg.clone(), Some(*b"001234"), no_scan).unwrap();
        assert!(matches!(s.medium, Transport::S2(b) if b == "123456abcdef"));
        cfg.board = "invalid".into();
        assert!(client(cfg, None, no_scan).is_err());
    }
}
