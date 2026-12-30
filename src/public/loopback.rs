//! Offline interoperability tests with the actual relay, bound to a private test port.
use super::*;
use std::{net::TcpListener, sync::mpsc, thread::JoinHandle};
use tokio::sync::oneshot;

const LIMIT: Duration = Duration::from_secs(6);

type Server = JoinHandle<Result<([u8; 32], NetLink), HandshakeError>>;

struct Relay {
    url: String,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Relay {
    fn start() -> Self {
        let (address, ready) = mpsc::sync_channel(1);
        let (stop, done) = oneshot::channel();
        let task = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    address.send(listener.local_addr().unwrap()).unwrap();
                    tokio::select! {
                        _=done=>{},
                        result=tautog_relay::run(listener,"/test".into())=>result.unwrap(),
                    }
                });
        });
        let url = format!("ws://{}/test", ready.recv_timeout(LIMIT).unwrap());
        Self { url, stop, task }
    }

    fn finish(self) {
        let _ = self.stop.send(());
        self.task.join().unwrap();
    }
}

fn connect(url: &str) -> NetLink {
    let mut link = NetLink::connect(url, LIMIT, LIMIT).unwrap();
    link.deadline = Some(Instant::now() + LIMIT);
    link
}

fn server(url: &str, name: &str, key: &SigningKey) -> (NetLink, Server) {
    let mut io = connect(url);
    let settings = Settings {
        name: name.into(),
        extra: vec![hex_encode(key.verifying_key().as_bytes())],
        seed: String::new(),
        url: DEFAULT_URL.into(),
        active: true,
    };
    let registration = Registration::start(&mut io, &settings).unwrap();
    let stop = io.duplicate();
    let task = thread::spawn(move || {
        registration.wait(&mut io, &|| Ok(()))?;
        let psk = registration.finish(&mut io)?;
        Ok((psk, io))
    });
    (stop, task)
}

#[test]
fn wss_sends_a_tls_client_hello_with_current_provider() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("wss://{}/test", listener.local_addr().unwrap());
    let observed = thread::spawn(move || {
        let deadline = Instant::now() + LIMIT;
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(LIMIT)).unwrap();
                    let mut prefix = [0; 6];
                    stream.read_exact(&mut prefix).unwrap();
                    return prefix;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("{e}"),
            }
        }
    });
    // Close at the ClientHello. This loopback endpoint has no certificate.
    assert!(NetLink::connect(&url, LIMIT, LIMIT).is_err());
    let prefix = observed.join().unwrap();
    assert_eq!((prefix[0], prefix[1], prefix[5]), (22, 3, 1));
}

#[test]
fn multiple_servers_discover_bind_and_exchange_while_reader_is_idle() {
    let relay = Relay::start();
    verify_duplex(&relay.url);
    relay.finish();
}

#[test]
#[ignore = "Run with python3 relay/test_wss.py and a disposable CA"]
fn wss_with_local_tls_proxy() {
    let port = std::env::var("TAUTOG_TEST_WSS_PORT")
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let url = format!("wss://127.0.0.1:{port}/test");
    assert!(valid_url(&url));
    verify_duplex(&url);
}

fn verify_duplex(url: &str) {
    let key = SigningKey::from_bytes(&[3; 32]);
    let mut settings = Settings::default();
    settings.set_key(&hex_encode(&key.to_bytes())).unwrap();
    let (alpha_stop, alpha) = server(url, "alpha", &key);
    let (beta_stop, beta) = server(url, "beta", &key);

    let mut directory = connect(url);
    let names = collect_hosts(&mut directory, &settings, Duration::from_millis(750)).unwrap();
    assert_eq!(names, ["alpha", "beta"]);
    drop(directory);

    let mut client = connect(url);
    let derived = client_handshake(&mut client, &settings, "alpha", &|| Ok(())).unwrap();
    let (expected, mut server) = alpha.join().unwrap().unwrap();
    crate::transport::tests::verify_public_records(&mut client, &mut server, &derived, &expected);
    beta_stop.stop();
    assert!(beta.join().unwrap().is_err());

    client.deadline = None;
    let mut writer = client.duplicate();
    let stop = client.duplicate();
    let (tx, rx) = mpsc::sync_channel(1);
    let read = thread::spawn(move || {
        let mut response = [0; 5];
        client.read_exact(&mut response).unwrap();
        tx.send(response).unwrap();
        client.read(&mut [0])
    });
    writer.wait_until_reading();
    let start = Instant::now();
    let send = thread::spawn(move || {
        writer.write_all(b"input")?;
        writer.flush()
    });
    let mut input = [0; 5];
    server.read_exact(&mut input).unwrap();
    assert_eq!(&input, b"input");
    assert!(start.elapsed() < Duration::from_secs(1));
    send.join().unwrap().unwrap();
    server.write_all(b"re").unwrap();
    server.write_all(b"ply").unwrap();
    assert_eq!(&rx.recv_timeout(LIMIT).unwrap(), b"reply");
    stop.wait_until_reading();
    stop.stop();
    assert_eq!(
        read.join().unwrap().unwrap_err().kind(),
        io::ErrorKind::ConnectionAborted
    );
    assert!(stop.duplicate().write_all(b"late").is_err());
    alpha_stop.stop();
}

#[test]
fn cancelling_an_unresponsive_websocket_wakes_a_blocked_writer() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/stall", listener.local_addr().unwrap());
    let (release, hold) = mpsc::channel::<()>();
    let peer = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(LIMIT)).unwrap();
        let _socket = tokio_tungstenite::tungstenite::accept(tcp).unwrap();
        let _ = hold.recv_timeout(LIMIT);
    });
    let mut link = NetLink::connect(&url, LIMIT, LIMIT).unwrap();
    let stop = link.duplicate();
    let (tx, rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let buf = [42; 8192];
        for _ in 0..8192 {
            if let Err(e) = link.write_all(&buf) {
                tx.send(e.kind()).unwrap();
                return;
            }
        }
        panic!("unexpectedly wrote 64 MiB to a stalled loopback peer");
    });
    assert!(matches!(
        rx.recv_timeout(Duration::from_millis(200)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    stop.stop();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        io::ErrorKind::ConnectionAborted
    );
    worker.join().unwrap();
    release.send(()).unwrap();
    peer.join().unwrap();
}
