//! Public-mode directory, key authentication and the board Wi-Fi helper.
//! The relay only forwards bytes. The private key stays in public.json.
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hkdf::Hkdf;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    collections::VecDeque,
    env, fs, io::{self, Read, Write},
    net::TcpStream,
    path::PathBuf,
    process::Command,
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    thread,
    time::{Duration, Instant},
};
use tungstenite::{Message, stream::MaybeTlsStream};
use x25519_dalek::{EphemeralSecret, PublicKey};
use zeroize::Zeroize;

use crate::wireless::{self, Pipe};

pub const DEFAULT_URL: &str = "wss://tautog.guanyue.top/pJZpQdiRsQG4RdDB7iJr";
pub const BUILTIN_PUB: &str = "6ff07bda59f8a2de7b07ecce05fa148d4a4a8eb18bc5f80c9dd26588850b93df";
pub const PROLOGUE: &[u8] = b"tautog/public/v1";
const SERVER: u8 = 1;
const CLIENT: u8 = 2;
const FIND: u8 = 3;
const OFFER: u8 = 4;
const SELECT: u8 = 5;
const BIND: u8 = 6;
const OK: u8 = 7;
const MAX_FRAME: usize = 256;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub active: bool,
    pub url: String,
    pub name: String,
    #[serde(default)]
    seed: String,
    #[serde(default)]
    extra: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            active: false,
            url: DEFAULT_URL.into(),
            name: String::new(),
            seed: String::new(),
            extra: Vec::new(),
        }
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        self.seed.zeroize();
    }
}

#[derive(Clone, Debug)]
pub struct Ap {
    pub ssid: String,
    pub rssi: i8,
    pub open: bool,
}

#[derive(Clone, Debug)]
pub struct WifiDone {
    pub message: String,
    pub error: bool,
    pub aps: Option<Vec<Ap>>,
}

pub struct Endpoint {
    inner: Inner,
    pending: Vec<u8>,
}

enum Inner {
    Usb(Pipe),
    Net(NetLink),
}

struct NetLink {
    shared: Arc<NetShared>,
}

struct NetShared {
    sock: Mutex<Option<tungstenite::WebSocket<MaybeTlsStream<TcpStream>>>>,
    incoming: Mutex<VecDeque<u8>>,
    stopped: AtomicBool,
    deadline: Mutex<Option<Instant>>,
}

pub fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len()) && name.chars().all(|c| !c.is_control())
}

pub fn valid_url(url: &str) -> bool {
    (8..=120).contains(&url.len())
        && url.starts_with("wss://")
        && !url.chars().any(|c| c.is_control() || c == ' ')
}

fn config_path() -> io::Result<PathBuf> {
    #[cfg(windows)]
    let root = env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(target_os = "linux")]
    let root = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|p| p.join(".config"))
        });
    root.filter(|p| p.is_absolute())
        .map(|p| p.join("tautog").join("public.json"))
        .ok_or_else(|| io::Error::other("找不到用户配置目录"))
}

impl Settings {
    pub fn load() -> io::Result<Self> {
        let path = config_path()?;
        match fs::read(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
            Ok(bytes) => Self::decode(&bytes),
        }
    }

    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "public.json 无效");
        if !bytes.trim_ascii_start().starts_with(b"{") {
            return Err(invalid());
        }
        let cfg: Self = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        if !cfg.name.is_empty() && !valid_name(&cfg.name) {
            return Err(invalid());
        }
        if !valid_url(&cfg.url) || (!cfg.seed.is_empty() && decode_key(&cfg.seed).is_err()) {
            return Err(invalid());
        }
        if cfg.extra.iter().any(|item| decode_pub(item).is_err()) {
            return Err(invalid());
        }
        Ok(cfg)
    }

    pub fn save(&self) -> io::Result<()> {
        if !self.name.is_empty() && !valid_name(&self.name) {
            return Err(io::Error::other("公网名称无效"));
        }
        if !valid_url(&self.url) {
            return Err(io::Error::other("公网地址无效"));
        }
        let path = config_path()?;
        let dir = path.parent().unwrap();
        let mut dirs = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dirs.mode(0o700);
        }
        dirs.recursive(true).create(dir)?;
        let data = serde_json::to_vec_pretty(self)?;
        let tmp = dir.join(format!("public.json.tmp.{}", std::process::id()));
        let mut options = fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let write_result = (|| -> io::Result<()> {
            let mut file = options.create(true).truncate(true).write(true).open(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(&data)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &path)
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_result
    }

    pub fn has_key(&self) -> bool {
        decode_key(&self.seed).is_ok()
    }

    pub fn public_hex(&self) -> Option<String> {
        let key = decode_key(&self.seed).ok()?;
        Some(hex_encode(&key.verifying_key().to_bytes()))
    }

    pub fn set_key(&mut self, hex_seed: &str) -> io::Result<()> {
        let key = decode_key(hex_seed.trim())?;
        self.seed.zeroize();
        self.seed = hex_encode(&key.to_bytes());
        Ok(())
    }

    pub fn extras(&self) -> &[String] {
        &self.extra
    }

    pub fn add_extra(&mut self, hex_pub: &str) -> io::Result<()> {
        let key = decode_pub(hex_pub.trim())?;
        let hex = hex_encode(&key.to_bytes());
        if hex == BUILTIN_PUB || self.extra.iter().any(|item| item == &hex) {
            return Ok(());
        }
        self.extra.push(hex);
        Ok(())
    }

    pub fn remove_extra(&mut self, hex_pub: &str) {
        let hex = hex_pub.trim().to_ascii_lowercase();
        self.extra.retain(|item| item != &hex);
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_hex(text: &str) -> io::Result<Vec<u8>> {
    let text = text.trim();
    if text.len() % 2 != 0 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "密钥格式无效"));
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "密钥格式无效"))
}

fn decode_key(text: &str) -> io::Result<SigningKey> {
    let mut bytes = decode_hex(text)?;
    let raw = bytes.as_slice().try_into().map(|raw: [u8; 32]| raw);
    bytes.zeroize();
    let raw = raw.map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "私钥长度无效"))?;
    Ok(SigningKey::from_bytes(&raw))
}

fn decode_pub(text: &str) -> io::Result<VerifyingKey> {
    let bytes = decode_hex(text)?;
    let raw: [u8; 32] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "公钥长度无效"))?;
    VerifyingKey::from_bytes(&raw).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "公钥无效"))
}

fn allowlist(settings: &Settings) -> io::Result<Vec<VerifyingKey>> {
    let mut keys = vec![decode_pub(BUILTIN_PUB)?];
    for extra in &settings.extra {
        let key = decode_pub(extra)?;
        if keys.iter().all(|item| item.to_bytes() != key.to_bytes()) {
            keys.push(key);
        }
    }
    Ok(keys)
}

pub fn fail_text(code: u8) -> &'static str {
    match code {
        1 => "Wi-Fi 认证失败",
        2 => "Wi-Fi 连接超时",
        3 => "公网连接失败",
        4 => "板卡没有已保存的 Wi-Fi",
        _ => "公网连接失败",
    }
}

struct NetStatus {
    state: u8,
    ssid: String,
    ip: [u8; 4],
    fail: u8,
    streaming: bool,
    saved: bool,
}

fn parse_net(data: &[u8]) -> io::Result<NetStatus> {
    if data.len() < 43 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "板卡状态无效"));
    }
    let len = (data[3] as usize).min(32);
    Ok(NetStatus {
        state: data[0],
        ssid: String::from_utf8_lossy(&data[4..4 + len]).into_owned(),
        ip: data[36..40].try_into().unwrap(),
        fail: data[40],
        streaming: data[42] == 1,
        saved: data[2] == 1,
    })
}

fn parse_ap(data: &[u8]) -> Option<Ap> {
    if data.len() < 36 {
        return None;
    }
    let len = data[2] as usize;
    if len == 0 || len > 32 {
        return None;
    }
    Some(Ap {
        rssi: data[0] as i8,
        open: data[1] == 1,
        ssid: String::from_utf8_lossy(&data[4..4 + len]).into_owned(),
    })
}

fn pipe(serial: &str) -> io::Result<Pipe> {
    wireless::Pipe::open(serial, || Ok(()))
}

fn read_status(dev: &Pipe) -> io::Result<NetStatus> {
    let mut data = [0; 64];
    dev.control(0x40, 0, &mut data)?;
    parse_net(&data)
}

pub fn scan_board(serial: &str) -> io::Result<WifiDone> {
    let dev = pipe(serial)?;
    dev.control(0x3d, 0, &mut [1])?;
    let start = Instant::now();
    loop {
        thread::sleep(Duration::from_millis(200));
        let net = read_status(&dev)?;
        if net.state != 1 || start.elapsed() > Duration::from_secs(8) {
            break;
        }
    }
    let mut aps = Vec::new();
    for index in 0..16u16 {
        let mut data = [0; 40];
        dev.control(0x43, index, &mut data)?;
        match parse_ap(&data) {
            Some(ap) => aps.push(ap),
            None => break,
        }
    }
    let message = if aps.is_empty() {
        "没有扫描到 Wi-Fi".into()
    } else {
        format!("扫描到 {} 个网络", aps.len())
    };
    Ok(WifiDone {
        message,
        error: false,
        aps: Some(aps),
    })
}

pub fn join_board(serial: &str, ssid: &str, pass: &str) -> io::Result<WifiDone> {
    let ssid_b = ssid.as_bytes();
    let pass_b = pass.as_bytes();
    if !(1..=32).contains(&ssid_b.len()) || !(pass_b.is_empty() || (8..=63).contains(&pass_b.len()))
    {
        return Err(io::Error::other("Wi-Fi 参数无效"));
    }
    let dev = pipe(serial)?;
    let mut packet = [0u8; 128];
    packet[0] = ssid_b.len() as u8;
    packet[1] = pass_b.len() as u8;
    packet[2..2 + ssid_b.len()].copy_from_slice(ssid_b);
    packet[34..34 + pass_b.len()].copy_from_slice(pass_b);
    let sent = dev.control(0x3e, 0, &mut packet);
    packet.zeroize();
    sent?;
    let start = Instant::now();
    loop {
        thread::sleep(Duration::from_millis(250));
        let net = read_status(&dev)?;
        if net.state == 5 {
            return Ok(WifiDone {
                message: fail_text(net.fail).into(),
                error: true,
                aps: None,
            });
        }
        if net.state == 3 || (net.ip != [0, 0, 0, 0] && net.state != 2) {
            return Ok(WifiDone {
                message: format!(
                    "板卡已连接 {} · {}.{}.{}.{}",
                    net.ssid, net.ip[0], net.ip[1], net.ip[2], net.ip[3]
                ),
                error: false,
                aps: None,
            });
        }
        if start.elapsed() > Duration::from_secs(22) {
            return Ok(WifiDone {
                message: fail_text(2).into(),
                error: true,
                aps: None,
            });
        }
    }
}

pub fn join_env(serial: &str) -> io::Result<()> {
    let ssid = env::var("TAUTOG_WIFI_SSID").map_err(|_| io::Error::other("缺少 Wi-Fi 名称"))?;
    let mut pass = env::var("TAUTOG_WIFI_PSK").map_err(|_| io::Error::other("缺少 Wi-Fi 密码"))?;
    let result = join_board(serial, &ssid, &pass);
    pass.zeroize();
    let done = result?;
    if done.error {
        Err(io::Error::other(done.message))
    } else {
        println!("{}", done.message);
        Ok(())
    }
}

pub fn forget_board(serial: &str) -> io::Result<WifiDone> {
    let dev = pipe(serial)?;
    dev.control(0x3f, 0, &mut [1])?;
    Ok(WifiDone {
        message: "已忘记板卡上的 Wi-Fi".into(),
        error: false,
        aps: None,
    })
}

pub fn stop_board(serial: &str) -> io::Result<()> {
    if !wireless::valid_serial(serial) {
        return Ok(());
    }
    let dev = pipe(serial)?;
    dev.control(0x42, 0, &mut [1])?;
    Ok(())
}

impl Endpoint {
    pub fn duplicate(&self) -> Self {
        Self {
            inner: match &self.inner {
                Inner::Usb(pipe) => Inner::Usb(pipe.duplicate()),
                Inner::Net(net) => Inner::Net(NetLink {
                    shared: net.shared.clone(),
                }),
            },
            pending: Vec::new(),
        }
    }

    pub fn stop(&self) {
        match &self.inner {
            Inner::Usb(pipe) => pipe.stop(),
            Inner::Net(net) => net.stop(),
        }
    }
}

impl Read for Endpoint {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.pending.is_empty() {
            let mut buf = [0u8; 4096];
            let n = match &mut self.inner {
                Inner::Usb(pipe) => pipe.read(&mut buf)?,
                Inner::Net(net) => net.read(&mut buf)?,
            };
            if n == 0 {
                return Ok(0);
            }
            self.pending.extend_from_slice(&buf[..n]);
        }
        let n = out.len().min(self.pending.len());
        out[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Ok(n)
    }
}

impl Write for Endpoint {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match &mut self.inner {
            Inner::Usb(pipe) => pipe.write(data),
            Inner::Net(net) => net.write(data),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match &mut self.inner {
            Inner::Usb(pipe) => pipe.flush(),
            Inner::Net(net) => net.flush(),
        }
    }
}

impl NetLink {
    fn stop(&self) {
        self.shared.stopped.store(true, Ordering::Release);
        if let Some(mut sock) = self.shared.sock.lock().unwrap().take() {
            let _ = sock.close(None);
        }
    }

    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.shared.stopped.load(Ordering::Acquire) {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            if self
                .shared
                .deadline
                .lock()
                .unwrap()
                .is_some_and(|deadline| Instant::now() >= deadline)
                && self.shared.incoming.lock().unwrap().is_empty()
            {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "公网等待超时"));
            }
            {
                let mut incoming = self.shared.incoming.lock().unwrap();
                if !incoming.is_empty() {
                    let n = out.len().min(incoming.len());
                    for (slot, byte) in out.iter_mut().zip(incoming.drain(..n)) {
                        *slot = byte;
                    }
                    return Ok(n);
                }
            }
            let mut guard = self.shared.sock.lock().unwrap();
            let Some(sock) = guard.as_mut() else {
                return Err(io::ErrorKind::ConnectionAborted.into());
            };
            match sock.read() {
                Ok(Message::Binary(bytes)) => {
                    drop(guard);
                    self.shared.incoming.lock().unwrap().extend(bytes);
                }
                Ok(Message::Ping(bytes)) => {
                    sock.send(Message::Pong(bytes)).map_err(ws_err)?;
                }
                Ok(Message::Pong(_)) => {}
                Ok(Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed) => return Ok(0),
                Err(tungstenite::Error::Io(e))
                    if e.kind() == io::ErrorKind::TimedOut
                        || e.kind() == io::ErrorKind::WouldBlock => {}
                Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidData, "公网帧类型无效")),
                Err(e) => return Err(ws_err(e)),
            }
        }
    }

    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        if self.shared.stopped.load(Ordering::Acquire) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        let n = data.len().min(8192);
        let mut guard = self.shared.sock.lock().unwrap();
        let Some(sock) = guard.as_mut() else {
            return Err(io::ErrorKind::ConnectionAborted.into());
        };
        sock.send(Message::Binary(data[..n].to_vec().into()))
            .map_err(ws_err)?;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self.shared.sock.lock().unwrap();
        if let Some(sock) = guard.as_mut() {
            sock.flush().map_err(ws_err)?;
        }
        Ok(())
    }
}

fn ws_err(err: tungstenite::Error) -> io::Error {
    match err {
        tungstenite::Error::Io(e) => e,
        tungstenite::Error::ConnectionClosed => io::ErrorKind::UnexpectedEof.into(),
        _ => io::Error::other("公网连接失败"),
    }
}

fn arm_timeout(stream: &mut MaybeTlsStream<TcpStream>) {
    let tcp = match stream {
        MaybeTlsStream::Plain(tcp) => tcp,
        MaybeTlsStream::Rustls(tls) => tls.get_mut(),
        _ => return,
    };
    let _ = tcp.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(20)));
}

pub fn dial() -> io::Result<Endpoint> {
    let settings = Settings::load()?;
    if !valid_url(&settings.url) {
        return Err(io::Error::other("公网地址无效"));
    }
    let (mut sock, _) = tungstenite::connect(&settings.url).map_err(|_| io::Error::other("公网连接失败"))?;
    arm_timeout(sock.get_mut());
    Ok(Endpoint {
        inner: Inner::Net(NetLink {
            shared: Arc::new(NetShared {
                sock: Mutex::new(Some(sock)),
                incoming: Mutex::new(VecDeque::new()),
                stopped: AtomicBool::new(false),
                deadline: Mutex::new(None),
            }),
        }),
        pending: Vec::new(),
    })
}

pub fn open_board(serial: &str, check: &impl Fn() -> io::Result<()>) -> io::Result<Endpoint> {
    let settings = Settings::load()?;
    if !valid_url(&settings.url) {
        return Err(io::Error::other("公网地址无效"));
    }
    let dev = Pipe::open(serial, check)?;
    let mut packet = [0u8; 128];
    let url = settings.url.as_bytes();
    packet[..url.len()].copy_from_slice(url);
    dev.control(0x41, 0, &mut packet)?;
    let start = Instant::now();
    loop {
        if let Err(error) = check() {
            dev.stop();
            return Err(error);
        }
        let net = read_status(&dev)?;
        if net.streaming {
            break;
        }
        if net.state == 5 {
            return Err(io::Error::other(fail_text(net.fail)));
        }
        if start.elapsed() > Duration::from_secs(30) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "公网连接超时"));
        }
        thread::sleep(Duration::from_millis(200));
    }
    Ok(Endpoint {
        inner: Inner::Usb(dev),
        pending: Vec::new(),
    })
}

fn write_frame(io: &mut impl Write, typ: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME {
        return Err(io::Error::other("公网控制帧过长"));
    }
    let mut body = Vec::with_capacity(3 + payload.len());
    body.push(typ);
    body.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    body.extend_from_slice(payload);
    io.write_all(&body)?;
    io.flush()
}

fn read_frame(io: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 3];
    io.read_exact(&mut hdr)?;
    let n = u16::from_be_bytes([hdr[1], hdr[2]]) as usize;
    if n > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "公网控制帧过长"));
    }
    let mut payload = vec![0; n];
    if n > 0 {
        io.read_exact(&mut payload)?;
    }
    Ok((hdr[0], payload))
}

fn discover_message(nonce: &[u8], pubkey: &[u8]) -> Vec<u8> {
    let mut msg = b"tautog-discover-v1".to_vec();
    msg.extend_from_slice(nonce);
    msg.extend_from_slice(pubkey);
    msg
}

fn bind_message(eph_c: &[u8], eph_s: &[u8], nonce: &[u8], name: &str, pubkey: &[u8]) -> Vec<u8> {
    let mut msg = b"tautog-bind-v1".to_vec();
    msg.extend_from_slice(eph_c);
    msg.extend_from_slice(eph_s);
    msg.extend_from_slice(nonce);
    msg.extend_from_slice(name.as_bytes());
    msg.extend_from_slice(pubkey);
    msg
}

fn derive(shared: &[u8], nonce: &[u8]) -> io::Result<[u8; 32]> {
    let hk = Hkdf::<Sha256>::new(Some(nonce), shared);
    let mut okm = [0u8; 32];
    hk.expand(b"tautog-public-v1", &mut okm)
        .map_err(|_| io::Error::other("密钥派生失败"))?;
    Ok(okm)
}

pub fn server_handshake(io: &mut impl ReadWrite, check: &impl Fn() -> io::Result<()>) -> io::Result<[u8; 32]> {
    let settings = Settings::load()?;
    if !valid_name(&settings.name) {
        return Err(io::Error::other("请先填写公网注册名称"));
    }
    let allow = allowlist(&settings)?;
    write_frame(io, SERVER, settings.name.as_bytes())?;
    let (typ, _) = read_frame(io)?;
    if typ != OK {
        return Err(io::Error::other("公网登记失败"));
    }
    let mut seen = VecDeque::<[u8; 32]>::new();
    loop {
        check()?;
        let (typ, payload) = read_frame(io)?;
        if typ == BIND {
            break;
        }
        if typ != FIND || payload.len() != 136 {
            continue;
        }
        let cid = payload[..8].to_vec();
        let body = &payload[8..];
        let Ok(pk) = VerifyingKey::from_bytes(body[..32].try_into().unwrap()) else {
            continue;
        };
        if allow.iter().all(|item| item.to_bytes() != pk.to_bytes()) {
            continue;
        }
        let mut nonce = [0u8; 32];
        nonce.copy_from_slice(&body[32..64]);
        if seen.iter().any(|item| item == &nonce) {
            continue;
        }
        let Ok(sig) = Signature::from_slice(&body[64..128]) else {
            continue;
        };
        if pk.verify(&discover_message(&nonce, &pk.to_bytes()), &sig).is_err() {
            continue;
        }
        if seen.len() == 32 {
            seen.pop_front();
        }
        seen.push_back(nonce);
        let mut offer = cid;
        offer.extend_from_slice(settings.name.as_bytes());
        write_frame(io, OFFER, &offer)?;
    }
    finish_bind(io, true, &settings.name, None, &allow)
}

pub fn client_handshake(
    io: &mut impl ReadWrite,
    remote: &str,
    check: &impl Fn() -> io::Result<()>,
) -> io::Result<[u8; 32]> {
    if !valid_name(remote) {
        return Err(io::Error::other("请选择公网主机"));
    }
    let settings = Settings::load()?;
    let key = decode_key(&settings.seed).map_err(|_| io::Error::other("请先导入客户端私钥"))?;
    write_frame(io, CLIENT, &[])?;
    let (typ, _) = read_frame(io)?;
    if typ != OK {
        return Err(io::Error::other("公网登记失败"));
    }
    let pk = key.verifying_key();
    let mut nonce = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let sig = key.sign(&discover_message(&nonce, &pk.to_bytes()));
    let mut find = Vec::with_capacity(128);
    find.extend_from_slice(pk.as_bytes());
    find.extend_from_slice(&nonce);
    find.extend_from_slice(&sig.to_bytes());
    write_frame(io, FIND, &find)?;
    let start = Instant::now();
    loop {
        check()?;
        if start.elapsed() > Duration::from_secs(8) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "没有找到已授权的主机"));
        }
        let (typ, payload) = read_frame(io)?;
        if typ != OFFER {
            continue;
        }
        let name = String::from_utf8(payload).unwrap_or_default();
        if name == remote {
            write_frame(io, SELECT, remote.as_bytes())?;
            break;
        }
    }
    let (typ, _) = read_frame(io)?;
    if typ != BIND {
        return Err(io::Error::other("公网绑定失败"));
    }
    finish_bind(io, false, remote, Some(&key), &[])
}

fn finish_bind(
    io: &mut impl ReadWrite,
    server: bool,
    name: &str,
    key: Option<&SigningKey>,
    allow: &[VerifyingKey],
) -> io::Result<[u8; 32]> {
    if server {
        let mut eph_c = [0u8; 32];
        io.read_exact(&mut eph_c)?;
        let secret = EphemeralSecret::random_from_rng(rand::rngs::OsRng);
        let eph_s = PublicKey::from(&secret);
        let mut nonce = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let mut reply = [0u8; 64];
        reply[..32].copy_from_slice(eph_s.as_bytes());
        reply[32..].copy_from_slice(&nonce);
        io.write_all(&reply)?;
        io.flush()?;
        let mut auth = [0u8; 96];
        io.read_exact(&mut auth)?;
        let pk = VerifyingKey::from_bytes(auth[..32].try_into().unwrap())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "客户端公钥无效"))?;
        if allow.iter().all(|item| item.to_bytes() != pk.to_bytes()) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "客户端公钥未授权"));
        }
        let sig = Signature::from_slice(&auth[32..])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "客户端签名无效"))?;
        let msg = bind_message(&eph_c, eph_s.as_bytes(), &nonce, name, &pk.to_bytes());
        pk.verify(&msg, &sig)
            .map_err(|_| io::Error::new(io::ErrorKind::PermissionDenied, "客户端签名校验失败"))?;
        let shared = secret.diffie_hellman(&PublicKey::from(eph_c));
        derive(shared.as_bytes(), &nonce)
    } else {
        let key = key.ok_or_else(|| io::Error::other("请先导入客户端私钥"))?;
        let secret = EphemeralSecret::random_from_rng(rand::rngs::OsRng);
        let eph_c = PublicKey::from(&secret);
        io.write_all(eph_c.as_bytes())?;
        io.flush()?;
        let mut reply = [0u8; 64];
        io.read_exact(&mut reply)?;
        let eph_s: [u8; 32] = reply[..32].try_into().unwrap();
        let nonce: [u8; 32] = reply[32..].try_into().unwrap();
        let pk = key.verifying_key();
        let msg = bind_message(eph_c.as_bytes(), &eph_s, &nonce, name, &pk.to_bytes());
        let sig = key.sign(&msg);
        let mut auth = [0u8; 96];
        auth[..32].copy_from_slice(pk.as_bytes());
        auth[32..].copy_from_slice(&sig.to_bytes());
        io.write_all(&auth)?;
        io.flush()?;
        let shared = secret.diffie_hellman(&PublicKey::from(eph_s));
        derive(shared.as_bytes(), &nonce)
    }
}

pub fn list_hosts() -> io::Result<Vec<String>> {
    let settings = Settings::load()?;
    let key = decode_key(&settings.seed).map_err(|_| io::Error::other("请先导入客户端私钥"))?;
    let mut io = dial()?;
    write_frame(&mut io, CLIENT, &[])?;
    let (typ, _) = read_frame(&mut io)?;
    if typ != OK {
        return Err(io::Error::other("公网登记失败"));
    }
    let pk = key.verifying_key();
    let mut nonce = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let sig = key.sign(&discover_message(&nonce, &pk.to_bytes()));
    let mut find = Vec::with_capacity(128);
    find.extend_from_slice(pk.as_bytes());
    find.extend_from_slice(&nonce);
    find.extend_from_slice(&sig.to_bytes());
    write_frame(&mut io, FIND, &find)?;
    if let Inner::Net(net) = &io.inner {
        *net.shared.deadline.lock().unwrap() = Some(Instant::now() + Duration::from_secs(2));
    }
    let mut names = Vec::new();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        match read_frame(&mut io) {
            Ok((OFFER, payload)) => {
                if let Ok(name) = String::from_utf8(payload) {
                    if valid_name(&name) && !names.contains(&name) {
                        names.push(name);
                    }
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::TimedOut || e.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
    }
    Ok(names)
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

pub fn serve_command(
    serial: &str,
    chunk: u8,
    timeout: u8,
    shell: u8,
    wait: u8,
    allow_proxy: bool,
) -> io::Result<Command> {
    if !wireless::valid_serial(serial) {
        return Err(io::Error::other("请选择本机无线板卡"));
    }
    let mut command = Command::new(env::current_exe()?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command.args([
        "--public-serve",
        serial,
        &chunk.to_string(),
        &timeout.to_string(),
        &shell.to_string(),
        &wait.to_string(),
    ]);
    if allow_proxy {
        command.arg("--allow-proxy");
    }
    Ok(command)
}

pub fn client_command(
    name: &str,
    chunk: u8,
    timeout: u8,
    wait: u8,
    socks: Option<u16>,
) -> io::Result<Command> {
    if !valid_name(name) {
        return Err(io::Error::other("请选择公网主机"));
    }
    let mut command = Command::new(env::current_exe()?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command.args([
        "--public-client",
        name,
        &chunk.to_string(),
        &timeout.to_string(),
        &wait.to_string(),
    ]);
    if let Some(port) = socks {
        command.args(["--socks", &port.to_string()]);
    }
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(rejected.is_err());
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
}
