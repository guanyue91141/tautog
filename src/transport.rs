use crate::{
    proxy::{
        FRAME_PROXY_CLOSE, FRAME_PROXY_DATA, FRAME_PROXY_EOF, FRAME_PROXY_ERR, FRAME_PROXY_OK,
        FRAME_PROXY_OPEN, FRAME_PROXY_WINDOW, FRAME_TERM_DATA, MuxSender, ProxyHub, Stats,
        StatsReporter,
    },
    radio, wireless,
};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::{
    io::{self, Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroize;
type Cipher = Arc<Mutex<snow::TransportState>>;
const MAX: usize = 8192;
use crate::proxy::{FRAME_ACK, FRAME_END, FRAME_TERM_WINDOW, PtyInput};
const S2_PROLOGUE: &[u8] = b"tautog/s2/v3.3";
const PROTO_TERM: &[u8] = b"tautog/mux/v7";
const PROTO_MUX: &[u8] = b"tautog/mux/v7+proxy";

enum SessionMode {
    Terminal,
    Mux { allow_proxy: bool },
}

trait Link: Read + Write + Send + Sync + Sized + 'static {
    fn duplicate(&self) -> io::Result<Self>;
    fn stop(&self);
}
fn send(w: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX {
        return Err(io::Error::other("数据帧过长"));
    }
    let mut buf = Vec::with_capacity(bytes.len() + 2);
    buf.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    buf.extend_from_slice(bytes);
    for part in buf.chunks(MAX) {
        w.write_all(part)?
    }
    w.flush()
}
fn recv(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut hdr = [0; 2];
    r.read_exact(&mut hdr)?;
    let len = u16::from_be_bytes(hdr) as usize;
    if !(1..=MAX).contains(&len) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "无效的数据帧"));
    }
    let mut data = vec![0; len];
    r.read_exact(&mut data)?;
    Ok(data)
}

// Credential rejection is a peer-verification result, never an I/O error
// category. The listener's attempt budget depends on this distinction.
#[derive(Debug)]
pub(crate) enum HandshakeError {
    Rejected,
    BeforeAuth(io::Error),
    Negotiation(io::Error),
}
impl From<io::Error> for HandshakeError {
    fn from(error: io::Error) -> Self {
        Self::BeforeAuth(error)
    }
}

// SPAKE2 derives a fresh key from the code. Noise confirms it and protects every record.
fn handshake(
    stream: &mut (impl Read + Write),
    pin: [u8; 6],
    server: bool,
    proxy_flag: bool,
) -> Result<(Cipher, SessionMode), HandshakeError> {
    let password = Password::new(pin);
    let a = Identity::new(b"tautog/client/v3");
    let b = Identity::new(b"tautog/server/v3");
    let (state, hello) = if server {
        Spake2::<Ed25519Group>::start_b(&password, &a, &b)
    } else {
        Spake2::<Ed25519Group>::start_a(&password, &a, &b)
    };
    send(stream, &hello)?;
    let key = state
        .finish(&recv(stream)?)
        .map_err(|_| HandshakeError::Rejected)?;
    noise(stream, &key, b"tautog/v3.3", server, proxy_flag)
}

fn noise(
    stream: &mut (impl Read + Write),
    key: &[u8],
    prologue: &[u8],
    server: bool,
    proxy_flag: bool,
) -> Result<(Cipher, SessionMode), HandshakeError> {
    let cipher = authenticate_noise(stream, key, prologue, server)?;
    let mode =
        negotiate_mode(stream, &cipher, server, proxy_flag).map_err(HandshakeError::Negotiation)?;
    Ok((cipher, mode))
}

fn authenticate_noise(
    stream: &mut (impl Read + Write),
    key: &[u8],
    prologue: &[u8],
    server: bool,
) -> Result<Cipher, HandshakeError> {
    let builder = snow::Builder::new(
        "Noise_NNpsk0_25519_ChaChaPoly_SHA256"
            .parse()
            .map_err(io::Error::other)?,
    )
    .psk(0, key)
    .prologue(prologue);
    let mut hs = if server {
        builder.build_responder()
    } else {
        builder.build_initiator()
    }
    .map_err(io::Error::other)?;
    let mut buf = [0; MAX];
    while !hs.is_handshake_finished() {
        if hs.is_my_turn() {
            let len = hs.write_message(&[], &mut buf).map_err(io::Error::other)?;
            send(stream, &buf[..len])?;
        } else {
            hs.read_message(&recv(stream)?, &mut buf)
                .map_err(|_| HandshakeError::Rejected)?;
        }
    }
    let state = hs.into_transport_mode().map_err(io::Error::other)?;
    Ok(Arc::new(Mutex::new(state)))
}

fn negotiate_mode(
    stream: &mut (impl Read + Write),
    key: &Cipher,
    server: bool,
    proxy_flag: bool,
) -> io::Result<SessionMode> {
    if server {
        match receive_record(stream, key)?.as_slice() {
            PROTO_TERM => Ok(SessionMode::Terminal),
            PROTO_MUX => {
                send_record(
                    stream,
                    key,
                    if proxy_flag { b"proxy:1" } else { b"proxy:0" },
                )?;
                Ok(SessionMode::Mux {
                    allow_proxy: proxy_flag,
                })
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "未知的会话模式，请检查两端程序版本",
            )),
        }
    } else if proxy_flag {
        send_record(stream, key, PROTO_MUX)?;
        match receive_record(stream, key)?.as_slice() {
            b"proxy:1" => Ok(SessionMode::Mux { allow_proxy: true }),
            b"proxy:0" => Ok(SessionMode::Mux { allow_proxy: false }),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "代理协商响应无效，请检查两端程序版本",
            )),
        }
    } else {
        send_record(stream, key, PROTO_TERM)?;
        Ok(SessionMode::Terminal)
    }
}

fn mux_upload_term(
    mut reader: impl Read,
    sender: MuxSender,
    kib: u8,
    server: bool,
) -> io::Result<()> {
    // A shell may intentionally stop consuming keyboard input. Only the
    // output side has a progress deadline, reset on actual consumption.
    const STALL: Duration = Duration::from_secs(15);
    let mut plain = vec![0; (kib as usize * 1024).min(MAX - 17)];
    loop {
        match reader.read(&mut plain) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(io::Error::new(e.kind(), format!("终端读取失败：{e}"))),
            Ok(0) if server => return sender.finish_output(STALL),
            Ok(0) => return Ok(()),
            Ok(n) => {
                if !sender.send_terminal(&plain[..n], server.then_some(STALL))? {
                    return Ok(());
                }
            }
        }
    }
}

fn run_mux<R: Read, W: Write + Send + 'static>(
    mut reader: R,
    mut writer: W,
    key: Cipher,
    sender: MuxSender,
    hub: ProxyHub,
    mut term_out: impl Write,
    on_stop: impl Fn() + Send + Clone + 'static,
) -> io::Result<End> {
    let tx_stats = hub.stats.clone();
    let tx_sender = sender.clone();
    let tx_key = key.clone();
    let tx_stop = on_stop.clone();
    // Preserve the initiating error before shutdown wakes the opposite direction.
    let outcome = Arc::new(Mutex::new(None));
    let sent = outcome.clone();
    // The acknowledgement deadline starts only after the final record is
    // written, never while earlier output is still draining.
    let (disarm, timer) = mpsc::channel::<()>();
    let mut timer = Some(timer);
    let tx = thread::spawn(move || {
        let mut buf = [0; MAX];
        while let Some(plain) = tx_sender.recv_next() {
            if plain.len() > MAX - 16 {
                sent.lock().unwrap().get_or_insert(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "发送帧过长",
                )));
                break;
            }
            let Ok(len) = tx_key.lock().unwrap().write_message(&plain, &mut buf) else {
                sent.lock().unwrap().get_or_insert(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "会话加密失败",
                )));
                break;
            };
            if let Err(e) = send(&mut writer, &buf[..len]) {
                sent.lock().unwrap().get_or_insert(Err(e));
                break;
            }
            if matches!(plain.as_slice(), [FRAME_END] | [FRAME_ACK])
                && let Some(timer) = timer.take()
            {
                let expire = tx_stop.clone();
                let cause = sent.clone();
                let reply = plain[0] == FRAME_ACK;
                thread::spawn(move || {
                    if matches!(
                        timer.recv_timeout(Duration::from_secs(3)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        if !reply {
                            cause.lock().unwrap().get_or_insert(Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "未收到会话结束确认",
                            )));
                        }
                        expire();
                    }
                });
            }
            tx_stats
                .wire_tx
                .fetch_add((len + 2) as u64, std::sync::atomic::Ordering::Relaxed);
        }
        tx_sender.close();
        tx_stop();
    });

    let mut buf = [0; MAX];
    let mut remote_end = false;
    let result = loop {
        let data = match recv(&mut reader) {
            Ok(d) => d,
            Err(_) if remote_end => break Ok(()),
            Err(e) => break Err(e),
        };
        hub.stats.wire_rx.fetch_add(
            (data.len() + 2) as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        let n = match key.lock().unwrap().read_message(&data, &mut buf) {
            Ok(n) => n,
            Err(e) => break Err(io::Error::other(e)),
        };
        if n == 0 {
            continue;
        }
        match buf[0] {
            FRAME_END if n == 1 && !remote_end => {
                // Reply first and let the initiator close the transport after
                // receiving ACK. USB write completion alone is not delivery.
                remote_end = true;
                sender.acknowledge();
            }
            FRAME_ACK if n == 1 && sender.finishing() => break Ok(()),
            _ if sender.finishing() => continue,
            FRAME_TERM_WINDOW
                if n == 5
                    && sender.return_credit(
                        u32::from_be_bytes(buf[1..5].try_into().unwrap()) as usize
                    ) => {}
            FRAME_TERM_DATA => {
                if let Err(e) = term_out
                    .write_all(&buf[1..n])
                    .and_then(|()| term_out.flush())
                {
                    break Err(e);
                }
            }
            kind @ (FRAME_PROXY_OPEN | FRAME_PROXY_OK | FRAME_PROXY_ERR | FRAME_PROXY_DATA
            | FRAME_PROXY_CLOSE | FRAME_PROXY_WINDOW | FRAME_PROXY_EOF) => {
                if let Err(e) = hub.handle_frame(kind, &buf[1..n]) {
                    break Err(e);
                }
            }
            #[cfg(feature = "gui")]
            crate::desktop::STATE..=crate::desktop::CANCEL => {
                if let Err(err) = sender.deliver_desktop(&buf[..n]) {
                    break Err(err);
                }
            }
            // A headless endpoint never announces a desktop of its own.
            #[cfg(not(feature = "gui"))]
            crate::desktop::STATE if crate::desktop::valid(&buf[..n]) => {}
            _ => break Err(io::Error::new(io::ErrorKind::InvalidData, "未知的会话消息")),
        }
    };
    outcome.lock().unwrap().get_or_insert(result);
    drop(disarm);
    sender.close();
    hub.close_all();
    on_stop();
    tx.join()
        .map_err(|_| io::Error::other("发送线程异常退出"))?;
    outcome.lock().unwrap().take().unwrap().map(
        |()| {
            if remote_end { End::Peer } else { End::Shell }
        },
    )
}

fn proxy_listener(socks_port: Option<u16>) -> io::Result<Option<TcpListener>> {
    socks_port
        .map(|port| {
            TcpListener::bind(("127.0.0.1", port))
                .map_err(|e| io::Error::other(format!("SOCKS5 端口 {port} 启动失败：{e}")))
        })
        .transpose()
}

use crate::lifecycle::{End, Phase, emit};
use std::sync::OnceLock;

pub enum Transport {
    Bluetooth {
        peer: u64,
        channel: u8,
        pin: [u8; 6],
    },
    S2(String),
    PublicServer {
        serial: String,
        usage: crate::public::BoardUse,
    },
    PublicClient {
        name: String,
    },
}
enum Connection {
    Bluetooth(radio::Link),
    S2(wireless::Link),
    Public(crate::public::Endpoint),
}
impl Read for Connection {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Bluetooth(x) => x.read(b),
            Self::S2(x) => x.read(b),
            Self::Public(x) => x.read(b),
        }
    }
}
impl Write for Connection {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        match self {
            Self::Bluetooth(x) => x.write(b),
            Self::S2(x) => x.write(b),
            Self::Public(x) => x.write(b),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Bluetooth(x) => x.flush(),
            Self::S2(x) => x.flush(),
            Self::Public(x) => x.flush(),
        }
    }
}
impl Link for Connection {
    fn duplicate(&self) -> io::Result<Self> {
        Ok(match self {
            Self::Bluetooth(x) => Self::Bluetooth(x.duplicate()?),
            Self::S2(x) => Self::S2(x.duplicate()),
            Self::Public(x) => Self::Public(x.duplicate()),
        })
    }
    fn stop(&self) {
        match self {
            Self::Bluetooth(x) => x.stop(),
            Self::S2(x) => x.stop(),
            Self::Public(x) => x.stop(),
        }
    }
}

type Outcome = (End, String);
#[derive(Default)]
struct Cancellation {
    #[cfg(feature = "gui")]
    desktop: Mutex<Option<crate::stop_pipe::Port>>,
    first: OnceLock<Outcome>,
    handle: Mutex<Option<Connection>>,
    active: Mutex<Option<MuxSender>>,
    shell_exited: Arc<std::sync::atomic::AtomicBool>,
}
impl Cancellation {
    fn shell_exit(&self) {
        let active = self.active.lock().unwrap();
        self.shell_exited
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(sender) = active.as_ref() {
            sender.close_input();
        }
    }

    fn activate(&self, sender: &MuxSender) -> io::Result<()> {
        let mut active = self.active.lock().unwrap();
        self.check()?;
        if self.shell_exited.load(std::sync::atomic::Ordering::Acquire) {
            sender.close_input();
        }
        *active = Some(sender.clone());
        Ok(())
    }

    fn request_stop(self: &Arc<Self>) {
        if self.first.set((End::Stopped, "已停止".into())).is_err() {
            return;
        }
        let sender = self.active.lock().unwrap().clone();
        if let Some(sender) = sender {
            sender.stop();
            // Keep the GUI kill fallback independent of a blocked write.
            let weak = Arc::downgrade(self);
            thread::spawn(move || {
                thread::sleep(crate::lifecycle::GRACE);
                if let Some(cancel) = weak.upgrade() {
                    cancel.detach();
                }
            });
        } else {
            self.detach();
        }
    }

    fn cancel(&self, end: End, message: impl Into<String>) {
        if self.first.set((end, message.into())).is_ok() {
            self.detach();
        }
    }
    fn check(&self) -> io::Result<()> {
        if self.first.get().is_some() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(())
    }

    fn install(&self, link: &Connection) -> io::Result<()> {
        let mut slot = self.handle.lock().unwrap();
        self.check()?;
        *slot = Some(link.duplicate()?);
        Ok(())
    }
    fn detach(&self) {
        if let Some(link) = self.handle.lock().unwrap().take() {
            link.stop();
        }
    }
}

enum Credential {
    Pin([u8; 6]),
    Board(wireless::Key),
    Public(Box<crate::public::Settings>, String),
}
struct Listener {
    socket: radio::Link,
    peer: u64,
}
impl Listener {
    fn accept(self) -> io::Result<radio::Link> {
        loop {
            let (link, peer) = self.socket.accept()?;
            if peer == self.peer {
                return Ok(link);
            }
            link.stop();
        }
    }
}

impl Transport {
    fn open(
        self,
        server: bool,
        secs: u8,
        wait: u8,
        cancel: &Arc<Cancellation>,
    ) -> io::Result<(Connection, Credential)> {
        match self {
            Transport::Bluetooth { peer, channel, pin } => {
                // A worker lives for one attempt. Native connect/accept can block;
                // its result channel is detached on cancellation and dies with the worker.
                let (tx, rx) = mpsc::sync_channel(1);
                thread::spawn(move || {
                    let result = if server {
                        radio::listen(channel).and_then(|socket| {
                            emit(Phase::Listening, None, None, "蓝牙正在监听");
                            Listener { socket, peer }.accept()
                        })
                    } else {
                        radio::connect(peer, channel)
                    };
                    let _ = tx.send(result);
                });
                let start = Instant::now();
                let link = loop {
                    cancel.check()?;
                    if !server && start.elapsed() >= Duration::from_secs(wait.into()) {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "蓝牙连接超时"));
                    }
                    match rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(result) => break result?,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(_) => return Err(io::Error::other("蓝牙连接线程退出")),
                    }
                };
                link.timeout(secs)?;
                Ok((Connection::Bluetooth(link), Credential::Pin(pin)))
            }
            Transport::S2(serial) => {
                let (link, key) = wireless::Link::open(&serial, secs, server, || cancel.check())?;
                Ok((Connection::S2(link), Credential::Board(key)))
            }
            Transport::PublicServer { serial, usage } => {
                let settings = Box::new(crate::public::Settings::load()?);
                let link = crate::public::open_board(&serial, &settings, secs, &usage, &|| {
                    cancel.check()
                })?;
                Ok((
                    Connection::Public(link),
                    Credential::Public(settings, String::new()),
                ))
            }
            Transport::PublicClient { name } => {
                let settings = Box::new(crate::public::Settings::load()?);
                if !settings.has_key() {
                    return Err(io::Error::other("请先导入客户端私钥"));
                }
                let link = dial_public(cancel, settings.url.clone(), wait, secs)?;
                Ok((Connection::Public(link), Credential::Public(settings, name)))
            }
        }
    }
}

fn dial_public(
    cancel: &Arc<Cancellation>,
    url: String,
    wait: u8,
    secs: u8,
) -> io::Result<crate::public::Endpoint> {
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let _ = tx.send(crate::public::dial(&url, wait, secs));
    });
    let start = Instant::now();
    loop {
        cancel.check()?;
        if start.elapsed() >= Duration::from_secs(u64::from(wait)) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "公网连接超时"));
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => return Err(io::Error::other("公网连接失败")),
        }
    }
}
fn with_timeout<T, E: From<io::Error>>(
    cancel: &Arc<Cancellation>,
    wait: u8,
    message: &'static str,
    run: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let timer = cancel.clone();
    let (tx, rx) = mpsc::channel();
    let h = thread::spawn(move || {
        if matches!(
            rx.recv_timeout(Duration::from_secs(wait.into())),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            timer.cancel(End::Timeout, message);
        }
    });
    let ret = run();
    let _ = tx.send(());
    let _ = h.join();
    if cancel.first.get().is_some() {
        return Err(io::Error::from(io::ErrorKind::ConnectionAborted).into());
    }
    ret
}

// A failed PTY launch is already a final outcome. Its notification is
// best effort: release a stalled transport without changing the outcome.
fn cleanup_until(cancel: &Cancellation, limit: Duration, run: impl FnOnce() -> io::Result<()>) {
    thread::scope(|scope| {
        let (done, wait) = mpsc::channel::<()>();
        scope.spawn(move || {
            if matches!(
                wait.recv_timeout(limit),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                cancel.detach();
            }
        });
        let _ = run();
        drop(done);
    });
}

fn send_record(link: &mut impl Write, key: &Cipher, msg: &[u8]) -> io::Result<()> {
    let mut buf = [0; MAX];
    let n = key
        .lock()
        .unwrap()
        .write_message(msg, &mut buf)
        .map_err(io::Error::other)?;
    send(link, &buf[..n])
}

fn receive_record(link: &mut impl Read, key: &Cipher) -> io::Result<Vec<u8>> {
    let data = recv(link)?;
    let mut buf = vec![0; MAX];
    let n = key
        .lock()
        .unwrap()
        .read_message(&data, &mut buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "会话记录无效"))?;
    buf.truncate(n);
    Ok(buf)
}

fn confirm_terminal(
    link: &mut Connection,
    key: &Cipher,
    cancel: &Arc<Cancellation>,
    wait: u8,
) -> Result<[u8; 16], Outcome> {
    let confirm = with_timeout(cancel, wait, "等待终端启动超时", || {
        receive_record(link, key)
    })
    .map_err(io_failure)?;
    match confirm.as_slice() {
        bytes if bytes.len() == 21 && bytes.starts_with(b"ready") => {
            Ok(bytes[5..].try_into().unwrap())
        }
        b"failed" => {
            cleanup_until(cancel, Duration::from_secs(3), || {
                send_record(link, key, &[FRAME_ACK])?;
                let _ = recv(link);
                Ok(())
            });
            Err((End::ShellFailed, "服务端无法创建终端".into()))
        }
        _ => Err((End::Protocol, "未知的终端启动状态".into())),
    }
}

fn notify_failure(link: &mut Connection, key: &Cipher, cancel: &Cancellation) {
    cleanup_until(cancel, Duration::from_secs(3), || {
        send_record(link, key, b"failed")?;
        if receive_record(link, key)? != [FRAME_ACK] {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    });
}

pub struct SessionRuntime {
    pub medium: Transport,
    pub shell: Option<u8>,
    pub kib: u8,
    pub secs: u8,
    pub wait: u8,
    pub socks_port: Option<u16>,
    pub allow_proxy: bool,
    pub exit_on_eof: bool,
    #[cfg(feature = "gui")]
    pub stop_pipe: Option<crate::stop_pipe::StopReader>,
}
fn io_failure(e: io::Error) -> Outcome {
    (End::from_io(&e), e.to_string())
}

fn forward_input(
    mut source: impl Read,
    mut dest: impl Write,
    close: bool,
    cancel: &Arc<Cancellation>,
) {
    let mut buf = [0; 8192];
    loop {
        match source.read(&mut buf) {
            Ok(0) => {
                if close {
                    cancel.request_stop();
                }
                return;
            }
            Ok(n) => {
                if let Err(e) = dest.write_all(&buf[..n]) {
                    // The pump drops the read end when a session finishes.
                    if e.kind() != io::ErrorKind::BrokenPipe {
                        cancel.cancel(End::from_io(&e), format!("终端输入写入失败：{e}"));
                    }
                    return;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                cancel.cancel(End::from_io(&e), format!("标准输入读取失败：{e}"));
                return;
            }
        }
    }
}
fn handshake_failure(e: HandshakeError, server: bool) -> Outcome {
    match e {
        HandshakeError::Rejected => (End::Authentication, "身份验证失败，请核对设备和凭据".into()),
        HandshakeError::BeforeAuth(e) if !server && e.kind() == io::ErrorKind::UnexpectedEof => (
            End::Authentication,
            "验证完成前对端已关闭，请核对目标、凭据和设备连接".into(),
        ),
        HandshakeError::BeforeAuth(e) | HandshakeError::Negotiation(e) => io_failure(e),
    }
}
impl SessionRuntime {
    pub fn execute(self) -> Outcome {
        let cancel = Arc::new(Cancellation::default());
        let start = Instant::now();
        let result = self.run(&cancel);
        cancel.detach();
        let mut out = cancel.first.get().cloned().unwrap_or_else(|| match result {
            Ok(()) => (End::Peer, "对端已结束会话".into()),
            Err(e) => e,
        });
        out.1
            .push_str(&format!(" · 用时 {:.1} 秒", start.elapsed().as_secs_f32()));
        out
    }
    fn run(self, cancel: &Arc<Cancellation>) -> Result<(), Outcome> {
        let server = self.shell.is_some();
        let proxy = if server {
            self.allow_proxy
        } else {
            self.socks_port.is_some()
        };
        let listener =
            proxy_listener(self.socks_port).map_err(|e| (End::Configuration, e.to_string()))?;
        let (input, pending) = io::pipe().map_err(io_failure)?;
        let close = self.exit_on_eof;
        #[cfg(feature = "gui")]
        let close = close && self.stop_pipe.is_none();
        #[cfg(feature = "gui")]
        if let Some(pipe) = self.stop_pipe {
            *cancel.desktop.lock().unwrap() = Some(pipe.desktop);
            let mut reader = pipe.stop;
            let stop = cancel.clone();
            thread::spawn(move || {
                let _ = reader.read_exact(&mut [0]);
                stop.request_stop();
            });
        }
        let eof = cancel.clone();
        thread::spawn(move || {
            if server {
                forward_input(io::stdin().lock(), io::sink(), close, &eof);
            } else {
                forward_input(io::stdin().lock(), pending, close, &eof);
            }
        });
        emit(
            if server {
                Phase::Preparing
            } else {
                Phase::Connecting
            },
            None,
            None,
            if server {
                "正在准备监听"
            } else {
                "正在连接设备"
            },
        );
        let (mut link, cred) = self
            .medium
            .open(server, self.secs, self.wait, cancel)
            .map_err(io_failure)?;
        cancel.install(&link).map_err(io_failure)?;
        if let Connection::S2(s) = &mut link {
            with_timeout(cancel, 5, "USB 同步超时", || s.synchronize()).map_err(io_failure)?;
            if server {
                emit(Phase::Listening, None, None, "无线正在监听，等待配套板卡");
                s.wait_ready().map_err(io_failure)?;
            } else {
                with_timeout(cancel, self.wait, "等待对端监听超时", || {
                    s.wait_ready()
                })
                .map_err(io_failure)?;
            }
        }
        emit(Phase::Authenticating, None, None, "正在验证对端");
        let (key, mode) = match cred {
            Credential::Pin(pin) => with_timeout(cancel, self.wait, "身份验证超时", || {
                handshake(&mut link, pin, server, proxy)
            }),
            Credential::Board(key) => with_timeout(cancel, self.wait, "身份验证超时", || {
                noise(&mut link, &*key, S2_PROLOGUE, server, proxy)
            }),
            Credential::Public(settings, name) => {
                let psk_result = match &mut link {
                    Connection::Public(ep) if server => {
                        with_timeout(cancel, self.wait, "公网登记超时", || {
                            crate::public::Registration::start(ep, &settings)
                                .map_err(HandshakeError::from)
                        })
                        .and_then(|registration| {
                            emit(Phase::Listening, None, None, "公网已登记，等待客户端");
                            registration.wait(ep, &|| cancel.check())?;
                            with_timeout(cancel, self.wait, "身份验证超时", || {
                                registration.finish(ep)
                            })
                        })
                    }
                    Connection::Public(ep) => {
                        with_timeout(cancel, self.wait, "身份验证超时", || {
                            crate::public::client_handshake(ep, &settings, &name, &|| {
                                cancel.check()
                            })
                        })
                    }
                    _ => Err(io::Error::other("公网通道无效").into()),
                };
                psk_result.and_then(|mut psk| {
                    let result = with_timeout(cancel, self.wait, "身份验证超时", || {
                        noise(&mut link, &psk, crate::public::PROLOGUE, server, proxy)
                    });
                    psk.zeroize();
                    result
                })
            }
        }
        .map_err(|e| handshake_failure(e, server))?;
        let allowed = match mode {
            SessionMode::Terminal => None,
            SessionMode::Mux { allow_proxy } => Some(allow_proxy),
        };
        if let Some(shell) = self.shell {
            terminal(link, key, self.kib, shell, allowed, cancel)
        } else {
            // The encrypted confirmation is written only after PTY creation succeeds.
            let tag = confirm_terminal(&mut link, &key, cancel, self.wait)?;
            if std::env::var_os("TAUTOG_SESSION").is_some() {
                let mut stdout = io::stdout().lock();
                stdout
                    .write_all(&tag)
                    .and_then(|()| stdout.flush())
                    .map_err(io_failure)?;
            }
            emit(Phase::Active, None, allowed, "已接入远程终端");
            let io = Streams {
                reader: input,
                writer: crate::terminal_output::stdout().map_err(io_failure)?,
                listener,
            };
            pump(link, key, self.kib, allowed, io, cancel, false).map_err(io_failure)
        }
    }
}
struct Streams<R, W> {
    reader: R,
    writer: W,
    listener: Option<TcpListener>,
}
fn pump<R: Read + Send + 'static, W: Write + Send + 'static>(
    link: Connection,
    key: Cipher,
    kib: u8,
    allowed: Option<bool>,
    streams: Streams<R, W>,
    cancel: &Arc<Cancellation>,
    server: bool,
) -> io::Result<()> {
    let writer = link.duplicate()?;
    let stop = Arc::new(link.duplicate()?);
    let stats = Arc::new(Stats::default());
    let _reporter = std::env::var_os("TAUTOG_SESSION").map(|_| StatsReporter::start(stats.clone()));
    let sender = MuxSender::new();
    #[cfg(feature = "gui")]
    if let Some(port) = cancel.desktop.lock().unwrap().take() {
        sender.attach_desktop(port);
    }
    let hub = ProxyHub::new(sender.clone(), stats, allowed == Some(true), server, kib);
    if let Some(listener) = streams.listener {
        hub.clone().serve_socks_listener(listener)?;
    }
    if let Err(err) = cancel.activate(&sender) {
        hub.close_all();
        return Err(err);
    }
    let output: Box<dyn Write> = if server {
        Box::new(PtyInput::start(streams.writer, sender.clone()))
    } else {
        Box::new(crate::terminal_output::Display::start(
            streams.writer,
            sender.clone(),
        ))
    };
    let outgoing = sender.clone();
    let upload_cancel = cancel.clone();
    thread::spawn(move || {
        if let Err(err) = mux_upload_term(streams.reader, outgoing, kib, server) {
            upload_cancel.cancel(End::from_io(&err), err.to_string());
        }
    });
    let result = run_mux(link, writer, key, sender, hub, output, move || stop.stop());
    cancel.active.lock().unwrap().take();
    // A local Shell EOF is final only after the remote confirms receipt.
    // An explicit stop, if requested, already owns the outcome.
    if server && matches!(result, Ok(End::Shell)) {
        let _ = cancel.first.set((End::Shell, "终端已退出".into()));
    }
    result.map(|_| ())
}
#[cfg(target_os = "linux")]
pub(crate) fn bash_prompts(cmd: &mut CommandBuilder, token: u128) {
    // PS1 can be redrawn without completing a command. Emit ready only
    // from PROMPT_COMMAND. A user-initiated Readline binding independently
    // clears the actual input line and acknowledges this handoff's ID.
    let tag = format!("{token:032x}");
    cmd.arg("--norc");
    let setup = r#"export -n PS0 PS1 PS2 PROMPT_COMMAND
__tautog_release() {
    local id
    READLINE_LINE=
    READLINE_POINT=0
    if IFS= builtin read -rsN 16 -t 2 id && [[ $id =~ ^[0-9a-f]{16}$ ]]; then
        builtin printf '\033]777;@TAG@;release;%s\007' "$id"
    fi
}
builtin bind -x '"\C-x\C-]":__tautog_release'
PROMPT_COMMAND='builtin printf "\033]777;@TAG@;ready;%s\007" "$?"'
builtin printf '\033]777;@TAG@;ready;0\007'"#;
    cmd.env("PROMPT_COMMAND", setup.replace("@TAG@", &tag));
    cmd.env("PS0", format!(r"\e]777;{tag};begin\a"));
    cmd.env("PS1", r"\u@\h:\w\$ ");
    cmd.env("PS2", format!(r"\[\e]777;{tag};more\a\]> "));
}

fn terminal(
    mut link: Connection,
    key: Cipher,
    kib: u8,
    shell: u8,
    allowed: Option<bool>,
    cancel: &Arc<Cancellation>,
) -> Result<(), Outcome> {
    let token = if cfg!(target_os = "linux") && shell == 0 {
        rand::random::<u128>().max(1)
    } else {
        0
    };
    let create = || -> io::Result<_> {
        #[cfg(target_os = "linux")]
        let programs = ["/bin/bash", "/bin/zsh", "/bin/sh"];
        #[cfg(windows)]
        let programs = ["cmd.exe", "powershell.exe", "powershell.exe"];
        let mut cmd = CommandBuilder::new(programs[shell as usize]);
        #[cfg(target_os = "linux")]
        {
            if shell == 0 {
                bash_prompts(&mut cmd, token);
            }
            cmd.arg("-i");
        }
        #[cfg(all(test, target_os = "linux"))]
        cmd.env("HISTFILE", "/dev/null");
        #[cfg(windows)]
        if shell == 2 {
            cmd.arg("-NoProfile");
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env_remove("TAUTOG_SESSION");
        cmd.env_remove("TAUTOG_GUI_PIPE");
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(io::Error::other)?;
        #[cfg(target_os = "linux")]
        let (reader, writer) =
            crate::pty_reader::ShellReader::open(&*pair.master, cancel.shell_exited.clone())?;
        #[cfg(windows)]
        let reader = pair.master.try_clone_reader().map_err(io::Error::other)?;
        #[cfg(windows)]
        let writer = pair.master.take_writer().map_err(io::Error::other)?;
        let child = pair.slave.spawn_command(cmd).map_err(io::Error::other)?;
        drop(pair.slave);
        Ok((
            pair.master,
            child,
            Streams {
                reader,
                writer,
                listener: None,
            },
        ))
    };
    let (master, mut child, streams) = create().map_err(|e| {
        notify_failure(&mut link, &key, cancel);
        (End::ShellFailed, format!("终端启动失败：{e}"))
    })?;
    let mut ready = b"ready".to_vec();
    ready.extend_from_slice(&token.to_be_bytes());
    let confirmation = send_record(&mut link, &key, &ready);
    // ConPTY can retain the output pipe after CMD has exited. Observe the
    // actual process and release its console while the output reader drains.
    let (stop_child, finish) = mpsc::channel::<()>();
    let lifecycle = cancel.clone();
    let monitor = thread::spawn(move || {
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                Ok(None) => {}
            }
            if !matches!(
                finish.recv_timeout(Duration::from_millis(30)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
        lifecycle.shell_exit();
        drop(master);
    });
    let result = confirmation.and_then(|()| {
        emit(Phase::Active, None, allowed, "设备已接入");
        pump(link, key, kib, allowed, streams, cancel, true)
    });
    drop(stop_child);
    monitor
        .join()
        .map_err(|_| (End::Worker, "终端回收失败".into()))?;
    result.map_err(io_failure)
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::net::TcpStream;

    // Exercise the same Noise handshake and record framing over the selected
    // relay sockets, without a USB device or a real shell.
    pub(crate) fn verify_public_records(
        client: &mut (impl Read + Write),
        server: &mut (impl Read + Write + Send),
        client_psk: &[u8; 32],
        server_psk: &[u8; 32],
    ) {
        use crate::public::PROLOGUE;
        thread::scope(|scope| {
            scope.spawn(move || {
                let (key, mode) = noise(server, server_psk, PROLOGUE, true, true).unwrap();
                assert!(matches!(mode, SessionMode::Mux { allow_proxy: true }));
                let data = receive_record(server, &key).unwrap();
                assert_eq!(data, vec![8; MAX - 16]);
                send_record(server, &key, b"confirmed").unwrap();
            });
            let (key, mode) = noise(client, client_psk, PROLOGUE, false, true).unwrap();
            assert!(matches!(mode, SessionMode::Mux { allow_proxy: true }));
            send_record(client, &key, &[8; MAX - 16]).unwrap();
            assert_eq!(receive_record(client, &key).unwrap(), b"confirmed");
        });
    }

    #[cfg(feature = "gui")]
    #[test]
    fn desktop_files_clipboard_and_terminal_encrypted_with_and_without_proxy() {
        struct Terminal(mpsc::Sender<Vec<u8>>);
        impl Write for Terminal {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.send(bytes.to_vec()).unwrap();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        for (requested, allowed) in [(false, false), (true, false), (true, true)] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let server = listener.accept().unwrap().0;
            let (tx, rx) = mpsc::channel();
            let socks = allowed.then(|| TcpListener::bind(("127.0.0.1", 0)).unwrap());
            let address = socks.as_ref().map(|l| l.local_addr().unwrap());
            let peer = |mut stream: TcpStream, server: bool| {
                let (gui, worker) = crate::stop_pipe::ports().unwrap();
                let sender = MuxSender::new();
                let outgoing = sender.clone();
                let tx = tx.clone();
                let listener = (!server)
                    .then(|| socks.as_ref().map(|l| l.try_clone().unwrap()))
                    .flatten();
                let join = thread::spawn(move || {
                    stream.set_nodelay(true).unwrap();
                    let (key, mode) = noise(
                        &mut stream,
                        &[39; 32],
                        S2_PROLOGUE,
                        server,
                        if server { allowed } else { requested },
                    )
                    .unwrap();
                    assert_eq!(
                        matches!(mode, SessionMode::Mux { allow_proxy: true }),
                        requested && allowed
                    );
                    let writer = stream.try_clone().unwrap();
                    let shutdown = Arc::new(stream.try_clone().unwrap());
                    sender.attach_desktop(worker);
                    let hub = ProxyHub::new(
                        sender.clone(),
                        Arc::default(),
                        requested && allowed,
                        server,
                        8,
                    );
                    if let Some(listener) = listener {
                        hub.clone().serve_socks_listener(listener).unwrap();
                    }
                    run_mux(stream, writer, key, sender, hub, Terminal(tx), move || {
                        let _ = shutdown.shutdown(std::net::Shutdown::Both);
                    })
                });
                (gui, outgoing, join)
            };
            let (a, send, client_thread) = peer(client, false);
            let (b, _, server_thread) = peer(server, true);
            crate::gui::transfer::exercise_duplex([a, b], || {
                let proxy = address.map(|address| {
                    thread::spawn(move || {
                        let dest = TcpListener::bind(("127.0.0.1", 0)).unwrap();
                        let mut tcp = TcpStream::connect(address).unwrap();
                        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                        tcp.set_write_timeout(Some(Duration::from_secs(10)))
                            .unwrap();
                        tcp.write_all(&[5, 1, 0]).unwrap();
                        let mut reply = [0; 10];
                        tcp.read_exact(&mut reply[..2]).unwrap();
                        assert_eq!(reply[..2], [5, 0]);
                        let mut req = vec![5, 1, 0, 1, 127, 0, 0, 1];
                        req.extend(dest.local_addr().unwrap().port().to_be_bytes());
                        tcp.write_all(&req).unwrap();
                        tcp.read_exact(&mut reply).unwrap();
                        assert_eq!(reply[..2], [5, 0]);
                        let mut sink = dest.accept().unwrap().0;
                        let upload = thread::spawn(move || {
                            tcp.write_all(&vec![0x41; 4 * 1024 * 1024]).unwrap();
                            tcp.shutdown(std::net::Shutdown::Write).unwrap();
                            let mut ack = [0; 2];
                            tcp.read_exact(&mut ack).unwrap();
                            assert_eq!(&ack, b"ok");
                        });
                        sink.set_read_timeout(Some(Duration::from_secs(10)))
                            .unwrap();
                        let mut buf = Vec::new();
                        sink.read_to_end(&mut buf).unwrap();
                        assert_eq!(buf.len(), 4 * 1024 * 1024);
                        assert!(buf.iter().all(|&v| v == 0x41));
                        sink.write_all(b"ok").unwrap();
                        upload.join().unwrap();
                    })
                });
                for _ in 0..8 {
                    thread::sleep(Duration::from_millis(12));
                    assert!(send.send_term(b"terminal"));
                    assert_eq!(
                        rx.recv_timeout(Duration::from_secs(3)).unwrap(),
                        b"terminal"
                    );
                }
                if let Some(proxy) = proxy {
                    proxy.join().unwrap();
                }
            });
            send.stop();
            client_thread.join().unwrap().unwrap();
            server_thread.join().unwrap().unwrap();
        }
    }

    #[test]
    fn terminal_read_failure_does_not_send_normal_end() {
        struct Failing(bool);
        impl Read for Failing {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                if std::mem::take(&mut self.0) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Err(io::Error::other("read fault"))
            }
        }
        for server in [false, true] {
            let cancel = Arc::new(Cancellation::default());
            forward_input(Failing(true), io::sink(), server, &cancel);
            assert_eq!(cancel.first.get().unwrap().0, End::Transport);
            let sender = MuxSender::new();
            let err = mux_upload_term(Failing(true), sender.clone(), 1, server).unwrap_err();
            assert_eq!(End::from_io(&err), End::Transport);
            assert!(err.to_string().contains("read fault"));
            assert!(!sender.finishing());
            mux_upload_term(io::empty(), sender.clone(), 1, server).unwrap();
            assert_eq!(sender.finishing(), server);
        }
    }
    #[test]
    fn input_pipe_teardown_is_distinct_from_stdin_eof() {
        let cancel = Arc::new(Cancellation::default());
        let (r, w) = io::pipe().unwrap();
        drop(r);
        forward_input(&b"x"[..], w, true, &cancel);
        assert!(cancel.first.get().is_none());
        forward_input(io::empty(), io::sink(), false, &cancel);
        assert!(cancel.first.get().is_none());
        forward_input(io::empty(), io::sink(), true, &cancel);
        assert_eq!(cancel.first.get().unwrap().0, End::Stopped);
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn disconnect_never_submits_unfinished_line() {
        let dir = std::path::PathBuf::from(format!("/tmp/tautog-{:016x}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let marker = dir.join("submitted");
        {
            let [(mut client, ck), (mut server, sk)] = wireless::tests::pair(42);
            let worker = thread::spawn(move || {
                let (key, _) = noise(&mut server, &*sk, S2_PROLOGUE, true, false).unwrap();
                let stream = Connection::S2(server);
                let c = Arc::new(Cancellation::default());
                c.install(&stream).unwrap();
                let result = terminal(stream, key, 8, 0, None, &c);
                c.detach();
                result.unwrap();
            });
            let (key, _) = noise(&mut client, &*ck, S2_PROLOGUE, false, false).unwrap();
            let ready = receive_record(&mut client, &key).unwrap();
            assert_eq!(ready.len(), 21);
            assert_eq!(&ready[..5], b"ready");
            assert_ne!(&ready[5..], &[0; 16]);
            let _ = receive_record(&mut client, &key).unwrap();
            let line = format!("\x01trap '' HUP\rprintf ok > {}", marker.display());
            send_record(&mut client, &key, line.as_bytes()).unwrap();
            loop {
                let b = receive_record(&mut client, &key).unwrap();
                if b[0] == FRAME_TERM_WINDOW {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(60));
            assert!(!std::path::Path::new(&marker).exists());
            send_record(&mut client, &key, &[FRAME_END]).unwrap();
            loop {
                let b = receive_record(&mut client, &key).unwrap();
                if b[0] == FRAME_ACK {
                    break;
                }
            }
            client.stop();
            worker.join().unwrap();
        }
        assert!(!marker.exists());
        std::fs::remove_dir(dir).unwrap();
    }
    fn output_to(writer: impl Write + Send + 'static, size: usize, kib: u8) {
        let [(mut client, ck), (mut server, sk)] = wireless::tests::pair(42);
        let worker = thread::spawn(move || {
            let (key, _) = noise(&mut server, &*sk, S2_PROLOGUE, true, false).unwrap();
            let conn = Connection::S2(server);
            let cancel = Arc::new(Cancellation::default());
            cancel.install(&conn).unwrap();
            let data: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
            let result = pump(
                conn,
                key,
                kib,
                None,
                Streams {
                    reader: io::Cursor::new(data),
                    writer: io::sink(),
                    listener: None,
                },
                &cancel,
                true,
            );
            cancel.detach();
            result
        });
        let (key, _) = noise(&mut client, &*ck, S2_PROLOGUE, false, false).unwrap();
        let conn = Connection::S2(client);
        let cancel = Arc::new(Cancellation::default());
        cancel.install(&conn).unwrap();
        let result = pump(
            conn,
            key,
            kib,
            None,
            Streams {
                reader: io::empty(),
                writer,
                listener: None,
            },
            &cancel,
            false,
        );
        cancel.detach();
        worker.join().unwrap().unwrap();
        result.unwrap();
    }
    #[test]
    fn slow_display_receives_all_bytes_before_shell_end() {
        struct Slow(Arc<Mutex<Vec<u8>>>);
        impl Write for Slow {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                thread::sleep(Duration::from_millis(320));
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let bytes = Arc::new(Mutex::new(Vec::new()));
        output_to(Slow(bytes.clone()), 16384, 1);
        let data = bytes.lock().unwrap();
        assert_eq!(data.len(), 16384);
        assert!(data.iter().enumerate().all(|(i, &x)| x == (i % 251) as u8));
    }
    #[test]
    fn large_display_frame_resets_stall_timer_on_progress() {
        struct Partial;
        impl Write for Partial {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                thread::sleep(Duration::from_millis(145));
                Ok(bytes.len().min(512))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        output_to(Partial, 8175, 8);
    }
    #[test]
    fn slow_os_pipe_drains_across_multiple_output_windows() {
        let (mut reader, writer) = io::pipe().unwrap();
        let consumer = thread::spawn(move || {
            let mut input = [0; 1024];
            let mut received = Vec::new();
            loop {
                let n = reader.read(&mut input).unwrap();
                if n == 0 {
                    return received;
                }
                received.extend_from_slice(&input[..n]);
                thread::sleep(Duration::from_millis(100));
            }
        });
        let size = if cfg!(windows) { 65536 } else { 131072 };
        output_to(writer, size, 1);
        let data = consumer.join().unwrap();
        assert_eq!(data.len(), size);
        assert!(data.iter().enumerate().all(|(i, &x)| x == (i % 251) as u8));
    }
    #[test]
    fn shell_exit_stops_input_even_before_output_eof() {
        for early in [false, true] {
            let lifecycle = Cancellation::default();
            let sender = MuxSender::new();
            if early {
                lifecycle.shell_exit();
            }
            lifecycle.activate(&sender).unwrap();
            let (mut reader, writer) = io::pipe().unwrap();
            let mut input = PtyInput::start(writer, sender.clone());
            if !early {
                lifecycle.shell_exit();
            }
            input.write_all(b"late").unwrap();
            assert!(sender.send_term(b"tail"));
            let mut received = Vec::new();
            reader.read_to_end(&mut received).unwrap();
            assert!(received.is_empty());
            assert_eq!(sender.recv_next().unwrap(), b"\x01tail");
        }
    }
    #[test]
    fn shell_eof_closes_input_before_output_is_confirmed() {
        struct Source(bool, mpsc::Sender<()>);
        impl Read for Source {
            fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
                if !self.0 {
                    self.0 = true;
                    b[0] = b'x';
                    return Ok(1);
                }
                self.1.send(()).unwrap();
                Ok(0)
            }
        }
        struct Recorder(mpsc::Sender<Vec<u8>>);
        impl Write for Recorder {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                let _ = self.0.send(b.to_vec());
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let [(mut client, ck), (mut server, sk)] = wireless::tests::pair(42);
        let (eof, observed) = mpsc::channel();
        let (rec, got) = mpsc::channel();
        let server_thread = thread::spawn(move || {
            let (key, _) = noise(&mut server, &*sk, S2_PROLOGUE, true, false).unwrap();
            let conn = Connection::S2(server);
            let c = Arc::new(Cancellation::default());
            c.install(&conn).unwrap();
            let out = pump(
                conn,
                key,
                8,
                None,
                Streams {
                    reader: Source(false, eof),
                    writer: Recorder(rec),
                    listener: None,
                },
                &c,
                true,
            );
            c.detach();
            out
        });
        let (key, _) = noise(&mut client, &*ck, S2_PROLOGUE, false, false).unwrap();
        assert_eq!(
            receive_record(&mut client, &key).unwrap(),
            vec![FRAME_TERM_DATA, b'x']
        );
        observed.recv_timeout(Duration::from_secs(1)).unwrap();
        // The PTY writer must already be gone while output credit is outstanding.
        assert_eq!(
            got.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        send_record(&mut client, &key, b"\x01late").unwrap();
        send_record(&mut client, &key, &[FRAME_TERM_WINDOW, 0, 0, 0, 1]).unwrap();
        let mut acked = false;
        loop {
            let msg = receive_record(&mut client, &key).unwrap();
            if msg[0] == FRAME_TERM_WINDOW {
                acked = true;
            }
            if msg[0] == FRAME_END {
                break;
            }
        }
        send_record(&mut client, &key, &[FRAME_ACK]).unwrap();
        server_thread.join().unwrap().unwrap();
        assert!(!acked);
    }
    #[test]
    fn stalled_stdout_still_accepts_close_ack() {
        let [(mut client, ck), (mut server, sk)] = wireless::tests::pair(42);
        let (finished, report) = mpsc::channel();
        let c = Arc::new(Cancellation::default());
        let cancel = c.clone();
        let (mut reader, writer) = io::pipe().unwrap();
        let worker = thread::spawn(move || {
            let (key, _) = noise(&mut client, &*ck, S2_PROLOGUE, false, false).unwrap();
            let stream = Connection::S2(client);
            cancel.install(&stream).unwrap();
            let res = pump(
                stream,
                key,
                8,
                None,
                Streams {
                    reader: io::empty(),
                    writer,
                    listener: None,
                },
                &cancel,
                false,
            );
            finished.send(res).unwrap();
        });
        let (key, _) = noise(&mut server, &*sk, S2_PROLOGUE, true, false).unwrap();
        // The peer must respect the negotiated 32 KiB window. Replenish
        // only what the sink consumed, even on systems with large pipes.
        let mut credit = 32 * 1024;
        let mut stopper = None;
        loop {
            while credit > 0 {
                let len = credit.min(MAX - 17);
                send_record(&mut server, &key, &vec![FRAME_TERM_DATA; len + 1]).unwrap();
                credit -= len;
            }
            if stopper.is_none() {
                reader.read_exact(&mut [0]).unwrap();
                let stop = c.clone();
                stopper = Some(thread::spawn(move || {
                    thread::sleep(Duration::from_millis(100));
                    stop.request_stop();
                }));
            }
            let frame = receive_record(&mut server, &key).unwrap();
            if frame == [FRAME_END] {
                break;
            }
            assert_eq!(frame[0], FRAME_TERM_WINDOW);
            credit = u32::from_be_bytes(frame[1..].try_into().unwrap()) as usize;
            assert!((1..=32 * 1024).contains(&credit));
        }
        stopper.unwrap().join().unwrap();
        send_record(&mut server, &key, &[FRAME_ACK]).unwrap();
        report
            .recv_timeout(Duration::from_secs(2))
            .expect("display blocked shutdown")
            .unwrap();
        drop(reader);
        worker.join().unwrap();
    }

    #[test]
    fn deadline_keeps_original_reason_after_cancellation() {
        let cancel = Arc::new(Cancellation::default());
        let err: io::Error = with_timeout(&cancel, 0, "等待终端启动超时", || {
            while cancel.first.get().is_none() {
                thread::yield_now();
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        cancel.cancel(End::Transport, "secondary");
        assert_eq!(cancel.first.get().unwrap().0, End::Timeout);
    }
    #[cfg(feature = "gui")]
    #[test]
    fn s2_v3_starts_real_local_pty_and_reaps_after_disconnect() {
        real_pty(false);
    }
    #[cfg(feature = "gui")]
    #[test]
    fn local_shell_exit_drains_and_closes_without_client_disconnect() {
        real_pty(true);
    }
    #[cfg(feature = "gui")]
    fn real_pty(exit: bool) {
        let [(mut client, ck), (mut server, sk)] = wireless::tests::pair(42);
        let (done, result) = mpsc::channel();
        let cancel = Arc::new(Cancellation::default());
        let control = cancel.clone();
        let worker = thread::spawn(move || {
            let (key, _) = noise(&mut server, &*sk, S2_PROLOGUE, true, false).unwrap();
            let stream = Connection::S2(server);
            control.install(&stream).unwrap();
            let outcome = terminal(stream, key, 8, 0, None, &control);
            if exit {
                outcome.unwrap();
                assert_eq!(control.first.get().unwrap().0, End::Shell);
            } else {
                assert!(outcome.is_err());
            }
            control.detach();
            done.send(()).unwrap();
        });
        let timeout = client.duplicate();
        let (finish, guard) = mpsc::channel();
        thread::spawn(move || {
            if matches!(
                guard.recv_timeout(Duration::from_secs(12)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                timeout.stop();
            }
        });
        let (key, _) = noise(&mut client, &*ck, S2_PROLOGUE, false, false).unwrap();
        let mut buf = [0; MAX];
        let ready = recv(&mut client).unwrap();
        let n = key.lock().unwrap().read_message(&ready, &mut buf).unwrap();
        assert_eq!(n, 21);
        assert_eq!(&buf[..5], b"ready");
        assert_eq!(buf[5..n] != [0; 16], cfg!(target_os = "linux"));
        #[cfg(windows)]
        let command = b"\x01echo V3-%NUMBER_OF_PROCESSORS%-OK\r";
        #[cfg(target_os = "linux")]
        let command = b"\x01printf 'V3-%s-OK\\n' test\r";
        let mut vt = crate::gui::terminal::parser();
        let mut exiting = false;
        #[cfg(target_os = "linux")]
        let mut exit_time = Instant::now();
        let mut pending = Some(&command[..]);
        let mut output = Vec::new();
        loop {
            let record = recv(&mut client).unwrap();
            let n = key.lock().unwrap().read_message(&record, &mut buf).unwrap();
            if buf[0] == FRAME_END {
                assert!(exit && exiting);
                #[cfg(target_os = "linux")]
                assert!(exit_time.elapsed() < Duration::from_secs(2));
                let n = key
                    .lock()
                    .unwrap()
                    .write_message(&[FRAME_ACK], &mut buf)
                    .unwrap();
                send(&mut client, &buf[..n]).unwrap();
                break;
            }
            if buf[0] == FRAME_TERM_WINDOW {
                assert_eq!(n, 5);
                continue;
            }
            assert_eq!(buf[0], FRAME_TERM_DATA);
            let mut credit = vec![FRAME_TERM_WINDOW];
            credit.extend_from_slice(&((n - 1) as u32).to_be_bytes());
            send_record(&mut client, &key, &credit).unwrap();
            output.extend_from_slice(&buf[1..n]);
            vt.process(&buf[1..n]);
            let replies = std::mem::take(&mut vt.callbacks_mut().0);
            if !replies.is_empty() {
                let mut response = vec![FRAME_TERM_DATA];
                response.extend_from_slice(&replies);
                let len = key
                    .lock()
                    .unwrap()
                    .write_message(&response, &mut buf)
                    .unwrap();
                send(&mut client, &buf[..len]).unwrap();
            }
            if !vt.screen().contents().is_empty()
                && let Some(command) = pending.take()
            {
                let len = key
                    .lock()
                    .unwrap()
                    .write_message(command, &mut buf)
                    .unwrap();
                send(&mut client, &buf[..len]).unwrap();
            }
            #[cfg(windows)]
            let expected = format!("V3-{}-OK", std::env::var("NUMBER_OF_PROCESSORS").unwrap());
            #[cfg(target_os = "linux")]
            let expected = "V3-test-OK";
            if !exiting
                && output
                    .windows(expected.len())
                    .any(|w| w == expected.as_bytes())
            {
                if !exit {
                    break;
                }
                exiting = true;
                #[cfg(target_os = "linux")]
                let command = {
                    exit_time = Instant::now();
                    b"\x01(for i in {1..1000}; do printf .; sleep 0.003; done) & sleep 0.1; exit\r"
                };
                #[cfg(windows)]
                let command = b"\x01exit\r";
                let n = key
                    .lock()
                    .unwrap()
                    .write_message(command, &mut buf)
                    .unwrap();
                send(&mut client, &buf[..n]).unwrap();
            }
            assert!(output.len() < 65536);
        }
        if !exit {
            client.stop();
        }
        result
            .recv_timeout(Duration::from_secs(5))
            .expect("PTY cleanup timed out");
        worker.join().unwrap();
        let _ = finish.send(());
    }
    #[test]
    fn failed_shell_is_confirmed_and_cleanup_never_overwrites_outcome() {
        let [(mut client, ck), (mut server, sk)] = wireless::tests::pair(42);
        let server = thread::spawn(move || {
            let (key, _) = noise(&mut server, &*sk, S2_PROLOGUE, true, false).unwrap();
            let mut link = Connection::S2(server);
            let cancel = Cancellation::default();
            cancel.install(&link).unwrap();
            notify_failure(&mut link, &key, &cancel);
            assert!(cancel.handle.lock().unwrap().is_some(), "ACK timed out");
            cancel.detach();
        });
        let (key, _) = noise(&mut client, &*ck, S2_PROLOGUE, false, false).unwrap();
        let mut link = Connection::S2(client);
        let cancel = Arc::new(Cancellation::default());
        cancel.install(&link).unwrap();
        assert_eq!(
            confirm_terminal(&mut link, &key, &cancel, 5).unwrap_err().0,
            End::ShellFailed
        );
        server.join().unwrap();
        cleanup_until(&cancel, Duration::ZERO, || {
            while cancel.handle.lock().unwrap().is_some() {
                thread::yield_now();
            }
            Ok(())
        });
        assert!(cancel.first.get().is_none());
    }

    #[test]
    fn malformed_proxy_frame_ends_session_with_protocol_error() {
        let [(mut client, ck), (mut server, sk)] = wireless::tests::pair(42);
        let job = thread::spawn(move || {
            let (key, _) = noise(&mut server, &*sk, S2_PROLOGUE, true, true).unwrap();
            let conn = Connection::S2(server);
            let cancel = Arc::new(Cancellation::default());
            cancel.install(&conn).unwrap();
            let (reader, _keep) = io::pipe().unwrap();
            let result = pump(
                conn,
                key,
                1,
                Some(true),
                Streams {
                    reader,
                    writer: io::sink(),
                    listener: None,
                },
                &cancel,
                true,
            );
            cancel.detach();
            result
        });
        let (key, _) = noise(&mut client, &*ck, S2_PROLOGUE, false, true).unwrap();
        send_record(&mut client, &key, &[FRAME_PROXY_CLOSE, 1]).unwrap();
        let err = job.join().unwrap().unwrap_err();
        assert_eq!(End::from_io(&err), End::Protocol);
    }

    #[test]
    fn client_server_and_simultaneous_stop_exchange_end_records() {
        for mask in 1..=3 {
            let pair = wireless::tests::pair(42);
            let mut controls = vec![];
            let mut jobs = vec![];
            for (i, (mut link, secret)) in pair.into_iter().enumerate() {
                let cancel = Arc::new(Cancellation::default());
                controls.push(cancel.clone());
                jobs.push(thread::spawn(move || {
                    let server = i == 1;
                    let (key, _) = noise(&mut link, &*secret, S2_PROLOGUE, server, false).unwrap();
                    let conn = Connection::S2(link);
                    cancel.install(&conn).unwrap();
                    let (reader, _keep) = io::pipe().unwrap();
                    let streams = Streams {
                        reader,
                        writer: io::sink(),
                        listener: None,
                    };
                    let result = pump(conn, key, 1, None, streams, &cancel, server);
                    cancel.detach();
                    result
                }));
            }
            let start = Instant::now();
            while controls.iter().any(|c| c.active.lock().unwrap().is_none()) {
                assert!(start.elapsed() < Duration::from_secs(5));
                thread::sleep(Duration::from_millis(2));
            }
            for (i, c) in controls.iter().enumerate() {
                if mask & (1 << i) != 0 {
                    c.request_stop();
                }
            }
            for job in jobs {
                job.join().unwrap().unwrap();
            }
        }
    }

    #[test]
    fn blocked_pty_still_processes_end_and_returns_credit_only_after_write() {
        struct Paused(mpsc::Sender<usize>, mpsc::Receiver<()>);
        impl Write for Paused {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.send(bytes.len()).unwrap();
                self.1.recv_timeout(Duration::from_secs(6)).unwrap();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let [(mut client, ck), (mut server, sk)] = wireless::tests::pair(42);
        let (notice, blocked) = mpsc::channel();
        let (resume, gate) = mpsc::channel();
        let (done, closed) = mpsc::channel();
        let server = thread::spawn(move || {
            let (key, _) = noise(&mut server, &*sk, S2_PROLOGUE, true, false).unwrap();
            let conn = Connection::S2(server);
            let cancel = Arc::new(Cancellation::default());
            cancel.install(&conn).unwrap();
            let (reader, _hold) = io::pipe().unwrap();
            let streams = Streams {
                reader,
                writer: Paused(notice, gate),
                listener: None,
            };
            let result = pump(conn, key, 1, None, streams, &cancel, true);
            cancel.detach();
            done.send(result).unwrap();
        });
        let cancel = Arc::new(Cancellation::default());
        let control = cancel.clone();
        let client = thread::spawn(move || {
            let (key, _) = noise(&mut client, &*ck, S2_PROLOGUE, false, false).unwrap();
            let conn = Connection::S2(client);
            control.install(&conn).unwrap();
            let streams = Streams {
                reader: io::Cursor::new(vec![42; 131072]),
                writer: io::sink(),
                listener: None,
            };
            pump(conn, key, 1, None, streams, &control, false).unwrap();
            control.detach();
        });
        let first = blocked.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!((1..=32768).contains(&first));
        resume.send(()).unwrap();
        let second = blocked.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!((1..=32768).contains(&second));
        cancel.request_stop();
        closed
            .recv_timeout(Duration::from_secs(3))
            .expect("END blocked behind PTY input")
            .unwrap();
        resume.send(()).unwrap();
        client.join().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn slow_terminal_drains_before_end_and_both_sides_close_cleanly() {
        let [(mut client, ck), (mut server, sk)] =
            wireless::tests::delayed_pair(42, Duration::from_millis(32));
        let stop = client.duplicate();
        let (finish, guard) = mpsc::channel::<()>();
        thread::spawn(move || {
            if matches!(
                guard.recv_timeout(Duration::from_secs(12)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                stop.stop();
            }
        });
        let w = thread::spawn(move || {
            let (key, _) = noise(&mut server, &*sk, S2_PROLOGUE, true, false).unwrap();
            let conn = Connection::S2(server);
            let cancel = Arc::new(Cancellation::default());
            cancel.install(&conn).unwrap();
            let input: Vec<u8> = (0..102400).map(|i| (i % 251) as u8).collect();
            let streams = Streams {
                reader: io::Cursor::new(input),
                writer: io::sink(),
                listener: None,
            };
            pump(conn, key, 1, None, streams, &cancel, true).unwrap();
        });
        let (key, _) = noise(&mut client, &*ck, S2_PROLOGUE, false, false).unwrap();
        let (mut rx, writer) = io::pipe().unwrap();
        let collected = thread::spawn(move || {
            let mut received = Vec::new();
            rx.read_to_end(&mut received).unwrap();
            received
        });
        let streams = Streams {
            reader: io::empty(),
            writer,
            listener: None,
        };
        let cancel = Arc::new(Cancellation::default());
        pump(
            Connection::S2(client),
            key,
            1,
            None,
            streams,
            &cancel,
            false,
        )
        .unwrap();
        let received = collected.join().unwrap();
        assert_eq!(received.len(), 102400);
        assert!(
            received
                .iter()
                .enumerate()
                .all(|(i, &b)| b == (i % 251) as u8)
        );
        w.join().unwrap();
        drop(finish);
    }
    #[test]
    fn s2_binding_and_encrypted_stream() {
        for (other_key, mux, allowed) in [
            (42, false, false),
            (42, true, true),
            (42, true, false),
            (43, false, false),
        ] {
            let [(mut c, ck), (mut s, sk)] = wireless::tests::pair(other_key);
            let server = thread::spawn(move || {
                let Ok((key, mode)) = noise(&mut s, &*sk, S2_PROLOGUE, true, allowed) else {
                    return false;
                };
                assert_eq!(matches!(mode, SessionMode::Mux { .. }), mux);
                let bytes = recv(&mut s).unwrap();
                let mut buf = [0; MAX];
                let n = key.lock().unwrap().read_message(&bytes, &mut buf).unwrap();
                assert_eq!(&buf[..n], &[7; MAX - 16]);
                true
            });
            let client = noise(&mut c, &*ck, S2_PROLOGUE, false, mux);
            if other_key == 42 {
                let (key, mode) = client.unwrap();
                assert_eq!(
                    matches!(mode, SessionMode::Mux { allow_proxy: true }),
                    allowed
                );
                let mut buf = [0; MAX];
                let n = key
                    .lock()
                    .unwrap()
                    .write_message(&[7; MAX - 16], &mut buf)
                    .unwrap();
                send(&mut c, &buf[..n]).unwrap();
            } else {
                assert!(client.is_err());
            }
            assert_eq!(server.join().unwrap(), other_key == 42);
        }
    }
    fn exchange(code: [u8; 6], client_mux: bool, server_proxy: bool) -> Option<SessionMode> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let worker = thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            handshake(&mut stream, *b"012345", true, server_proxy).ok()
        });
        let mut stream = TcpStream::connect(address).unwrap();
        let client_res = handshake(&mut stream, code, false, client_mux);
        if code != *b"012345" {
            let (reason, _) = handshake_failure(client_res.err().expect("rejected code"), false);
            assert!(!reason.normal());
            drop(stream);
            assert!(worker.join().unwrap().is_none());
            return None;
        }
        drop(stream);
        let server_res = worker.join().unwrap();
        match (client_res.ok(), server_res) {
            (Some((_, mode)), Some(_)) => Some(mode),
            _ => None,
        }
    }
    #[test]
    fn correct() {
        assert!(matches!(
            exchange(*b"012345", false, false),
            Some(SessionMode::Terminal)
        ));
        assert!(matches!(
            exchange(*b"012345", true, true),
            Some(SessionMode::Mux { allow_proxy: true })
        ));
        assert!(matches!(
            exchange(*b"012345", true, false),
            Some(SessionMode::Mux { allow_proxy: false })
        ));
    }
    #[test]
    fn authenticated_mode_errors_do_not_count_as_bad_credentials() {
        for server in [true, false] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let addr = listener.local_addr().unwrap();
            let peer = thread::spawn(move || {
                let mut stream = listener.accept().unwrap().0;
                let key = authenticate_noise(&mut stream, &[7; 32], S2_PROLOGUE, !server).unwrap();
                if !server {
                    assert_eq!(receive_record(&mut stream, &key).unwrap(), PROTO_MUX);
                }
                send_record(&mut stream, &key, b"unknown").unwrap();
            });
            let mut stream = TcpStream::connect(addr).unwrap();
            let error = noise(&mut stream, &[7; 32], S2_PROLOGUE, server, true)
                .err()
                .expect("invalid mode");
            peer.join().unwrap();
            let (reason, message) = handshake_failure(error, server);
            assert_eq!(reason, End::Protocol);
            assert!(message.contains("版本"));
        }
    }
    #[test]
    fn incomplete_handshake_is_not_a_bad_pin_attempt() {
        let eof = || HandshakeError::BeforeAuth(io::ErrorKind::UnexpectedEof.into());
        assert_eq!(handshake_failure(eof(), true).0, End::Transport);
        assert_eq!(handshake_failure(eof(), false).0, End::Authentication);
    }
    #[test]
    fn ordinary_io_failures_never_consume_the_credential_budget() {
        for server in [false, true] {
            for err in [
                HandshakeError::from(io::Error::other("USB I/O")),
                HandshakeError::Negotiation(io::Error::other("USB I/O")),
                HandshakeError::Negotiation(io::ErrorKind::UnexpectedEof.into()),
            ] {
                assert_eq!(handshake_failure(err, server).0, End::Transport);
            }
            assert_eq!(
                handshake_failure(HandshakeError::Rejected, server).0,
                End::Authentication
            );
        }
    }
    #[test]
    fn wrong() {
        assert!(exchange(*b"999999", false, false).is_none());
        assert!(exchange(*b"999999", true, true).is_none());
    }
    #[test]
    fn bounds() {
        assert!(recv(&mut &[0xff, 0xff][..]).is_err())
    }

    #[test]
    fn encrypted_mux_socks5_and_terminal_roundtrip() {
        proxy_roundtrip(4 * 1024 * 1024 + 17, true);
    }

    #[test]
    fn proxy_drains_over_buffered_tcp() {
        proxy_roundtrip(512 * 1024 + 1, false);
    }

    #[test]
    #[ignore = "extended 100 MiB loopback transfer in each direction"]
    fn large_proxy_transfer() {
        proxy_roundtrip(100 * 1024 * 1024, true);
    }

    fn proxy_roundtrip(size: usize, nodelay: bool) {
        // Local target echo/http server
        let target_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_srv = thread::spawn(move || {
            let (mut s, _) = target_listener.accept().unwrap();
            let mut buf = vec![0u8; 64 * 1024];
            let mut total = Vec::new();
            loop {
                match s.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => total.extend_from_slice(&buf[..n]),
                    Err(_) => break,
                }
            }
            s.write_all(&total).unwrap();
            let _ = s.shutdown(std::net::Shutdown::Write);
        });

        // Encrypted mux link over loopback TCP (simulating RFCOMM)
        let bt_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let bt_addr = bt_listener.local_addr().unwrap();
        let (srv_term_tx, srv_term_rx) = mpsc::channel::<Vec<u8>>();
        let server_thread = thread::spawn(move || {
            let (mut s, _) = bt_listener.accept().unwrap();
            s.set_nodelay(nodelay).unwrap();
            let (key, mode) = handshake(&mut s, *b"135790", true, true).unwrap();
            let SessionMode::Mux { allow_proxy: true } = mode else {
                panic!("expected mux with proxy");
            };
            let writer = s.try_clone().unwrap();
            let stop = Arc::new(s.try_clone().unwrap());
            let sender = MuxSender::new();
            let hub = ProxyHub::new(sender.clone(), Arc::new(Stats::default()), true, true, 8);
            struct ChanWriter(mpsc::Sender<Vec<u8>>);
            impl Write for ChanWriter {
                fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                    let _ = self.0.send(b.to_vec());
                    Ok(b.len())
                }
                fn flush(&mut self) -> io::Result<()> {
                    Ok(())
                }
            }
            let _ = run_mux(
                s,
                writer,
                key,
                sender,
                hub,
                ChanWriter(srv_term_tx),
                move || {
                    let _ = stop.shutdown(std::net::Shutdown::Both);
                },
            );
        });

        let mut c = TcpStream::connect(bt_addr).unwrap();
        c.set_nodelay(nodelay).unwrap();
        let (c_key, c_mode) = handshake(&mut c, *b"135790", false, true).unwrap();
        let SessionMode::Mux { allow_proxy: true } = c_mode else {
            panic!("expected client mux with proxy");
        };
        // A GUI peer announces its clipboard status even if the listener
        // has no desktop. That must leave both terminal and SOCKS5 usable.
        let state = crate::desktop::frame(crate::desktop::STATE, 1, &[1]);
        send_record(&mut c, &c_key, &state).unwrap();
        let socks_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let socks_addr = socks_listener.local_addr().unwrap();
        let c_writer = c.try_clone().unwrap();
        let c_stop = Arc::new(c.try_clone().unwrap());
        let c_stop2 = c_stop.clone();
        let c_sender = MuxSender::new();
        let c_term_sender = c_sender.clone();
        let c_stats = Arc::new(Stats::default());
        let c_hub = ProxyHub::new(c_sender.clone(), c_stats.clone(), true, false, 8);
        c_hub.clone().serve_socks_listener(socks_listener).unwrap();
        let client_thread = thread::spawn(move || {
            let _ = run_mux(c, c_writer, c_key, c_sender, c_hub, io::sink(), move || {
                let _ = c_stop2.shutdown(std::net::Shutdown::Both);
            });
        });

        // 1. Send terminal bytes concurrently
        assert!(c_term_sender.send_term(b"hello-pty"));
        assert_eq!(
            srv_term_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            b"hello-pty"
        );

        // 2. Connect through SOCKS5 proxy using IPv4 payload > 256 KiB (exercises credit flow control!)
        let mut app = TcpStream::connect(socks_addr).unwrap();
        app.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        app.write_all(&[0x05, 0x01, 0x00]).unwrap();
        let mut greet = [0u8; 2];
        app.read_exact(&mut greet).unwrap();
        assert_eq!(greet, [0x05, 0x00]);
        let mut req = vec![0x05, 0x01, 0x00, 0x01];
        req.extend_from_slice(&[127, 0, 0, 1]);
        req.extend_from_slice(&target_addr.port().to_be_bytes());
        app.write_all(&req).unwrap();
        let mut rep = [0u8; 10];
        app.read_exact(&mut rep).unwrap();
        assert_eq!(&rep[..3], &[0x05, 0x00, 0x00]);

        app.set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let payload: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        app.write_all(&payload[..size / 2]).unwrap();
        assert!(c_term_sender.send_term(b"mid-transfer"));
        assert_eq!(
            srv_term_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            b"mid-transfer"
        );
        app.write_all(&payload[size / 2..]).unwrap();
        app.shutdown(std::net::Shutdown::Write).unwrap();
        // The echo target waits for EOF. Queued upload bytes must drain before it replies.
        app.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let mut echoed = Vec::new();
        app.read_to_end(&mut echoed).unwrap();
        assert_eq!(echoed.len(), payload.len());
        assert_eq!(echoed, payload);
        assert!(
            c_stats.tx_bytes.load(std::sync::atomic::Ordering::Relaxed) >= payload.len() as u64
        );
        assert!(
            c_stats.rx_bytes.load(std::sync::atomic::Ordering::Relaxed) >= payload.len() as u64
        );

        let _ = c_stop.shutdown(std::net::Shutdown::Both);
        target_srv.join().unwrap();
        client_thread.join().unwrap();
        server_thread.join().unwrap();
    }

    #[test]
    fn socks5_remote_domain_and_server_reject() {
        // Test 1: remote DNS domain resolution ("localhost")
        let target_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_srv = thread::spawn(move || {
            let (mut s, _) = target_listener.accept().unwrap();
            let mut buf = [0u8; 32];
            let n = s.read(&mut buf).unwrap();
            s.write_all(&buf[..n]).unwrap();
        });

        let bt_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let bt_addr = bt_listener.local_addr().unwrap();
        let server_thread = thread::spawn(move || {
            let (mut s, _) = bt_listener.accept().unwrap();
            let (key, mode) = handshake(&mut s, *b"246801", true, true).unwrap();
            let SessionMode::Mux { allow_proxy } = mode else {
                panic!("expected mux");
            };
            let writer = s.try_clone().unwrap();
            let stop = Arc::new(s.try_clone().unwrap());
            let sender = MuxSender::new();
            let hub = ProxyHub::new(
                sender.clone(),
                Arc::new(Stats::default()),
                allow_proxy,
                true,
                8,
            );
            let _ = run_mux(s, writer, key, sender, hub, io::sink(), move || {
                let _ = stop.shutdown(std::net::Shutdown::Both);
            });
        });

        let mut c = TcpStream::connect(bt_addr).unwrap();
        let (c_key, _) = handshake(&mut c, *b"246801", false, true).unwrap();
        let socks_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let socks_addr = socks_listener.local_addr().unwrap();
        let c_writer = c.try_clone().unwrap();
        let c_stop = Arc::new(c.try_clone().unwrap());
        let c_stop2 = c_stop.clone();
        let c_sender = MuxSender::new();
        let c_hub = ProxyHub::new(c_sender.clone(), Arc::new(Stats::default()), true, false, 8);
        c_hub.clone().serve_socks_listener(socks_listener).unwrap();
        let client_thread = thread::spawn(move || {
            let _ = run_mux(c, c_writer, c_key, c_sender, c_hub, io::sink(), move || {
                let _ = c_stop2.shutdown(std::net::Shutdown::Both);
            });
        });

        let mut app = TcpStream::connect(socks_addr).unwrap();
        app.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        app.write_all(&[0x05, 0x01, 0x00]).unwrap();
        let mut greet = [0u8; 2];
        app.read_exact(&mut greet).unwrap();
        let host = b"localhost";
        let mut req = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
        req.extend_from_slice(host);
        req.extend_from_slice(&target_addr.port().to_be_bytes());
        app.write_all(&req).unwrap();
        let mut rep = [0u8; 10];
        app.read_exact(&mut rep).unwrap();
        assert_eq!(&rep[..3], &[0x05, 0x00, 0x00]);
        app.write_all(b"dns-ok").unwrap();
        let mut out = [0u8; 6];
        app.read_exact(&mut out).unwrap();
        assert_eq!(&out, b"dns-ok");

        let _ = c_stop.shutdown(std::net::Shutdown::Both);
        target_srv.join().unwrap();
        client_thread.join().unwrap();
        server_thread.join().unwrap();

        // Test 2: server disallows proxy -> SOCKS5 reply 0x02
        let bt_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let bt_addr = bt_listener.local_addr().unwrap();
        let server_thread = thread::spawn(move || {
            let (mut s, _) = bt_listener.accept().unwrap();
            let (key, mode) = handshake(&mut s, *b"246802", true, false).unwrap();
            let SessionMode::Mux { allow_proxy } = mode else {
                panic!("expected mux");
            };
            assert!(!allow_proxy);
            let writer = s.try_clone().unwrap();
            let stop = Arc::new(s.try_clone().unwrap());
            let sender = MuxSender::new();
            let hub = ProxyHub::new(
                sender.clone(),
                Arc::new(Stats::default()),
                allow_proxy,
                true,
                8,
            );
            let _ = run_mux(s, writer, key, sender, hub, io::sink(), move || {
                let _ = stop.shutdown(std::net::Shutdown::Both);
            });
        });

        let mut c = TcpStream::connect(bt_addr).unwrap();
        let (c_key, mode) = handshake(&mut c, *b"246802", false, true).unwrap();
        let SessionMode::Mux { allow_proxy } = mode else {
            panic!("expected mux");
        };
        assert!(!allow_proxy);
        let socks_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let socks_addr = socks_listener.local_addr().unwrap();
        let c_writer = c.try_clone().unwrap();
        let c_stop = Arc::new(c.try_clone().unwrap());
        let c_stop2 = c_stop.clone();
        let c_sender = MuxSender::new();
        let c_hub = ProxyHub::new(
            c_sender.clone(),
            Arc::new(Stats::default()),
            allow_proxy,
            false,
            8,
        );
        c_hub.clone().serve_socks_listener(socks_listener).unwrap();
        let client_thread = thread::spawn(move || {
            let _ = run_mux(c, c_writer, c_key, c_sender, c_hub, io::sink(), move || {
                let _ = c_stop2.shutdown(std::net::Shutdown::Both);
            });
        });

        let mut app = TcpStream::connect(socks_addr).unwrap();
        app.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        app.write_all(&[0x05, 0x01, 0x00]).unwrap();
        app.read_exact(&mut greet).unwrap();
        app.write_all(&[0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, 0x00, 0x50])
            .unwrap();
        app.read_exact(&mut rep).unwrap();
        assert_eq!(rep[1], 0x02);

        let _ = c_stop.shutdown(std::net::Shutdown::Both);
        client_thread.join().unwrap();
        server_thread.join().unwrap();
    }
}
