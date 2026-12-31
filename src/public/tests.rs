use super::*;

#[test]
fn rejected_or_cancelled_requests_leave_the_board_untouched() {
    let owner = BoardUse::default();
    let serial = "001122334455";
    let never_open = || panic!("invalid parameters should be rejected before opening USB");
    for (ssid, pass) in [("", ""), ("wifi", "short"), ("bad\0name", "")] {
        let result = join_board(serial, ssid, pass, &owner.clone(), &never_open);
        assert_eq!(
            owner.finish_cli(result.map(drop)).unwrap_err().to_string(),
            "Wi-Fi 参数无效"
        );
    }
    assert!(open_board(serial, &Settings::default(), 5, &owner, &never_open).is_err());
    let cancel = || Err(io::ErrorKind::ConnectionAborted.into());
    assert!(join_board(serial, "wifi", "", &owner, &cancel).is_err());
    assert!(owner.serial().is_none());
    owner.finish_cli(Ok(())).unwrap();
    owner.clone().acquire(serial);
    assert_eq!(owner.serial(), Some(serial));
}

#[test]
fn frames_keep_following_bytes() {
    let mut raw = Vec::new();
    write_frame(&mut raw, SERVER, b"lab").unwrap();
    raw.extend_from_slice(b"tail");
    let mut cur = io::Cursor::new(raw);
    let (typ, payload) = read_frame(&mut cur).unwrap();
    assert_eq!((typ, payload.as_slice()), (SERVER, b"lab".as_slice()));
    let mut tail = [0; 4];
    cur.read_exact(&mut tail).unwrap();
    assert_eq!(&tail, b"tail");
}

#[test]
fn open_keeps_the_full_url_and_reserves_the_sync_token() {
    let url = format!("wss://a/{}", "b".repeat(112));
    let (packet, token) = open_packet(&url).unwrap();
    assert_eq!(&packet[..120], url.as_bytes());
    assert_eq!(packet[120..], token);
    assert_eq!(token[7] & 1, 1);
    assert!(open_packet(&(url + "x")).is_err());
    let (packet, _) = open_packet(DEFAULT_URL).unwrap();
    assert!(packet[DEFAULT_URL.len()..120].iter().all(|&b| b == 0));
}

#[test]
fn public_usb_sync_discards_previous_ok_and_wrong_markers_before_registration() {
    let (reader, mut board_tx) = io::pipe().unwrap();
    let (mut board_rx, writer) = io::pipe().unwrap();
    let mut pipe = Duplex { reader, writer };
    write_frame(&mut board_tx, OK, &[]).unwrap();
    board_tx.write_all(b"P2RXoldtokenP2RXnewtoken").unwrap();
    write_frame(&mut board_tx, FIND, b"tail").unwrap();
    drop(board_tx);
    sync_board(&mut pipe, b"newtoken").unwrap();
    let mut request = [0; 12];
    board_rx.read_exact(&mut request).unwrap();
    assert_eq!(&request, b"P2TXnewtoken");
    assert_eq!(read_frame(&mut pipe).unwrap(), (FIND, b"tail".to_vec()));
}

#[test]
fn bind_agrees_and_rejects_other_keys() {
    let server_key = SigningKey::from_bytes(&[9; 32]);
    let client_key = SigningKey::from_bytes(&[4; 32]);
    let allow = vec![client_key.verifying_key()];
    let (client_r, server_w) = io::pipe().unwrap();
    let (server_r, client_w) = io::pipe().unwrap();
    let name = "lab";
    let client = thread::spawn(move || {
        let mut io = Duplex {
            reader: client_r,
            writer: client_w,
        };
        finish_bind(&mut io, false, name, Some(&client_key), &[])
    });
    let mut server_io = Duplex {
        reader: server_r,
        writer: server_w,
    };
    let server = finish_bind(&mut server_io, true, name, Some(&server_key), &allow).unwrap();
    let client = client.join().unwrap().unwrap();
    assert_eq!(server, client);
    let stranger = SigningKey::from_bytes(&[5; 32]);
    let (client_r, server_w) = io::pipe().unwrap();
    let (server_r, client_w) = io::pipe().unwrap();
    let client = thread::spawn(move || {
        let mut io = Duplex {
            reader: client_r,
            writer: client_w,
        };
        finish_bind(&mut io, false, name, Some(&stranger), &[])
    });
    let mut server_io = Duplex {
        reader: server_r,
        writer: server_w,
    };
    let rejected = finish_bind(&mut server_io, true, name, None, &allow);
    let _ = client.join();
    assert!(matches!(rejected, Err(HandshakeError::Rejected)));
}

#[test]
fn gateway_configuration_problems_stop_but_disconnects_retry() {
    use crate::lifecycle::End;
    for code in [1, 4, 5, 6] {
        assert_eq!(End::from_io(&board_failure(code)), End::Configuration);
    }
    for code in [0, 2, 3] {
        assert_eq!(End::from_io(&board_failure(code)), End::Transport);
    }
}

struct Duplex {
    reader: io::PipeReader,
    writer: io::PipeWriter,
}
impl Read for Duplex {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}
impl Write for Duplex {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writer.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

#[test]
fn queued_offers_between_select_and_bind_are_consumed_exactly_once() {
    let key = SigningKey::from_bytes(&[8; 32]);
    let mut settings = Settings::default();
    settings.set_key(&hex_encode(&key.to_bytes())).unwrap();
    let (client_r, server_w) = io::pipe().unwrap();
    let (server_r, client_w) = io::pipe().unwrap();
    let client = thread::spawn(move || {
        let mut io = Duplex {
            reader: client_r,
            writer: client_w,
        };
        client_handshake(&mut io, &settings, "alpha", &|| Ok(()))
    });
    let mut io = Duplex {
        reader: server_r,
        writer: server_w,
    };
    assert_eq!(read_frame(&mut io).unwrap(), (CLIENT, vec![]));
    write_frame(&mut io, OK, &[]).unwrap();
    let (typ, body) = read_frame(&mut io).unwrap();
    assert_eq!((typ, body.len()), (FIND, 128));
    write_frame(&mut io, OFFER, b"alpha").unwrap();
    assert_eq!(read_frame(&mut io).unwrap(), (SELECT, b"alpha".to_vec()));
    for name in [b"beta".as_slice(), b"alpha"] {
        write_frame(&mut io, OFFER, name).unwrap();
    }
    write_frame(&mut io, BIND, &[]).unwrap();
    let server = finish_bind(&mut io, true, "alpha", None, &[key.verifying_key()]).unwrap();
    assert_eq!(server, client.join().unwrap().unwrap());
}

#[test]
fn default_wss_url_matches_the_deployed_host_and_relay_path() {
    let settings = Settings::default();
    assert_eq!(
        settings.url,
        format!("wss://tautog.guanyue233.cn{}", tautog_relay::DEFAULT_PATH)
    );
    assert!(valid_url(&settings.url));
}

fn check_test_relay() {
    let host = env::var("TAUTOG_TEST_RELAY_HOST").expect("set the intended relay hostname");
    assert_eq!(
        DEFAULT_URL,
        format!("wss://{host}{}", tautog_relay::DEFAULT_PATH)
    );
}

#[test]
#[ignore = "Requires TAUTOG_TEST_RELAY_HOST and a reachable deployment"]
fn deployed_wss_accepts_client_registration() {
    check_test_relay();
    let limit = Duration::from_secs(10);
    let mut link = NetLink::connect(DEFAULT_URL, limit, limit).unwrap();
    link.deadline = Some(Instant::now() + limit);
    // Stop at CLIENT/OK. Do not load user keys or send discovery to live hosts.
    register(&mut link, CLIENT, &[]).unwrap();
}

#[test]
#[ignore = "Requires TAUTOG_TEST_RELAY_HOST and an idle, provisioned TAUTOG_TEST_BOARD"]
fn deployed_board_exchanges_encrypted_records() {
    check_test_relay();
    let serial = env::var("TAUTOG_TEST_BOARD").expect("set the test board serial");
    let status = read_status(&Pipe::open(&serial, || Ok(())).unwrap()).unwrap();
    assert!(status.saved && !status.busy && !status.holding && status.state == 0);

    // Use a fresh identity in memory. No settings file, terminal or user data.
    let mut seed = [0; 32];
    rand::rngs::OsRng.fill_bytes(&mut seed);
    let key = SigningKey::from_bytes(&seed);
    seed.zeroize();
    let mut client_cfg = Settings::default();
    client_cfg.set_key(&hex_encode(&key.to_bytes())).unwrap();
    let public = hex_encode(key.verifying_key().as_bytes());
    let server_cfg = Settings {
        name: format!("test-{}", &public[..20]),
        extra: vec![public],
        url: DEFAULT_URL.into(),
        seed: String::new(),
        active: true,
    };
    let usage = BoardUse::default();
    let result = std::panic::catch_unwind(|| {
        let mut server = open_board(&serial, &server_cfg, 10, &usage, &|| Ok(())).unwrap();
        let cancel = server.duplicate();
        thread::scope(|scope| {
            // A USB bulk read has no deadline. Interrupt it if the peer fails.
            let (done, wait) = std::sync::mpsc::channel();
            scope.spawn(move || {
                if wait.recv_timeout(Duration::from_secs(40)).is_err() {
                    cancel.stop();
                }
            });
            let registration = server.register_board(&server_cfg).unwrap();
            // Keep the thread that submitted WinUSB reads alive for the whole exchange.
            let peer = scope.spawn(|| {
                let limit = Duration::from_secs(15);
                let mut client = NetLink::connect(DEFAULT_URL, limit, limit).unwrap();
                client.deadline = Some(Instant::now() + limit);
                let psk = client_handshake(&mut client, &client_cfg, &server_cfg.name, &|| Ok(()))
                    .unwrap();
                (client, psk)
            });
            registration.wait(&mut server, &|| Ok(())).unwrap();
            let server_psk = registration.finish(&mut server).unwrap();
            let (mut client, client_psk) = peer.join().unwrap();
            crate::transport::tests::verify_public_records(
                &mut client,
                &mut server,
                &client_psk,
                &server_psk,
            );
            done.send(()).unwrap();
        });
    });
    usage.finish_cli(Ok(())).unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn public_settings_require_complete_valid_current_fields() {
    let current = serde_json::to_value(Settings::default()).unwrap();
    assert!(Settings::decode(&serde_json::to_vec(&current).unwrap()).is_ok());
    assert!(valid_url("wss://[::1]:8443/test"));
    assert!(valid_url("wss://example.com/terminal"));
    for field in ["url", "name", "active", "seed", "extra"] {
        let mut broken = current.clone();
        broken.as_object_mut().unwrap().remove(field);
        assert!(Settings::decode(&serde_json::to_vec(&broken).unwrap()).is_err());
    }
    for (field, value) in [
        ("url", "ws://demo/test"),
        ("url", "wss:///test"),
        ("url", "wss://foo@demo/test"),
        ("url", "wss://demo:/test"),
        ("url", "wss://demo:0/test"),
        ("url", "wss://demo:65536/test"),
        ("url", "wss://demo:bad/test"),
        ("name", "bad\nname"),
        ("seed", "invalid"),
        ("old", ""),
    ] {
        let mut broken = current.clone();
        broken[field] = value.into();
        assert!(
            Settings::decode(&serde_json::to_vec(&broken).unwrap()).is_err(),
            "{field}"
        );
    }
    assert!(Settings::decode(b"[]").is_err());
    assert!(Settings::decode(b"{").is_err());
}

#[cfg(feature = "gui")]
#[test]
fn invalid_public_file_is_preserved_until_explicit_reset() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("public.json");
    let mut settings = Settings::default();
    settings.save_to(&path, false).unwrap();
    settings.set_key(&hex_encode(&[7; 32])).unwrap();
    settings.save_to(&path, false).unwrap();
    assert!(
        Settings::decode(&std::fs::read(&path).unwrap())
            .unwrap()
            .has_key()
    );
    let invalid = br#"{"active":true,"name":"preserve"}"#;
    std::fs::write(&path, invalid).unwrap();
    assert!(Settings::default().save_to(&path, false).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), invalid);
    Settings::default().save_to(&path, true).unwrap();
    assert!(
        !Settings::decode(&std::fs::read(&path).unwrap())
            .unwrap()
            .has_key()
    );
}

#[test]
fn reject_stale_or_invalid_board_layouts() {
    let mut status = [0; 64];
    assert!(parse_net(&status).is_err());
    status[45] = 2;
    assert!(parse_net(&status).is_ok());
    for (idx, value) in [
        (0, 7),
        (2, 2),
        (3, 33),
        (40, 7),
        (41, 17),
        (42, 2),
        (43, 2),
        (44, 2),
        (45, 1),
    ] {
        let mut invalid = status;
        invalid[idx] = value;
        assert!(parse_net(&invalid).is_err());
    }
    assert!(parse_net(&status[..63]).is_err());
}
