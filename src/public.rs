//! Public-mode directory, key authentication and the board Wi-Fi helper.
//! The relay only forwards bytes. The private key stays in public.json.
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hkdf::Hkdf;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    collections::VecDeque,
    env, fs,
    io::{self, Read, Write},
    path::PathBuf,
    sync::{Arc, OnceLock},
    thread,
    time::{Duration, Instant},
};
mod net;
use net::NetLink;
#[cfg(feature = "gui")]
use std::process::Command;
use x25519_dalek::{EphemeralSecret, PublicKey};
use zeroize::Zeroize;

#[cfg(feature = "gui")]
use crate::wireless;
use crate::{transport::HandshakeError, wireless::Pipe};

pub const DEFAULT_URL: &str = "wss://tautog.guanyue233.cn/pJZpQdiRsQG4RdDB7iJr";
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
    seed: String,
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

#[cfg(feature = "gui")]
#[derive(Clone, Debug)]
pub struct Ap {
    pub ssid: String,
    pub rssi: i8,
    pub open: bool,
}

#[derive(Clone, Debug)]
pub struct WifiDone {
    pub message: String,
    #[cfg(feature = "gui")]
    pub aps: Option<Vec<Ap>>,
}

pub struct Endpoint {
    inner: Inner,
}

enum Inner {
    Usb(Pipe, [u8; 8]),
    Net(NetLink),
}

pub fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && !name.trim().is_empty()
        && name.chars().all(|c| !c.is_control())
}

pub fn valid_url(url: &str) -> bool {
    (8..=120).contains(&url.len())
        && url.starts_with("wss://")
        && !url.contains('#')
        && !url.chars().any(|c| c.is_control() || c == ' ')
        && url
            .parse::<tokio_tungstenite::tungstenite::http::Uri>()
            .is_ok_and(|uri| {
                let Some(authority) = uri.authority() else {
                    return false;
                };
                let host = authority.host();
                if host.is_empty() || authority.as_str().contains('@') {
                    return false;
                }
                // The URI parser can accept an authority with an invalid port.
                // Reject it here instead of silently connecting to port 443.
                let suffix = &authority.as_str()[host.len()..];
                suffix.is_empty()
                    || suffix.strip_prefix(':').is_some_and(|s| {
                        s.bytes().all(|c| c.is_ascii_digit())
                            && s.parse::<u16>().is_ok_and(|port| port != 0)
                    })
            })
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
        if !valid_url(&cfg.url)
            || (!cfg.seed.is_empty() && (cfg.seed.len() != 64 || decode_key(&cfg.seed).is_err()))
        {
            return Err(invalid());
        }
        if cfg
            .extra
            .iter()
            .any(|item| item.len() != 64 || decode_pub(item).is_err())
        {
            return Err(invalid());
        }
        Ok(cfg)
    }

    #[cfg(feature = "gui")]
    pub fn save(&self) -> io::Result<()> {
        self.save_to(&config_path()?, false)
    }

    #[cfg(feature = "gui")]
    pub fn reset() -> io::Result<()> {
        Self::default().save_to(&config_path()?, true)
    }

    #[cfg(feature = "gui")]
    fn save_to(&self, path: &std::path::Path, reset: bool) -> io::Result<()> {
        if !reset {
            match fs::read(path) {
                Ok(bytes) => {
                    Self::decode(&bytes)?;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
        if !self.name.is_empty() && !valid_name(&self.name) {
            return Err(io::Error::other("公网名称无效"));
        }
        if !valid_url(&self.url) {
            return Err(io::Error::other("公网地址无效"));
        }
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
            fs::rename(&tmp, path)
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_result
    }

    pub fn has_key(&self) -> bool {
        decode_key(&self.seed).is_ok()
    }

    #[cfg(feature = "gui")]
    pub fn public_hex(&self) -> Option<String> {
        let key = decode_key(&self.seed).ok()?;
        Some(hex_encode(&key.verifying_key().to_bytes()))
    }

    #[cfg(any(feature = "gui", test))]
    pub fn set_key(&mut self, hex_seed: &str) -> io::Result<()> {
        let key = decode_key(hex_seed.trim())?;
        self.seed.zeroize();
        self.seed = hex_encode(&key.to_bytes());
        Ok(())
    }

    #[cfg(feature = "gui")]
    pub fn extras(&self) -> &[String] {
        &self.extra
    }

    #[cfg(feature = "gui")]
    pub fn add_extra(&mut self, hex_pub: &str) -> io::Result<()> {
        let key = decode_pub(hex_pub.trim())?;
        let hex = hex_encode(&key.to_bytes());
        if hex == BUILTIN_PUB || self.extra.iter().any(|item| item == &hex) {
            return Ok(());
        }
        self.extra.push(hex);
        Ok(())
    }

    #[cfg(feature = "gui")]
    pub fn remove_extra(&mut self, hex_pub: &str) {
        let hex = hex_pub.trim().to_ascii_lowercase();
        self.extra.retain(|item| item != &hex);
    }
}

#[cfg(any(feature = "gui", test))]
fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_hex(text: &str) -> io::Result<Vec<u8>> {
    let text = text.trim();
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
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
    VerifyingKey::from_bytes(&raw)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "公钥无效"))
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
        2 => "Wi-Fi 连接超时或已断开",
        3 => "公网连接失败",
        4 => "板卡没有已保存的 Wi-Fi",
        5 => "板卡保存或清除 Wi-Fi 失败",
        6 => "板卡恢复配对失败",
        _ => "公网连接失败",
    }
}

fn board_failure(code: u8) -> io::Error {
    // Retrying the same unsaved network or invalid Wi-Fi credentials prevents
    // the operator from correcting them while the listener owns the board.
    let kind = match code {
        1 | 4..=6 => io::ErrorKind::InvalidInput,
        _ => io::ErrorKind::ConnectionAborted,
    };
    io::Error::new(kind, fail_text(code))
}

struct NetStatus {
    state: u8,
    ssid: String,
    ip: [u8; 4],
    fail: u8,
    streaming: bool,
    saved: bool,
    #[cfg(feature = "gui")]
    ap_count: u8,
    busy: bool,
    holding: bool,
}

fn parse_net(data: &[u8]) -> io::Result<NetStatus> {
    if data.len() != 64
        || data[45] != 2
        || data[0] > 6
        || data[2] > 1
        || data[3] > 32
        || data[40] > 6
        || data[41] > 16
        || data[42..=44].iter().any(|v| *v > 1)
        || (data[0] == 5) != (data[40] != 0)
        || data[42] != 0 && data[0] != 4
        || data[0] != 0 && data[44] == 0
        || data[46..].iter().any(|v| *v != 0)
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "板卡状态无效"));
    }
    let len = data[3] as usize;
    Ok(NetStatus {
        state: data[0],
        ssid: String::from_utf8_lossy(&data[4..4 + len]).into_owned(),
        ip: data[36..40].try_into().unwrap(),
        fail: data[40],
        streaming: data[42] == 1,
        saved: data[2] == 1,
        #[cfg(feature = "gui")]
        ap_count: data[41],
        busy: data[43] != 0,
        holding: data[44] != 0,
    })
}

#[cfg(feature = "gui")]
fn parse_ap(data: &[u8]) -> Option<Ap> {
    if data.len() != 40 || !matches!(data[1], 1 | 2) {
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

// Share the original serial with the owner of the worker. Invalid settings,
// cancelled opens and unavailable devices must not trigger a later USB STOP.
#[derive(Clone, Default)]
pub struct BoardUse(Arc<OnceLock<String>>);

impl BoardUse {
    pub fn acquire(&self, serial: &str) {
        let original = self.0.get_or_init(|| serial.to_owned());
        debug_assert_eq!(original, serial);
    }

    pub fn serial(&self) -> Option<&str> {
        self.0.get().map(String::as_str)
    }

    pub fn finish_cli(&self, result: io::Result<()>) -> io::Result<()> {
        let Some(serial) = self.serial() else {
            return result;
        };
        match (result, stop_board(serial)) {
            (Err(cause), Err(restore)) => Err(io::Error::other(format!(
                "{cause} · 恢复板卡配对失败 · {restore}"
            ))),
            (result, restored) => result.and(restored),
        }
    }
}

fn board(serial: &str, usage: &BoardUse, check: &impl Fn() -> io::Result<()>) -> io::Result<Pipe> {
    let dev = Pipe::open(serial, check)?;
    // Check the current layout before changing the radio. A previous process
    // may have left an unfinished scan or a listening WebSocket behind.
    let status = read_status(&dev)?;
    check()?;
    usage.acquire(serial);
    if status.busy || matches!(status.state, 1 | 2 | 4) || status.fail == 6 {
        release(&dev, check)?;
    }
    check()?;
    Ok(dev)
}

fn read_status(dev: &Pipe) -> io::Result<NetStatus> {
    let mut data = [0; 64];
    dev.control(0x40, 0, &mut data)?;
    parse_net(&data)
}

fn wait_status(
    dev: &Pipe,
    wait: Duration,
    check: &impl Fn() -> io::Result<()>,
    ready: impl Fn(&NetStatus) -> bool,
) -> io::Result<NetStatus> {
    let deadline = Instant::now() + wait;
    loop {
        check()?;
        let status = read_status(dev)?;
        if !status.busy {
            if status.state == 5 {
                return Err(board_failure(status.fail));
            }
            if ready(&status) {
                return Ok(status);
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "等待板卡响应超时"));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(feature = "gui")]
pub fn scan_board(
    serial: &str,
    usage: &BoardUse,
    check: &impl Fn() -> io::Result<()>,
) -> io::Result<WifiDone> {
    let dev = board(serial, usage, check)?;
    dev.control(0x3d, 0, &mut [1])?;
    let net = wait_status(&dev, Duration::from_secs(10), check, |net| {
        matches!(net.state, 3 | 6)
    })?;
    let mut aps = Vec::new();
    for index in 0..u16::from(net.ap_count) {
        check()?;
        let mut data = [0; 40];
        dev.control(0x43, index, &mut data)?;
        aps.push(
            parse_ap(&data)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "板卡 Wi-Fi 列表无效"))?,
        );
    }
    let message = if aps.is_empty() {
        "没有扫描到 Wi-Fi".into()
    } else {
        format!("扫描到 {} 个网络", aps.len())
    };
    Ok(WifiDone {
        message,
        aps: Some(aps),
    })
}

pub fn join_board(
    serial: &str,
    ssid: &str,
    pass: &str,
    usage: &BoardUse,
    check: &impl Fn() -> io::Result<()>,
) -> io::Result<WifiDone> {
    let ssid_b = ssid.as_bytes();
    let pass_b = pass.as_bytes();
    if !(1..=32).contains(&ssid_b.len())
        || !(pass_b.is_empty() || (8..=63).contains(&pass_b.len()))
        || ssid_b.contains(&0)
        || pass_b.contains(&0)
    {
        return Err(io::Error::other("Wi-Fi 参数无效"));
    }
    let dev = board(serial, usage, check)?;
    let mut packet = [0u8; 128];
    packet[0] = ssid_b.len() as u8;
    packet[1] = pass_b.len() as u8;
    packet[2..2 + ssid_b.len()].copy_from_slice(ssid_b);
    packet[34..34 + pass_b.len()].copy_from_slice(pass_b);
    let sent = dev.control(0x3e, 0, &mut packet);
    packet.zeroize();
    sent?;
    let net = wait_status(&dev, Duration::from_secs(24), check, |net| {
        net.state == 3 && net.saved && net.ip != [0; 4] && net.ssid == ssid
    })?;
    Ok(WifiDone {
        message: format!(
            "板卡已连接 {} · {}.{}.{}.{}",
            net.ssid, net.ip[0], net.ip[1], net.ip[2], net.ip[3]
        ),
        #[cfg(feature = "gui")]
        aps: None,
    })
}

pub fn join_env(serial: &str) -> io::Result<()> {
    let ssid = env::var("TAUTOG_WIFI_SSID").map_err(|_| io::Error::other("缺少 Wi-Fi 名称"))?;
    let mut pass = env::var("TAUTOG_WIFI_PSK").map_err(|_| io::Error::other("缺少 Wi-Fi 密码"))?;
    let usage = BoardUse::default();
    let result = join_board(serial, &ssid, &pass, &usage, &|| Ok(()));
    pass.zeroize();
    usage.finish_cli(result.map(|done| println!("{}", done.message)))
}

#[cfg(feature = "gui")]
pub fn forget_board(
    serial: &str,
    usage: &BoardUse,
    check: &impl Fn() -> io::Result<()>,
) -> io::Result<WifiDone> {
    let dev = board(serial, usage, check)?;
    dev.control(0x3f, 0, &mut [1])?;
    wait_status(&dev, Duration::from_secs(4), check, |net| {
        !net.saved && net.state == 6
    })?;
    Ok(WifiDone {
        message: "已忘记板卡上的 Wi-Fi".into(),
        aps: None,
    })
}

fn release(dev: &Pipe, check: &impl Fn() -> io::Result<()>) -> io::Result<()> {
    dev.control(0x42, 0, &mut [1])?;
    wait_status(dev, Duration::from_secs(5), check, |net| {
        !net.holding && net.state == 0
    })?;
    Ok(())
}

pub fn stop_board(serial: &str) -> io::Result<()> {
    let dev = Pipe::open(serial, || Ok(()))?;
    if read_status(&dev)?.holding {
        release(&dev, &|| Ok(()))?;
    }
    Ok(())
}

impl Endpoint {
    pub fn duplicate(&self) -> Self {
        Self {
            inner: match &self.inner {
                Inner::Usb(pipe, token) => Inner::Usb(pipe.duplicate(), *token),
                Inner::Net(net) => Inner::Net(net.duplicate()),
            },
        }
    }

    pub fn stop(&self) {
        match &self.inner {
            Inner::Usb(pipe, _) => pipe.stop(),
            Inner::Net(net) => net.stop(),
        }
    }

    pub fn register_board(&mut self, settings: &Settings) -> io::Result<Registration> {
        let Inner::Usb(pipe, token) = &mut self.inner else {
            return Err(io::Error::other("公网登记需要板卡"));
        };
        sync_board(pipe, token)?;
        Registration::start(pipe, settings)
    }
}

fn sync_board(io: &mut (impl Read + Write), token: &[u8; 8]) -> io::Result<()> {
    let mut marker = [0; 12];
    marker[..4].copy_from_slice(b"P2TX");
    marker[4..].copy_from_slice(token);
    io.write_all(&marker)?;
    io.flush()?;
    marker[..4].copy_from_slice(b"P2RX");
    crate::wireless::read_sync_marker(io, &marker)
}

impl Read for Endpoint {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        match &mut self.inner {
            Inner::Usb(pipe, _) => pipe.read(out),
            Inner::Net(net) => net.read(out),
        }
    }
}

impl Write for Endpoint {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match &mut self.inner {
            Inner::Usb(pipe, _) => pipe.write(data),
            Inner::Net(net) => net.write(data),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match &mut self.inner {
            Inner::Usb(pipe, _) => pipe.flush(),
            Inner::Net(net) => net.flush(),
        }
    }
}

pub fn dial(url: &str, wait: u8, secs: u8) -> io::Result<Endpoint> {
    let link = NetLink::connect(
        url,
        Duration::from_secs(wait.into()),
        Duration::from_secs(secs.into()),
    )?;
    Ok(Endpoint {
        inner: Inner::Net(link),
    })
}

pub(crate) fn ensure_streaming(pipe: &Pipe) -> io::Result<()> {
    let status = read_status(pipe)?;
    if status.state == 4 && status.streaming && !status.busy && status.holding {
        return Ok(());
    }
    Err(board_failure(status.fail))
}

fn open_packet(url: &str) -> io::Result<([u8; 128], [u8; 8])> {
    if !valid_url(url) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "公网地址无效"));
    }
    let mut token = [0; 8];
    rand::rngs::OsRng.fill_bytes(&mut token);
    // A short USB control OUT leaves a zero-filled tail on the board.
    token[7] |= 1;
    let mut packet = [0; 128];
    packet[..url.len()].copy_from_slice(url.as_bytes());
    packet[120..].copy_from_slice(&token);
    Ok((packet, token))
}

pub fn open_board(
    serial: &str,
    settings: &Settings,
    secs: u8,
    usage: &BoardUse,
    check: &impl Fn() -> io::Result<()>,
) -> io::Result<Endpoint> {
    if !valid_name(&settings.name) {
        return Err(io::Error::other("请先填写公网注册名称"));
    }
    let (mut packet, token) = open_packet(&settings.url)?;
    let dev = board(serial, usage, check)?.with_timeout(secs);
    dev.control(0x41, 0, &mut packet)?;
    wait_status(&dev, Duration::from_secs(35), check, |net| {
        net.state == 4 && net.streaming && net.holding
    })?;
    dev.monitor(ensure_streaming)?;
    Ok(Endpoint {
        inner: Inner::Usb(dev, token),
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

pub struct Registration {
    name: String,
    allow: Vec<VerifyingKey>,
}

fn register(io: &mut (impl Read + Write), role: u8, name: &[u8]) -> io::Result<()> {
    write_frame(io, role, name)?;
    let (typ, payload) = read_frame(io)?;
    if typ != OK || !payload.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "公网登记失败"));
    }
    Ok(())
}

impl Registration {
    pub fn start(io: &mut (impl Read + Write), settings: &Settings) -> io::Result<Self> {
        if !valid_name(&settings.name) {
            return Err(io::Error::other("请先填写公网注册名称"));
        }
        let allow = allowlist(settings)?;
        register(io, SERVER, settings.name.as_bytes())?;
        Ok(Self {
            name: settings.name.clone(),
            allow,
        })
    }

    pub fn wait(
        &self,
        io: &mut (impl Read + Write),
        check: &impl Fn() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut seen = VecDeque::<[u8; 32]>::new();
        loop {
            check()?;
            let (typ, payload) = read_frame(io)?;
            if typ == BIND && payload.is_empty() {
                // Confirm all queued discovery replies have left this stream.
                return write_frame(io, OK, &[]);
            }
            if typ != FIND || payload.len() != 136 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "公网发现帧无效"));
            }
            let cid = payload[..8].to_vec();
            let body = &payload[8..];
            let Ok(pk) = VerifyingKey::from_bytes(body[..32].try_into().unwrap()) else {
                continue;
            };
            if self
                .allow
                .iter()
                .all(|item| item.to_bytes() != pk.to_bytes())
            {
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
            if pk
                .verify(&discover_message(&nonce, &pk.to_bytes()), &sig)
                .is_err()
            {
                continue;
            }
            if seen.len() == 32 {
                seen.pop_front();
            }
            seen.push_back(nonce);
            let mut offer = cid;
            offer.extend_from_slice(self.name.as_bytes());
            write_frame(io, OFFER, &offer)?;
        }
    }

    pub fn finish(&self, io: &mut (impl Read + Write)) -> Result<[u8; 32], HandshakeError> {
        finish_bind(io, true, &self.name, None, &self.allow)
    }
}

fn discover(io: &mut (impl Read + Write), settings: &Settings) -> io::Result<SigningKey> {
    let key = decode_key(&settings.seed).map_err(|_| io::Error::other("请先导入客户端私钥"))?;
    register(io, CLIENT, &[])?;
    let pk = key.verifying_key();
    let mut nonce = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let sig = key.sign(&discover_message(&nonce, &pk.to_bytes()));
    let mut find = Vec::with_capacity(128);
    find.extend_from_slice(pk.as_bytes());
    find.extend_from_slice(&nonce);
    find.extend_from_slice(&sig.to_bytes());
    write_frame(io, FIND, &find)?;
    Ok(key)
}

fn offer_name(typ: u8, payload: Vec<u8>) -> io::Result<String> {
    if typ == OFFER
        && let Ok(name) = String::from_utf8(payload)
        && valid_name(&name)
    {
        return Ok(name);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "公网主机列表无效",
    ))
}

pub fn client_handshake(
    io: &mut (impl Read + Write),
    settings: &Settings,
    remote: &str,
    check: &impl Fn() -> io::Result<()>,
) -> Result<[u8; 32], HandshakeError> {
    if !valid_name(remote) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "请选择公网主机").into());
    }
    let key = discover(io, settings)?;
    let mut selected = false;
    loop {
        check()?;
        let (typ, payload) = read_frame(io)?;
        if selected && typ == BIND && payload.is_empty() {
            break;
        }
        // Other hosts may have answered FIND before the relay saw SELECT.
        let name = offer_name(typ, payload)?;
        if !selected && name == remote {
            write_frame(io, SELECT, remote.as_bytes())?;
            selected = true;
        }
    }
    finish_bind(io, false, remote, Some(&key), &[])
}

fn finish_bind(
    io: &mut (impl Read + Write),
    server: bool,
    name: &str,
    key: Option<&SigningKey>,
    allow: &[VerifyingKey],
) -> Result<[u8; 32], HandshakeError> {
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
            .map_err(|_| HandshakeError::Rejected)?;
        if allow.iter().all(|item| item.to_bytes() != pk.to_bytes()) {
            return Err(HandshakeError::Rejected);
        }
        let sig = Signature::from_slice(&auth[32..]).map_err(|_| HandshakeError::Rejected)?;
        let msg = bind_message(&eph_c, eph_s.as_bytes(), &nonce, name, &pk.to_bytes());
        pk.verify(&msg, &sig)
            .map_err(|_| HandshakeError::Rejected)?;
        let shared = secret.diffie_hellman(&PublicKey::from(eph_c));
        derive(shared.as_bytes(), &nonce).map_err(Into::into)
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
        derive(shared.as_bytes(), &nonce).map_err(Into::into)
    }
}

#[cfg(feature = "gui")]
pub fn list_hosts() -> io::Result<Vec<String>> {
    let settings = Settings::load()?;
    if !settings.has_key() {
        return Err(io::Error::other("请先导入客户端私钥"));
    }
    let mut link = NetLink::connect(
        &settings.url,
        Duration::from_secs(10),
        Duration::from_secs(5),
    )?;
    collect_hosts(&mut link, &settings, Duration::from_secs(2))
}

#[cfg(any(feature = "gui", test))]
fn collect_hosts(
    link: &mut NetLink,
    settings: &Settings,
    wait: Duration,
) -> io::Result<Vec<String>> {
    link.deadline = Some(Instant::now() + Duration::from_secs(5));
    discover(link, settings)?;
    let deadline = Instant::now() + wait;
    link.deadline = Some(deadline);
    let mut names = Vec::new();
    while Instant::now() < deadline {
        match read_frame(link) {
            Ok((typ, payload)) => {
                let name = offer_name(typ, payload)?;
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::TimedOut => break,
            Err(e) => return Err(e),
        }
    }
    names.sort();
    Ok(names)
}

#[cfg(feature = "gui")]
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

#[cfg(feature = "gui")]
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
mod tests;

#[cfg(test)]
mod loopback;
