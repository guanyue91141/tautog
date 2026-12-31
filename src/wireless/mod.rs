//! USB transport for a matched S2 Mini pair. The device keeps the long-term
//! credential. A host gets only the Noise PSK for this TCP generation.
use rand::RngCore;
mod pipeline;
use std::sync::{Mutex, OnceLock};
use std::{
    io::{self, Read, Write},
    sync::{Arc, Once},
    thread,
    time::Duration,
};
use zeroize::Zeroizing;

#[cfg(target_os = "linux")]
mod linux_access;
#[cfg(windows)]
#[path = "windows.rs"]
mod os;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod os;

// Full-speed bulk packets stay at 64 bytes. Short packets and ZLPs finish
// a host request early; two requests keep IN armed while the consumer runs.
const READ_SIZE: usize = 4096;
type ReadBlock = Box<[u8; READ_SIZE]>;

fn direction(request: u8) -> u8 {
    if matches!(
        request,
        0x31 | 0x32 | 0x33 | 0x35 | 0x38 | 0x3b | 0x3c | 0x3d | 0x3e | 0x3f | 0x41 | 0x42
    ) {
        0x41
    } else {
        0xc1
    }
}
trait Usb: Send + Sync {
    fn control(&self, request: u8, value: u16, data: &mut [u8]) -> io::Result<usize>;
    fn control_exact(&self, request: u8, value: u16, data: &mut [u8]) -> io::Result<()> {
        let count = self.control(request, value, data)?;
        if count != data.len() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                format!("USB 控制传输不完整 ({count}/{} 字节)，请重试", data.len()),
            ));
        }
        Ok(())
    }
    fn read_block(&self, data: &mut ReadBlock) -> io::Result<usize>;
    fn write(&self, data: &[u8], timeout_ms: u32) -> io::Result<usize>;
    fn abort(&self) {}
    fn summary(&self) -> String {
        String::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Board {
    pub serial: String,
    pub ap: bool,
    pub up: bool,
    pub busy: bool,
    generation: [u8; 16],
}

impl Board {
    #[cfg(feature = "gui")]
    pub fn role(&self) -> &'static str {
        if self.ap { "AP" } else { "Station" }
    }
    fn status(dev: &dyn Usb) -> io::Result<Self> {
        let mut b = [0; 26];
        dev.control_exact(0x30, 0, &mut b)?;
        if b[0] != 3 || b[1] > 1 || b[2] > 1 || b[3] > b[2] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "无法读取 S2 V3 状态，请更新两块板的固件",
            ));
        }
        Ok(Self {
            serial: b[4..10].iter().map(|n| format!("{n:02X}")).collect(),
            ap: b[1] == 1,
            up: b[2] == 1,
            busy: b[3] == 1,
            generation: b[10..].try_into().unwrap(),
        })
    }
}

// Only opening the OS handle is repeatable. A background scan holds it
// for STATUS. Only manual refresh reads DIAG and FAULT. Never replay a control transfer or change targets.
fn open_for_session<T>(
    mut open: impl FnMut() -> io::Result<T>,
    check: impl Fn() -> io::Result<()>,
    budget: Duration,
) -> io::Result<T> {
    let start = std::time::Instant::now();
    loop {
        check()?;
        match open() {
            Err(e) if e.kind() == io::ErrorKind::ResourceBusy && start.elapsed() < budget => {
                thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

fn devices(
    target: Option<&str>,
    manual: bool,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<impl Iterator<Item = io::Result<(Board, os::Device)>>> {
    #[cfg(windows)]
    let (paths, _) = (os::paths()?, manual);
    #[cfg(target_os = "linux")]
    let paths = linux_access::nodes(target)?;
    let connecting = target.is_some();
    Ok(paths.into_iter().map(move |path| {
        #[cfg(windows)]
        let open = || os::Device::open(&path);
        #[cfg(target_os = "linux")]
        let open = || os::Device::claim(path.open(manual, &check)?);
        let dev = if connecting {
            open_for_session(
                open,
                &check,
                Duration::from_millis(3 * crate::lifecycle::CONTROL_MS as u64 + 250),
            )?
        } else {
            open()?
        };
        check()?;
        let board = Board::status(&dev)?;
        #[cfg(target_os = "linux")]
        if board.serial != path.serial {
            return Err(io::Error::other("无线板卡序列号与 USB 描述符不符"));
        }
        Ok((board, dev))
    }))
}

#[cfg(feature = "gui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Maintenance {
    Reboot,
    Bootloader,
}

#[cfg(feature = "gui")]
impl Maintenance {
    pub fn title(self) -> &'static str {
        match self {
            Self::Reboot => "重启板卡",
            Self::Bootloader => "进入下载模式",
        }
    }

    fn packet(self, serial: &str) -> io::Result<(u8, [u8; 8])> {
        if !valid_serial(serial) {
            return Err(io::Error::other("无效的板卡序列号"));
        }
        let mut data = [0; 8];
        let mac =
            u64::from_str_radix(serial, 16).map_err(|_| io::Error::other("无效的板卡序列号"))?;
        data[..6].copy_from_slice(&mac.to_be_bytes()[2..]);
        let (op, suffix) = match self {
            Self::Reboot => (0x3b, b"RB"),
            Self::Bootloader => (0x3c, b"DL"),
        };
        data[6..].copy_from_slice(suffix);
        Ok((op, data))
    }

    pub fn send(self, target: &Board) -> io::Result<()> {
        let (op, mut data) = self.packet(&target.serial)?;
        let mut error = None;
        for item in devices(Some(&target.serial), true, || Ok(()))? {
            let (board, dev) = match item {
                Ok(found) => found,
                Err(e) => {
                    error = Some(e);
                    continue;
                }
            };
            if board.serial != target.serial {
                continue;
            }
            if board.ap != target.ap || board.busy || target.busy {
                return Err(io::Error::other("板卡角色变化或正在使用，请刷新"));
            }
            return dev.control_exact(op, 0, &mut data);
        }
        Err(error.unwrap_or_else(|| io::Error::other("未找到指定的 USB 板卡")))
    }
}

#[cfg(feature = "gui")]
pub struct Scan {
    pub partial_error: Option<String>,
    pub boards: Vec<Board>,
    pub diagnostics: Vec<(String, String)>,
}

// Same order as S2-Mini-Bridge/src/bridge.h. STATE and DIAG retain the
// previous reason across generations, even while the next one is active.
fn end_reason(code: u32) -> io::Result<&'static str> {
    match code {
        0 => Ok("无结束记录"),
        1 => Ok("主机释放"),
        2 => Ok("主机中止"),
        3 => Ok("板卡心跳过期"),
        4 => Ok("USB 软复位"),
        5 => Ok("板间 TCP 结束"),
        6 => Ok("两端角色冲突，请分别选择客户端与服务端"),
        7 => Ok("USB 断开、挂起或端点提交失败"),
        8 => Ok("关闭时排空超时"),
        9 => Ok("USB IN 写入停滞 15 秒"),
        10 => Ok("板间 TCP 写入停滞 15 秒"),
        11 => Ok("板间 TCP 套接字错误"),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("无效固件结束原因 {code}"),
        )),
    }
}

fn check_state(phase: u8, reason: u8, same_owner: bool) -> io::Result<()> {
    use io::ErrorKind::{ConnectionAborted, InvalidData, InvalidInput, TimedOut};
    let label = end_reason(reason.into())?;
    if phase > 7 {
        return Err(io::Error::new(InvalidData, format!("无效固件阶段 {phase}")));
    }
    if !same_owner && phase != 0 {
        return Err(io::Error::new(
            ConnectionAborted,
            format!("无线链路已换代 · 板卡最近结束原因 {reason}（{label}）"),
        ));
    }
    match phase {
        2..=5 => Ok(()),
        7 => Err(io::Error::new(ConnectionAborted, "无线链路正在排空")),
        _ => {
            let kind = match reason {
                3 | 8..=10 => TimedOut,
                6 => InvalidInput,
                _ => ConnectionAborted,
            };
            Err(io::Error::new(
                kind,
                format!("无线链路已断开 · 原因 {reason}（{label}）"),
            ))
        }
    }
}

#[cfg(any(feature = "gui", test))]
fn fault_summary(data: &[u8; 64]) -> io::Result<String> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "无效的 S2 故障快照");
    let field = |n: usize| u32::from_le_bytes(data[4 * n..4 * n + 4].try_into().unwrap());
    if &data[..4] != b"UF03" {
        return Err(invalid());
    }
    let storage = match field(15) {
        0 if data[4..60].iter().all(|&x| x == 0) => return Ok("无故障快照".into()),
        1 => "已存入 ROM",
        2 => "ROM 写入失败，仅存于 RAM",
        3 => "写入限频，仅存于 RAM",
        4 if data[4..60].iter().all(|&x| x == 0) => return Ok("故障快照读取失败".into()),
        _ => return Err(invalid()),
    };
    let reset = match field(2) {
        12 => Some("任务看门狗"),
        13 => Some("中断看门狗"),
        14 => Some("硬件看门狗"),
        15 => Some("程序异常"),
        16 => Some("供电电压过低"),
        _ => None,
    };
    if let Some(cause) = reset {
        if data[12..60].iter().any(|&n| n != 0) || field(15) == 3 {
            return Err(invalid());
        }
        return Ok(format!(
            "故障快照 #{}（{}）· 上次异常复位原因为{cause}",
            field(1),
            storage
        ));
    }
    if !matches!(field(2), 2 | 3 | 8..=11)
        || field(4) > 255
        || field(5) > 255
        || field(14) > 1
        || field(10) > 262144
        || field(11) > 262144
        || (field(14) == 1 && field(2) != 3)
    {
        return Err(invalid());
    }
    Ok(format!(
        "故障快照 #{}（{}）· 上电后 {} ms，{}，最近 SETUP/ACK 0x{:02x}/0x{:02x}，距应答 {} ms，USB 重新枚举{}，TCP 发/收 {}/{} B，待发 TCP/USB {}/{} B，片内 RAM 最低剩余 {} B",
        field(1),
        storage,
        field(3),
        end_reason(field(2))?,
        field(4),
        field(5),
        field(6),
        if field(14) == 1 {
            "已请求"
        } else {
            "未请求"
        },
        field(8),
        field(9),
        field(10),
        field(11),
        field(13)
    ))
}

#[cfg(any(feature = "gui", test))]
fn diagnostic_summary(dev: &dyn Usb) -> io::Result<String> {
    let mut data = [0; 64];
    dev.control_exact(0x34, 0, &mut data)?;
    // The firmware label is only for display. STATUS selects the USB protocol.
    let label: String = data[..16]
        .iter()
        .copied()
        .take_while(|&b| b != 0)
        .map(|b| {
            if b.is_ascii_graphic() {
                char::from(b)
            } else {
                '?'
            }
        })
        .collect();
    let version = if label.is_empty() { "未知" } else { &label };
    let count = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
    Ok(format!(
        "固件 {version} · 本次上电累计 建链 {} 次，心跳过期 {} 次，USB 满 {} 次，TCP 等待 {} 次，FIFO 峰值 {} B，USB IN 完成 {}，TCP 发/收 {}/{} B，无线断开 {}，最近结束原因 {}（{}），STA RSSI {}，会话 {}",
        count(16),
        count(20),
        count(24),
        count(28),
        count(32),
        count(36),
        count(40),
        count(44),
        count(48),
        count(52),
        end_reason(count(52))?,
        count(56) as i32,
        count(60)
    ))
}

#[cfg(feature = "gui")]
pub fn scan(manual: bool) -> io::Result<Scan> {
    scan_devices(devices(None, manual, || Ok(()))?, manual)
}

#[cfg(feature = "gui")]
fn scan_devices<D: Usb>(
    devices: impl Iterator<Item = io::Result<(Board, D)>>,
    manual: bool,
) -> io::Result<Scan> {
    let mut diagnostics = Vec::new();
    let mut found = Vec::new();
    let mut error = None;
    for item in devices {
        match item.and_then(|(board, dev)| {
            let summary = if manual {
                let summary = diagnostic_summary(&dev)?;
                let mut fault = [0; 64];
                dev.control_exact(0x3a, 0, &mut fault)?;
                Some(format!("{summary} · {}", fault_summary(&fault)?))
            } else {
                None
            };
            Ok((board, summary))
        }) {
            Ok((board, summary)) => {
                if let Some(summary) = summary {
                    diagnostics.push((
                        board.serial.clone(),
                        format!("{} {} · {summary}", board.role(), board.serial),
                    ));
                }
                found.push(board);
            }
            Err(e) => error = Some(e),
        }
    }
    if found.is_empty()
        && let Some(e) = error.take()
    {
        return Err(e);
    }
    found.sort_by(|a, b| a.serial.cmp(&b.serial));
    Ok(Scan {
        partial_error: error.map(|e| e.to_string()),
        boards: found,
        diagnostics,
    })
}

// Linearize cancellation and errors once. Every waiter observes the same
// cause, and the one thread doing cleanup uses it to select CLOSE or ABORT.
enum EndReason {
    Closed,
    Fault(pipeline::Fault),
}
impl EndReason {
    fn error(&self) -> io::Error {
        match self {
            Self::Closed => io::Error::new(io::ErrorKind::ConnectionReset, "无线会话已关闭"),
            Self::Fault(fault) => fault.error(),
        }
    }
    fn command(&self) -> u8 {
        match self {
            Self::Closed => 0x33,
            Self::Fault(_) => 0x38,
        }
    }
}
struct Lease {
    dev: Box<dyn Usb>,
    token: [u8; 32],
    control: Mutex<()>,
    end: OnceLock<EndReason>,
    release: Once,
    timeout_ms: u32,
}
impl Lease {
    fn command(&self, op: u8, value: u16) -> io::Result<()> {
        let mut token = self.token;
        self.dev.control_exact(op, value, &mut token)
    }
    // Publish errors before unlocking EP0, including foreground setup.
    fn controlled<T>(&self, operation: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let _guard = self.control.lock().unwrap();
        self.check()?;
        let value = operation().map_err(|err| self.map_err(err))?;
        self.check()?;
        Ok(value)
    }
    fn state(&self, renew: bool) -> io::Result<u8> {
        self.controlled(|| self.read_state(renew))
    }
    fn read_state(&self, renew: bool) -> io::Result<u8> {
        let mut status = [0; 34];
        self.dev.control_exact(0x37, 0, &mut status)?;
        // Stop may be waiting for this same guard. Never renew after a
        // cancelled state query, even if it returned the previous ACTIVE.
        self.check()?;
        check_state(status[32], status[33], status[..32] == self.token)?;
        if renew {
            self.command(0x32, 0)?;
        }
        Ok(status[32])
    }
    fn stop(&self) {
        let reason = self.end.get_or_init(|| EndReason::Closed);
        // Publishing the outcome wakes I/O. All exit paths must also wait
        // until the unique CLOSE/ABORT transfer has returned.
        self.release.call_once(|| {
            self.dev.abort();
            let _guard = self.control.lock().unwrap();
            let _ = self.command(reason.command(), 0);
        });
    }
    fn check(&self) -> io::Result<()> {
        match self.end.get() {
            None => Ok(()),
            Some(reason) => Err(reason.error()),
        }
    }
    fn map_err(&self, err: io::Error) -> io::Error {
        self.end
            .get_or_init(|| EndReason::Fault(pipeline::Fault::capture(&err)))
            .error()
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.stop();
        let info = self.dev.summary();
        if !info.is_empty() {
            eprintln!("{info}");
        }
    }
}

pub struct Link {
    lease: Arc<Lease>,
    block: Option<ReadBlock>,
    start: usize,
    end: usize,
}
pub type Key = Zeroizing<[u8; 32]>;

pub fn valid_serial(serial: &str) -> bool {
    serial.len() == 12 && serial.bytes().all(|v| v.is_ascii_hexdigit())
}

impl Link {
    pub fn open(
        serial: &str,
        secs: u8,
        server: bool,
        check: impl Fn() -> io::Result<()>,
    ) -> io::Result<(Self, Key)> {
        let target = serial.to_ascii_uppercase();
        let mut error = io::Error::new(
            io::ErrorKind::NotFound,
            "未找到选中的无线板卡，请检查 USB 连接",
        );
        check()?;
        let mut candidates = devices(Some(&target), false, &check)?;
        loop {
            check()?;
            let Some(item) = candidates.next() else { break };
            match item {
                Ok((board, dev)) if board.serial == target => {
                    return Self::claim(Box::new(dev), board, secs, server, &check);
                }
                Ok(_) => {}
                // Linux has already filtered by the sysfs serial. Surface an
                // authorization failure instead of relaunching the listener.
                #[cfg(target_os = "linux")]
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Err(e),
                // Enumeration errors have no verified serial. Do not turn
                // another board's bad descriptor into a fatal target error.
                Err(e) => error = io::Error::new(io::ErrorKind::WouldBlock, e),
            }
        }
        Err(error)
    }

    fn claim(
        dev: Box<dyn Usb>,
        board: Board,
        secs: u8,
        server: bool,
        check: impl Fn() -> io::Result<()>,
    ) -> io::Result<(Self, Key)> {
        if !board.up || board.busy {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "等待无线链路就绪或上次会话释放",
            ));
        }
        let mut token = [0u8; 32];
        token[..16].copy_from_slice(&board.generation);
        rand::rngs::OsRng.fill_bytes(&mut token[16..]);
        // A stop during enumeration must leave this generation untouched.
        check()?;
        let lease = Arc::new(Lease {
            dev,
            token,
            control: Mutex::new(()),
            end: OnceLock::new(),
            release: Once::new(),
            timeout_ms: u32::from(secs) * 1000,
        });
        lease.controlled(|| lease.command(0x31, if server { 2 } else { 1 }))?;
        check()?;
        let mut reply = Zeroizing::new([0; 64]);
        lease.controlled(|| lease.dev.control_exact(0x36, 0, &mut *reply))?;
        check()?;
        if reply[..32] != token {
            return Err(lease.map_err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "无线链路已变化",
            )));
        }
        let mut key = Zeroizing::new([0; 32]);
        key.copy_from_slice(&reply[32..]);
        let weak = Arc::downgrade(&lease);
        thread::spawn(move || {
            loop {
                thread::sleep(Duration::from_millis(750));
                let Some(lease) = weak.upgrade() else { break };
                if lease.end.get().is_some() {
                    break;
                }
                if lease.state(true).is_err() {
                    lease.stop();
                    break;
                }
            }
        });
        Ok((Self::new(lease), key))
    }
    fn new(lease: Arc<Lease>) -> Self {
        Self {
            lease,
            block: None,
            start: 0,
            end: 0,
        }
    }
    // Only one reader. Duplicates are used for writing and cancellation.
    pub fn duplicate(&self) -> Self {
        Self::new(self.lease.clone())
    }
    pub fn stop(&self) {
        self.lease.stop()
    }

    pub fn synchronize(&mut self) -> io::Result<()> {
        let mut marker = [0; 36];
        marker[..4].copy_from_slice(b"S3TX");
        marker[4..].copy_from_slice(&self.lease.token);
        self.write_all(&marker)?;
        marker[..4].copy_from_slice(b"S3RX");
        read_sync_marker(self, &marker).map_err(|e| self.lease.map_err(e))?;
        self.lease.controlled(|| self.lease.command(0x35, 0))
    }
    pub fn wait_ready(&self) -> io::Result<()> {
        while self.lease.state(false)? != 5 {
            thread::sleep(Duration::from_millis(40));
        }
        Ok(())
    }
}

// FIFO clear cannot retract an IN transfer already queued by the device.
pub(crate) fn read_sync_marker<const N: usize>(
    stream: &mut impl Read,
    marker: &[u8; N],
) -> io::Result<()> {
    let mut window = [0; N];
    stream.read_exact(&mut window)?;
    // The budget counts discarded bytes, excluding the marker itself.
    let mut remaining = 8192;
    while &window != marker {
        if remaining == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "无线同步失败"));
        }
        remaining -= 1;
        window.rotate_left(1);
        stream.read_exact(&mut window[N - 1..])?;
    }
    Ok(())
}
impl Read for Link {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.start == self.end {
            self.lease.check()?;
            let block = self.block.get_or_insert_with(|| Box::new([0; READ_SIZE]));
            let n = self
                .lease
                .dev
                .read_block(block)
                .map_err(|e| self.lease.map_err(e))?;
            if n > READ_SIZE {
                return Err(self.lease.map_err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "USB 读取长度异常",
                )));
            }
            self.start = 0;
            self.end = n;
        }
        self.lease.check()?;
        let n = out.len().min(self.end - self.start);
        out[..n].copy_from_slice(&self.block.as_ref().unwrap()[self.start..self.start + n]);
        self.start += n;
        Ok(n)
    }
}
impl Write for Link {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.lease.check()?;
        let n = self
            .lease
            .dev
            .write(&data[..data.len().min(8192)], self.lease.timeout_ms)
            .map_err(|e| self.lease.map_err(e))?;
        if n > data.len().min(8192) {
            return Err(self.lease.map_err(io::Error::new(
                io::ErrorKind::InvalidData,
                "USB 写入长度异常",
            )));
        }
        if n == 0 && !data.is_empty() {
            return Err(self.lease.map_err(io::Error::new(
                io::ErrorKind::WriteZero,
                "USB 写入返回零字节",
            )));
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.lease.check()
    }
}

struct PipeInner {
    dev: Box<dyn Usb>,
    control: Mutex<()>,
    fault: OnceLock<pipeline::Fault>,
}

pub struct Pipe {
    inner: Arc<PipeInner>,
    timeout_ms: u32,
    block: Option<ReadBlock>,
    start: usize,
    end: usize,
}

impl Pipe {
    fn new(dev: Box<dyn Usb>) -> Self {
        Self::from_inner(
            Arc::new(PipeInner {
                dev,
                control: Mutex::new(()),
                fault: OnceLock::new(),
            }),
            15_000,
        )
    }

    fn from_inner(inner: Arc<PipeInner>, timeout_ms: u32) -> Self {
        Self {
            inner,
            timeout_ms,
            block: None,
            start: 0,
            end: 0,
        }
    }

    pub fn open(serial: &str, check: impl Fn() -> io::Result<()>) -> io::Result<Self> {
        let target = serial.to_ascii_uppercase();
        if !valid_serial(&target) {
            return Err(io::Error::other("无线板卡序列号无效"));
        }
        let mut error = io::Error::new(
            io::ErrorKind::NotFound,
            "未找到选中的无线板卡，请检查 USB 连接",
        );
        check()?;
        for item in devices(Some(&target), false, &check)? {
            check()?;
            match item {
                Ok((board, dev)) if board.serial == target => {
                    if board.busy {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "板卡正在使用配对链路",
                        ));
                    }
                    return Ok(Self::new(Box::new(dev)));
                }
                Ok(_) => {}
                #[cfg(target_os = "linux")]
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Err(e),
                Err(e) => error = io::Error::new(io::ErrorKind::WouldBlock, e),
            }
        }
        Err(error)
    }

    pub fn with_timeout(mut self, secs: u8) -> Self {
        self.timeout_ms = u32::from(secs) * 1000;
        self
    }

    pub fn duplicate(&self) -> Self {
        Self::from_inner(self.inner.clone(), self.timeout_ms)
    }

    // EP0 remains usable while a bulk IN request waits indefinitely. Keep no
    // strong reference between checks so closing the last pipe frees the USB handle.
    pub fn monitor(&self, check: fn(&Pipe) -> io::Result<()>) -> io::Result<()> {
        let weak = Arc::downgrade(&self.inner);
        let timeout = self.timeout_ms;
        thread::Builder::new()
            .name("public-status".into())
            .spawn(move || {
                loop {
                    thread::sleep(Duration::from_millis(300));
                    let Some(inner) = weak.upgrade() else { break };
                    let pipe = Self::from_inner(inner, timeout);
                    if pipe.stopped().is_err() {
                        break;
                    }
                    if let Err(err) = check(&pipe) {
                        pipe.interrupt(err);
                        break;
                    }
                }
            })?;
        Ok(())
    }

    fn interrupt(&self, error: io::Error) {
        if self
            .inner
            .fault
            .set(pipeline::Fault::capture(&error))
            .is_ok()
        {
            self.inner.dev.abort();
        }
    }

    pub fn stop(&self) {
        self.interrupt(io::ErrorKind::ConnectionAborted.into());
    }

    pub fn control(&self, request: u8, value: u16, data: &mut [u8]) -> io::Result<()> {
        let _guard = self.inner.control.lock().unwrap();
        self.stopped()?;
        self.inner
            .dev
            .control_exact(request, value, data)
            .map_err(|e| io::Error::other(format!("板卡拒绝了该操作：{e}")))
    }

    fn stopped(&self) -> io::Result<()> {
        match self.inner.fault.get() {
            Some(fault) => Err(fault.error()),
            None => Ok(()),
        }
    }
}

impl Read for Pipe {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.start == self.end {
            self.stopped()?;
            let block = self.block.get_or_insert_with(|| Box::new([0; READ_SIZE]));
            let result = self.inner.dev.read_block(block);
            self.stopped()?;
            let n = result?;
            if n > READ_SIZE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "USB 读取长度异常",
                ));
            }
            self.start = 0;
            self.end = n;
        }
        self.stopped()?;
        let n = out.len().min(self.end - self.start);
        out[..n].copy_from_slice(&self.block.as_ref().unwrap()[self.start..self.start + n]);
        self.start += n;
        Ok(n)
    }
}

impl Write for Pipe {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.stopped()?;
        let result = self
            .inner
            .dev
            .write(&data[..data.len().min(8192)], self.timeout_ms);
        self.stopped()?;
        let n = result?;
        if n == 0 && !data.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "USB 写入返回零字节",
            ));
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stopped()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    };

    #[test]
    fn public_disconnect_interrupts_blocked_usb_io_with_the_board_error() {
        struct Waiting {
            ready: AtomicBool,
            interrupted: Sender<()>,
            wait: Mutex<Receiver<()>>,
        }
        impl Waiting {
            fn block(&self) -> io::Result<usize> {
                self.ready.store(true, Ordering::Release);
                self.wait
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .expect("monitor did not abort USB");
                Err(pipeline::cancelled())
            }
        }
        impl Usb for Waiting {
            fn control(&self, op: u8, _: u16, out: &mut [u8]) -> io::Result<usize> {
                assert_eq!((op, out.len()), (0x40, 64));
                out[45] = 2;
                out[44] = 1;
                if self.ready.load(Ordering::Acquire) {
                    out[0] = 5;
                    out[40] = 2;
                } else {
                    out[0] = 4;
                    out[42] = 1;
                }
                Ok(64)
            }
            fn read_block(&self, _: &mut ReadBlock) -> io::Result<usize> {
                self.block()
            }
            fn write(&self, _: &[u8], timeout_ms: u32) -> io::Result<usize> {
                assert_eq!(timeout_ms, 7000);
                self.block()
            }
            fn abort(&self) {
                self.interrupted.send(()).unwrap();
            }
        }
        for writing in [false, true] {
            let (interrupted, wait) = mpsc::channel();
            let pipe = Pipe::new(Box::new(Waiting {
                ready: AtomicBool::new(false),
                interrupted,
                wait: Mutex::new(wait),
            }))
            .with_timeout(7);
            crate::public::ensure_streaming(&pipe).unwrap();
            pipe.monitor(crate::public::ensure_streaming).unwrap();
            let mut io = pipe.duplicate();
            let err = if writing {
                io.write(b"data")
            } else {
                io.read(&mut [0])
            }
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
            assert_eq!(err.to_string(), crate::public::fail_text(2));
            pipe.stop();
            assert_eq!(io.flush().unwrap_err().to_string(), err.to_string());
        }
    }

    struct Mock {
        token: Mutex<[u8; 32]>,
        incoming: Mutex<Receiver<Vec<u8>>>,
        loopback: Option<Sender<Vec<u8>>>,
        outgoing: Sender<Vec<u8>>,
        key: u8,
        delay: Duration,
        up: Arc<AtomicBool>,
    }
    impl Usb for Mock {
        fn control(&self, request: u8, owner: u16, data: &mut [u8]) -> io::Result<usize> {
            match request {
                0x30 => {
                    data[..4].copy_from_slice(&[3, 1, self.up.load(Ordering::Acquire) as u8, 0]);
                    data[4..10].copy_from_slice(&[0, 1, 2, 3, 4, 255]);
                    data[10..].fill(7);
                }
                0x31 => {
                    assert!(matches!(owner, 1 | 2));
                    assert_eq!(&data[..16], &[7; 16]);
                    assert_eq!(direction(request), 0x41);
                    self.token.lock().unwrap().copy_from_slice(data);
                }
                0x36 => {
                    data[..32].copy_from_slice(&*self.token.lock().unwrap());
                    data[32..].fill(self.key);
                }
                0x37 => {
                    data[..32].copy_from_slice(&*self.token.lock().unwrap());
                    data[32] = if self.up.load(Ordering::Acquire) {
                        5
                    } else {
                        0
                    };
                }
                0x32 | 0x35 => {
                    assert_eq!(data, &*self.token.lock().unwrap());
                    assert_eq!(direction(request), 0x41);
                }
                0x33 | 0x38 => {
                    self.up.store(false, Ordering::Release);
                }
                _ => panic!(),
            }
            Ok(data.len())
        }
        fn read_block(&self, out: &mut ReadBlock) -> io::Result<usize> {
            let data = match self
                .incoming
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_millis(20))
            {
                Ok(data) => data,
                Err(mpsc::RecvTimeoutError::Timeout) => return Ok(0),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::ErrorKind::ConnectionReset.into());
                }
            };
            out[..data.len()].copy_from_slice(&data);
            Ok(data.len())
        }
        fn write(&self, data: &[u8], timeout_ms: u32) -> io::Result<usize> {
            assert_eq!(timeout_ms, 3000);
            if data.len() == 36 && data.starts_with(b"S3TX") {
                assert_eq!(&data[4..], &*self.token.lock().unwrap());
                let local = self.loopback.as_ref().unwrap();
                local.send(b"S3R".to_vec()).unwrap();
                local.send([b"X".as_slice(), &data[4..]].concat()).unwrap();
                return Ok(36);
            }
            if data.len() > 1024 && !self.delay.is_zero() {
                thread::sleep(self.delay);
            }
            let n = data.len().min(59);
            self.outgoing
                .send(data[..n].to_vec())
                .map_err(io::Error::other)?;
            Ok(n)
        }
    }
    #[test]
    fn stopping_after_status_skips_claim_and_stopping_after_claim_releases() {
        struct Probe(Arc<Mutex<Vec<u8>>>);
        impl Usb for Probe {
            fn control(&self, op: u8, _: u16, data: &mut [u8]) -> io::Result<usize> {
                self.0.lock().unwrap().push(op);
                if op == 0x30 {
                    data[..4].copy_from_slice(&[3, 1, 1, 0]);
                    data[4..].fill(7);
                }
                Ok(data.len())
            }
            fn read_block(&self, _: &mut ReadBlock) -> io::Result<usize> {
                unreachable!()
            }
            fn write(&self, _: &[u8], _: u32) -> io::Result<usize> {
                unreachable!()
            }
        }
        for (stop, expected) in [(0x30, vec![0x30]), (0x31, vec![0x30, 0x31, 0x33])] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let dev = Probe(calls.clone());
            let board = Board::status(&dev).unwrap();
            let result = Link::claim(Box::new(dev), board, 3, true, || {
                if calls.lock().unwrap().contains(&stop) {
                    return Err(io::ErrorKind::ConnectionAborted.into());
                }
                Ok(())
            });
            assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::ConnectionAborted));
            assert_eq!(*calls.lock().unwrap(), expected);
        }
    }

    pub fn pair(other_key: u8) -> [(Link, Key); 2] {
        delayed_pair(other_key, Duration::ZERO)
    }
    pub fn delayed_pair(other_key: u8, delay: Duration) -> [(Link, Key); 2] {
        let (a_tx, a_rx) = mpsc::channel();
        let (b_tx, b_rx) = mpsc::channel();
        let up = Arc::new(AtomicBool::new(true));
        // Bytes left in the hardware endpoint from a previous generation, then a ZLP.
        for tx in [&a_tx, &b_tx] {
            tx.send(vec![0xaa; 1024]).unwrap();
            tx.send(vec![]).unwrap();
        }
        [
            (a_tx.clone(), b_rx, b_tx.clone(), 42, false),
            (b_tx, a_rx, a_tx, other_key, true),
        ]
        .map(|(outgoing, incoming, local, key, server)| {
            let dev = Mock {
                token: Mutex::default(),
                incoming: Mutex::new(incoming),
                loopback: Some(local),
                outgoing,
                key,
                delay,
                up: up.clone(),
            };
            let board = Board::status(&dev).unwrap();
            assert_eq!(board.serial, "0001020304FF");
            let (mut link, key) = Link::claim(Box::new(dev), board, 3, server, || Ok(())).unwrap();
            link.synchronize().unwrap();
            link.wait_ready().unwrap();
            (link, key)
        })
    }
    fn scripted_input(chunks: Vec<Vec<u8>>) -> Link {
        let (tx, incoming) = mpsc::channel();
        let (outgoing, _) = mpsc::channel();
        for chunk in chunks {
            tx.send(chunk).unwrap();
        }
        let dev = Mock {
            token: Mutex::default(),
            incoming: Mutex::new(incoming),
            outgoing,
            loopback: None,
            key: 42,
            delay: Duration::ZERO,
            up: Arc::new(AtomicBool::new(true)),
        };
        Link::new(Arc::new(Lease {
            dev: Box::new(dev),
            token: [7; 32],
            control: Mutex::default(),
            end: OnceLock::new(),
            release: Once::new(),
            timeout_ms: 3000,
        }))
    }

    #[test]
    fn bulk_read_preserves_boundaries_and_zlps() {
        let data: Vec<_> = (0..1_048_593).map(|n| (n % 251) as u8).collect();
        for size in [64, 1024, READ_SIZE] {
            let mut chunks = vec![vec![], vec![3], vec![4; 63], vec![5; 64], vec![]];
            chunks.extend(data.chunks(size).map(Vec::from));
            let mut link = scripted_input(chunks);
            assert_eq!(link.read(&mut []).unwrap(), 0);
            let mut first = [0; 128];
            link.read_exact(&mut first).unwrap();
            assert_eq!(first[0], 3);
            assert_eq!(first[1..64], [4; 63]);
            assert_eq!(first[64..], [5; 64]);
            let mut received = vec![0; data.len()];
            for chunk in received.chunks_mut(4095) {
                link.read_exact(chunk).unwrap();
            }
            assert_eq!(received, data);
        }
    }

    #[test]
    fn sync_checks_last_offset_without_reading_past_it() {
        let marker = [7; 36];
        for prefix in [0, 2048, 8192, 8193] {
            let mut bytes = vec![0; prefix];
            bytes.extend_from_slice(&marker);
            bytes.push(42);
            let mut link = scripted_input(bytes.chunks(READ_SIZE).map(Vec::from).collect());
            let result = read_sync_marker(&mut link, &marker);
            let mut tail = Vec::new();
            if prefix <= 8192 {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
                tail.push(7);
            }
            tail.push(42);
            let mut received = vec![0; tail.len()];
            link.read_exact(&mut received).unwrap();
            assert_eq!(received, tail);
        }
        let mut link = scripted_input(vec![vec![0; 4096], vec![0; 4096], vec![0; 36]]);
        assert_eq!(
            read_sync_marker(&mut link, &marker).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn greeting_across_blocks_keeps_tail_until_cancelled() {
        let mut first = vec![0; READ_SIZE - 8];
        first.extend_from_slice(&[7; 8]);
        let mut second = vec![7; 28];
        second.resize(READ_SIZE, 42);
        let mut link = scripted_input(vec![first, vec![], second]);
        read_sync_marker(&mut link, &[7; 36]).unwrap();
        let mut buf = [0; 1025];
        link.read_exact(&mut buf).unwrap();
        assert_eq!(buf, [42; 1025]);
        link.stop();
        assert_eq!(
            link.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::ConnectionReset
        );
    }

    #[test]
    fn closing_either_end_interrupts_idle_reader() {
        let [(client, _), (mut server, _)] = pair(42);
        client.stop();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(server.read_exact(&mut [0; 64]).unwrap_err().kind());
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            io::ErrorKind::ConnectionAborted
        );
    }
    #[test]
    fn only_online_bridges_can_be_busy() {
        struct Status(u8, u8);
        impl Usb for Status {
            fn control(&self, op: u8, _: u16, data: &mut [u8]) -> io::Result<usize> {
                assert_eq!(op, 0x30);
                data[..4].copy_from_slice(&[3, 1, self.0, self.1]);
                Ok(data.len())
            }
            fn read_block(&self, _: &mut ReadBlock) -> io::Result<usize> {
                unreachable!()
            }
            fn write(&self, _: &[u8], _: u32) -> io::Result<usize> {
                unreachable!()
            }
        }
        for up in [0, 1, 2, 255] {
            for busy in [0, 1, 2, 255] {
                assert_eq!(
                    Board::status(&Status(up, busy)).is_ok(),
                    matches!((up, busy), (0, 0) | (1, 0) | (1, 1))
                );
            }
        }
    }

    #[test]
    fn probe_preserves_errors_and_interruption_is_not_retried_forever() {
        struct Broken(io::ErrorKind);
        impl Usb for Broken {
            fn control(&self, _: u8, _: u16, _: &mut [u8]) -> io::Result<usize> {
                Err(self.0.into())
            }
            fn read_block(&self, _: &mut ReadBlock) -> io::Result<usize> {
                unreachable!()
            }
            fn write(&self, _: &[u8], _: u32) -> io::Result<usize> {
                unreachable!()
            }
        }
        for kind in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::PermissionDenied,
        ] {
            assert_eq!(Board::status(&Broken(kind)).unwrap_err().kind(), kind);
        }
        let mut link = scripted_input(vec![]);
        let fault = link.lease.map_err(io::ErrorKind::Interrupted.into());
        assert_eq!(fault.kind(), io::ErrorKind::ConnectionAborted);
        link.stop();
        assert_eq!(link.lease.end.get().unwrap().command(), 0x38);
        assert_eq!(
            link.read_exact(&mut [0; 1]).unwrap_err().kind(),
            fault.kind()
        );
        assert_eq!(link.write_all(&[0]).unwrap_err().kind(), fault.kind());
    }

    #[test]
    fn foreground_stop_waits_for_background_release() {
        struct Held(Sender<u8>, Mutex<Receiver<()>>);
        impl Usb for Held {
            fn control(&self, op: u8, _: u16, data: &mut [u8]) -> io::Result<usize> {
                self.0.send(op).unwrap();
                self.1
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap();
                Ok(data.len())
            }
            fn read_block(&self, _: &mut ReadBlock) -> io::Result<usize> {
                unreachable!()
            }
            fn write(&self, _: &[u8], _: u32) -> io::Result<usize> {
                unreachable!()
            }
        }
        let (entered, requests) = mpsc::channel();
        let (resume, held) = mpsc::channel();
        let lease = Arc::new(Lease {
            dev: Box::new(Held(entered, Mutex::new(held))),
            token: [0; 32],
            control: Mutex::default(),
            end: OnceLock::new(),
            release: Once::new(),
            timeout_ms: 3000,
        });
        let background = lease.clone();
        let heartbeat = thread::spawn(move || {
            let _ = background.map_err(io::ErrorKind::TimedOut.into());
            background.stop();
        });
        assert_eq!(requests.recv_timeout(Duration::from_secs(2)).unwrap(), 0x38);
        assert_eq!(lease.check().unwrap_err().kind(), io::ErrorKind::TimedOut);
        let (done, waiting) = mpsc::channel();
        let foreground = thread::spawn(move || {
            lease.stop();
            done.send(()).unwrap();
        });
        let early = waiting.recv_timeout(Duration::from_millis(80));
        resume.send(()).unwrap();
        heartbeat.join().unwrap();
        foreground.join().unwrap();
        assert_eq!(early, Err(mpsc::RecvTimeoutError::Timeout));
        waiting.try_recv().unwrap();
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn lease_stop_during_state_skips_keep_and_releases_once() {
        struct Blocking {
            log: Arc<Mutex<Vec<u8>>>,
            started: Sender<()>,
            release: Mutex<Receiver<()>>,
            resume: Sender<()>,
        }
        impl Usb for Blocking {
            fn control(&self, op: u8, _: u16, data: &mut [u8]) -> io::Result<usize> {
                self.log.lock().unwrap().push(op);
                if op == 0x37 {
                    self.started.send(()).unwrap();
                    self.release
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(2))
                        .unwrap();
                    data[32] = 5;
                }
                Ok(data.len())
            }
            fn abort(&self) {
                self.resume.send(()).unwrap();
            }
            fn read_block(&self, _: &mut ReadBlock) -> io::Result<usize> {
                unreachable!()
            }
            fn write(&self, _: &[u8], _: u32) -> io::Result<usize> {
                unreachable!()
            }
        }
        let (started, wait) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        let log = Arc::new(Mutex::new(Vec::new()));
        let lease = Arc::new(Lease {
            dev: Box::new(Blocking {
                log: log.clone(),
                started,
                resume,
                release: Mutex::new(release),
            }),
            token: [0; 32],
            control: Mutex::default(),
            end: OnceLock::new(),
            release: Once::new(),
            timeout_ms: 3000,
        });
        let check = lease.clone();
        let job = thread::spawn(move || check.state(true));
        wait.recv_timeout(Duration::from_secs(2)).unwrap();
        lease.stop();
        lease.stop();
        assert_eq!(
            job.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::ConnectionReset
        );
        assert_eq!(*log.lock().unwrap(), [0x37, 0x33]);
    }

    #[test]
    fn failed_foreground_controls_abort_and_keep_first_cause() {
        struct Probe(u8, Arc<Mutex<Vec<u8>>>);
        impl Usb for Probe {
            fn control(&self, op: u8, _: u16, data: &mut [u8]) -> io::Result<usize> {
                self.1.lock().unwrap().push(op);
                Ok(data.len() - usize::from(op == self.0))
            }
            fn read_block(&self, _: &mut ReadBlock) -> io::Result<usize> {
                unreachable!()
            }
            fn write(&self, _: &[u8], _: u32) -> io::Result<usize> {
                unreachable!()
            }
        }
        for op in [0x31, 0x36, 0x35, 0x37] {
            let log = Arc::new(Mutex::new(Vec::new()));
            let dev = Box::new(Probe(op, log.clone()));
            let err = if matches!(op, 0x31 | 0x36) {
                let board = Board {
                    serial: "001122334455".into(),
                    ap: true,
                    up: true,
                    busy: false,
                    generation: [7; 16],
                };
                Link::claim(dev, board, 3, true, || Ok(())).err().unwrap()
            } else {
                let lease = Arc::new(Lease {
                    dev,
                    token: [0; 32],
                    control: Mutex::default(),
                    end: OnceLock::new(),
                    release: Once::new(),
                    timeout_ms: 3000,
                });
                let link = Link::new(lease);
                let duplicate = link.duplicate();
                let err = if op == 0x37 {
                    link.wait_ready().unwrap_err()
                } else {
                    link.lease
                        .controlled(|| link.lease.command(op, 0))
                        .unwrap_err()
                };
                link.stop();
                assert_eq!(duplicate.lease.check().unwrap_err().kind(), err.kind());
                err
            };
            assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
            let calls = log.lock().unwrap();
            assert!(calls.ends_with(&[op, 0x38]));
            assert!(!calls.contains(&0x33));
        }
    }

    #[test]
    fn partial_controls_are_transport_faults() {
        struct Short;
        impl Usb for Short {
            fn control(&self, _: u8, _: u16, data: &mut [u8]) -> io::Result<usize> {
                Ok(data.len() - 1)
            }
            fn read_block(&self, _: &mut ReadBlock) -> io::Result<usize> {
                unreachable!()
            }
            fn write(&self, _: &[u8], _: u32) -> io::Result<usize> {
                unreachable!()
            }
        }
        for (op, n) in [
            (0x30, 26),
            (0x34, 64),
            (0x31, 32),
            (0x32, 32),
            (0x35, 32),
            (0x36, 64),
            (0x37, 34),
        ] {
            let err = Short.control_exact(op, 0, &mut vec![0; n]).unwrap_err();
            let end = crate::lifecycle::End::from_io(&err);
            assert_eq!(end, crate::lifecycle::End::Transport);
            #[cfg(feature = "gui")]
            {
                let mut state = crate::lifecycle::SessionSupervisor::default();
                let id = state.start(true);
                assert!(state.finish(id, end).is_some());
            }
        }
    }

    #[test]
    fn aborted_os_errors_map_to_connection_reset() {
        struct AbortingUsb {
            aborted: AtomicBool,
        }
        impl Usb for AbortingUsb {
            fn control(&self, _: u8, _: u16, data: &mut [u8]) -> io::Result<usize> {
                data.fill(1);
                Ok(data.len())
            }
            fn read_block(&self, _: &mut ReadBlock) -> io::Result<usize> {
                self.aborted.store(true, Ordering::Release);
                Err(io::Error::from_raw_os_error(995))
            }
            fn write(&self, _: &[u8], _: u32) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(995))
            }
            fn abort(&self) {
                self.aborted.store(true, Ordering::Release);
            }
        }
        let lease = Arc::new(Lease {
            dev: Box::new(AbortingUsb {
                aborted: AtomicBool::new(false),
            }),
            token: [0; 32],
            control: Mutex::default(),
            end: OnceLock::new(),
            release: Once::new(),
            timeout_ms: 3000,
        });
        let mut link = Link::new(lease.clone());
        assert_eq!(
            lease.dev.write(b"x", 3000).unwrap_err().raw_os_error(),
            Some(995)
        );
        // After stop(), both read and write normalize ERROR_OPERATION_ABORTED to ConnectionReset.
        lease.stop();
        assert_eq!(lease.end.get().unwrap().command(), 0x33);
        assert_eq!(
            lease.map_err(io::Error::from_raw_os_error(995)).kind(),
            io::ErrorKind::ConnectionReset
        );
        assert_eq!(
            link.read(&mut [0; 16]).unwrap_err().kind(),
            io::ErrorKind::ConnectionReset
        );
        assert_eq!(
            link.write(b"x").unwrap_err().kind(),
            io::ErrorKind::ConnectionReset
        );
    }
    #[test]
    fn state_reports_specific_causes_without_reusing_a_previous_failure() {
        for (code, label) in [
            (3, "心跳"),
            (5, "TCP 结束"),
            (6, "角色冲突"),
            (7, "挂起或端点提交失败"),
            (8, "排空"),
            (9, "USB IN"),
            (10, "TCP 写入"),
            (11, "套接字错误"),
        ] {
            for (phase, owner) in [(6, true), (0, false)] {
                let err = check_state(phase, code, owner).unwrap_err();
                assert!(err.to_string().contains(&format!("原因 {code}（")));
                assert!(err.to_string().contains(label));
                assert_eq!(
                    err.kind() == io::ErrorKind::TimedOut,
                    matches!(code, 3 | 8..=10)
                );
            }
            check_state(5, code, true).unwrap();
        }
        let changed = check_state(1, 6, false).unwrap_err();
        assert_eq!(changed.kind(), io::ErrorKind::ConnectionAborted);
        assert!(changed.to_string().contains("最近结束原因 6"));
        assert_eq!(
            check_state(5, 255, true).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            check_state(8, 0, true).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(feature = "gui")]
    #[test]
    fn maintenance_binds_to_serial_and_uses_out_only() {
        for (action, op, tag) in [
            (Maintenance::Reboot, 0x3b, b"RB"),
            (Maintenance::Bootloader, 0x3c, b"DL"),
        ] {
            assert_eq!(direction(op), 0x41);
            let (code, data) = action.packet("00112233AAFF").unwrap();
            assert_eq!(op, code);
            assert_eq!(data[..6], [0, 17, 34, 51, 170, 255]);
            assert_eq!(&data[6..], tag);
            assert!(action.packet("00112233AAFG").is_err());
            assert!(action.packet("00112233").is_err());
        }
    }

    #[test]
    fn fault_snapshot_is_strict_and_separate_from_live_status() {
        let mut f = [0_u8; 64];
        assert!(fault_summary(&f).is_err());
        f[..4].copy_from_slice(b"UF03");
        assert_eq!(fault_summary(&f).unwrap(), "无故障快照");
        f[60] = 1;
        f[8] = 12;
        assert!(fault_summary(&f).unwrap().contains("任务看门狗"));
        f[12] = 1;
        assert!(fault_summary(&f).is_err());
        f[12] = 0;
        f[8] = 0;
        f[60] = 4;
        assert!(fault_summary(&f).unwrap().contains("读取失败"));
        for (i, v) in [
            7u32, 3, 99, 55, 50, 4950, 11, 987, 654, 262144, 123, 700000, 82000, 1, 1,
        ]
        .iter()
        .enumerate()
        {
            f[4 * i + 4..4 * i + 8].copy_from_slice(&v.to_le_bytes());
        }
        let msg = fault_summary(&f).unwrap();
        for part in [
            "#7",
            "已存入 ROM",
            "心跳过期",
            "0x37/0x32",
            "4950 ms",
            "987/654 B",
            "262144/123 B",
            "82000 B",
        ] {
            assert!(msg.contains(part), "{msg}");
        }
        for (i, v) in [
            (2, 5u32),
            (4, 256),
            (5, 256),
            (10, 262145),
            (11, 262145),
            (14, 2),
            (15, 5),
            (15, 0),
        ] {
            let mut bad = f;
            bad[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
            assert!(fault_summary(&bad).is_err());
        }
    }

    struct StatusProbe {
        status: [u8; 4],
        diag: Option<[u8; 64]>,
    }

    impl Usb for StatusProbe {
        fn control(&self, op: u8, _: u16, data: &mut [u8]) -> io::Result<usize> {
            match op {
                0x30 => data[..4].copy_from_slice(&self.status),
                0x34 => data.copy_from_slice(self.diag.as_ref().expect("unexpected DIAG")),
                0x3a => data[..4].copy_from_slice(b"UF03"),
                _ => panic!("unexpected request {op:#x}"),
            }
            Ok(data.len())
        }
        fn read_block(&self, _: &mut ReadBlock) -> io::Result<usize> {
            unreachable!()
        }
        fn write(&self, _: &[u8], _: u32) -> io::Result<usize> {
            unreachable!()
        }
    }

    #[test]
    fn status_still_requires_v3_and_valid_flags() {
        for status in [[4, 1, 1, 0], [3, 2, 1, 0], [3, 1, 2, 0], [3, 1, 0, 1]] {
            let dev = StatusProbe { status, diag: None };
            assert_eq!(
                Board::status(&dev).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn firmware_label_is_display_only_and_counters_are_little_endian() {
        for (version, label) in [
            (&b"12.34.56-rc1"[..], "12.34.56-rc1"),
            (b"dev\0ignored", "dev"),
            (b"0123456789abcdef", "0123456789abcdef"),
            (b"", "未知"),
            (b"x\n\xff", "x??"),
        ] {
            let mut data = [0; 64];
            data[..version.len()].copy_from_slice(version);
            data[16..20].copy_from_slice(&257u32.to_le_bytes());
            data[20] = 3;
            data[24] = 9;
            data[28] = 4;
            let dev = StatusProbe {
                status: [3, 1, 1, 0],
                diag: Some(data),
            };
            let summary = diagnostic_summary(&dev).unwrap();
            assert!(summary.starts_with(&format!("固件 {label} · ")));
            assert!(summary.contains("建链 257 次，心跳过期 3 次，USB 满 9 次，TCP 等待 4 次"));
            #[cfg(feature = "gui")]
            {
                let board = Board::status(&dev).unwrap();
                let scan = scan_devices(std::iter::once(Ok((board.clone(), dev))), true).unwrap();
                assert_eq!(scan.boards, [board]);
                assert!(scan.diagnostics[0].1.contains(&summary));
            }
        }
    }

    #[cfg(feature = "gui")]
    #[test]
    fn background_scan_only_requires_status() {
        let dev = StatusProbe {
            status: [3, 1, 1, 0],
            diag: None,
        };
        let board = Board::status(&dev).unwrap();
        let scan = scan_devices(std::iter::once(Ok((board.clone(), dev))), false).unwrap();
        assert_eq!(scan.boards, [board]);
        assert!(scan.diagnostics.is_empty());
    }

    #[cfg(feature = "gui")]
    pub fn test_board() -> Board {
        Board {
            serial: "001122334455".into(),
            ap: true,
            up: true,
            busy: false,
            generation: [1; 16],
        }
    }
    #[test]
    fn valid_serial_accepts_hex_both_cases() {
        assert!(valid_serial("001122aabbff"));
        assert!(valid_serial("001122AABBFF"));
        assert!(!valid_serial("001122AABB"));
        assert!(!valid_serial("001122AABBFG"));
    }
}

#[cfg(test)]
mod access_tests {
    use super::*;
    #[test]
    fn handle_contention_only_before_session() {
        let mut attempts = 0;
        let mut open = || {
            attempts += 1;
            if attempts == 1 {
                Err(io::ErrorKind::ResourceBusy.into())
            } else {
                Ok(123)
            }
        };
        assert_eq!(
            open_for_session(&mut open, || Ok(()), Duration::from_secs(1)).unwrap(),
            123
        );
        assert_eq!(attempts, 2);
        for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::ResourceBusy] {
            let mut calls = 0;
            let result: io::Result<()> = open_for_session(
                || {
                    calls += 1;
                    Err(kind.into())
                },
                || Ok(()),
                if kind == io::ErrorKind::ResourceBusy {
                    Duration::ZERO
                } else {
                    Duration::from_secs(1)
                },
            );
            assert_eq!(result.unwrap_err().kind(), kind);
            assert_eq!(calls, 1);
        }
        let checks = std::cell::Cell::new(0);
        let res: io::Result<()> = open_for_session(
            || Err(io::ErrorKind::ResourceBusy.into()),
            || {
                checks.set(checks.get() + 1);
                if checks.get() == 1 {
                    Ok(())
                } else {
                    Err(io::ErrorKind::Interrupted.into())
                }
            },
            Duration::from_secs(1),
        );
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }
}
