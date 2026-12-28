use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read, Write},
    net::{
        Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, SocketAddrV4, SocketAddrV6, TcpListener,
        TcpStream, ToSocketAddrs,
    },
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub const FRAME_TERM_DATA: u8 = 1;
pub const FRAME_PROXY_OPEN: u8 = 2;
pub const FRAME_PROXY_OK: u8 = 3;
pub const FRAME_PROXY_ERR: u8 = 4;
pub const FRAME_PROXY_DATA: u8 = 5;
pub const FRAME_PROXY_CLOSE: u8 = 6;
pub const FRAME_PROXY_WINDOW: u8 = 7;
pub const FRAME_PROXY_EOF: u8 = 8;
pub const FRAME_END: u8 = 9;
pub const FRAME_ACK: u8 = 10;
pub const FRAME_TERM_WINDOW: u8 = 11;

pub const STATS_PREFIX: &str = "[STATS3] ";

type StreamId = u64;
const ID_BYTES: usize = size_of::<StreamId>();
const PROXY_HEADER: usize = 1 + ID_BYTES;
const MAX_STREAMS: usize = 32;
const HIGH_LIMIT: usize = 128;
const LOW_LIMIT: usize = 512;

const TERMINAL_WINDOW: usize = 32 * 1024;
const PROXY_WINDOW: usize = 256 * 1024;
const MAX_PROXY_DATA: usize = 4096;
const WINDOW_STEP: usize = 16 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
// Applies to pending work only. An idle TCP read has no deadline.
const STREAM_STALL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct Stats {
    pub wire_tx: AtomicU64,
    pub wire_rx: AtomicU64,
    pub tx_bytes: AtomicU64,
    pub rx_bytes: AtomicU64,
    pub active: AtomicUsize,
    pub total: AtomicU64,
}

impl Stats {
    pub fn snapshot(&self) -> (u64, u64, usize, u64) {
        (
            self.tx_bytes.load(Ordering::Relaxed),
            self.rx_bytes.load(Ordering::Relaxed),
            self.active.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }
}

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionStats {
    pub wire_tx: u64,
    pub wire_rx: u64,
    pub wire_tx_bps: u64,
    pub wire_rx_bps: u64,
    pub tx: u64,
    pub rx: u64,
    pub tx_bps: u64,
    pub rx_bps: u64,
    pub conns: usize,
    pub total: u64,
}

pub struct StatsReporter {
    stop: mpsc::Sender<()>,
    handle: Option<thread::JoinHandle<()>>,
}

impl StatsReporter {
    pub fn start(stats: Arc<Stats>) -> Self {
        let (stop, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut last_tx = 0u64;
            let mut last_rx = 0u64;
            let mut last_time = Instant::now();
            let mut last_wire = (0, 0);
            let mut last_conns = 0usize;
            loop {
                match rx.recv_timeout(Duration::from_millis(500)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let elapsed = last_time.elapsed().as_secs_f64();
                let (tx, rx_bytes, conns, total) = stats.snapshot();
                if elapsed >= 0.9 || conns != last_conns {
                    let tx_bps = ((tx.saturating_sub(last_tx)) as f64 / elapsed.max(0.05)) as u64;
                    let rx_bps =
                        ((rx_bytes.saturating_sub(last_rx)) as f64 / elapsed.max(0.05)) as u64;
                    let wire_tx = stats.wire_tx.load(Ordering::Relaxed);
                    let wire_rx = stats.wire_rx.load(Ordering::Relaxed);
                    let wire_tx_bps = ((wire_tx - last_wire.0) as f64 / elapsed.max(0.05)) as u64;
                    let wire_rx_bps = ((wire_rx - last_wire.1) as f64 / elapsed.max(0.05)) as u64;
                    last_wire = (wire_tx, wire_rx);
                    last_tx = tx;
                    last_rx = rx_bytes;
                    last_time = Instant::now();
                    last_conns = conns;
                    let event = SessionStats {
                        tx,
                        rx: rx_bytes,
                        tx_bps,
                        rx_bps,
                        conns,
                        total,
                        wire_tx,
                        wire_rx,
                        wire_tx_bps,
                        wire_rx_bps,
                    };
                    eprintln!("{STATS_PREFIX}{}", serde_json::to_string(&event).unwrap());
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for StatsReporter {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Lane {
    Proxy(StreamId),
    #[cfg(feature = "gui")]
    Desktop(u64),
}

struct QueueInner {
    closed: bool,
    finishing: Option<u8>,
    term_credit: usize,
    pending_credit: usize,
    high: VecDeque<Vec<u8>>,
    low: HashMap<Lane, VecDeque<Vec<u8>>>,
    order: VecDeque<Lane>,
    #[cfg(feature = "gui")]
    desktop: Option<std::sync::mpsc::SyncSender<Vec<u8>>>,
}

impl QueueInner {
    fn bulk(&mut self, lane: Lane, frame: Vec<u8>) {
        let entry = self.low.entry(lane).or_default();
        entry.push_back(frame);
        if entry.len() == 1 {
            self.order.push_back(lane);
        }
    }
    fn discard(&mut self, lane: Lane) {
        self.low.remove(&lane);
        self.order.retain(|x| *x != lane);
    }
    fn seal(&mut self, kind: u8) {
        self.finishing = Some(kind);
        self.high.clear();
        self.low.clear();
        self.order.clear();
        self.pending_credit = 0;
        self.high.push_back(vec![kind]);
    }
}

/// Terminal and control records have priority. Proxy, file and clipboard
/// chunks share the remaining bandwidth round-robin in disjoint lanes.
#[derive(Clone)]
pub struct MuxSender {
    // Input closes at shell EOF, independently of the final output drain.
    pty: Arc<Inbox>,
    inner: Arc<(Mutex<QueueInner>, Condvar)>,
}

#[cfg(feature = "gui")]
impl MuxSender {
    pub fn attach_desktop(&self, mut port: crate::stop_pipe::Port) {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(384);
        self.inner.0.lock().unwrap().desktop = Some(tx);
        std::thread::spawn(move || {
            for frame in rx {
                if crate::desktop::write(&mut port.output, &frame).is_err() {
                    break;
                }
            }
        });
        let sender = self.clone();
        std::thread::spawn(move || {
            while let Ok(frame) = crate::desktop::read(&mut port.input) {
                if !sender.enqueue_desktop(frame) {
                    break;
                }
            }
        });
    }

    pub fn deliver_desktop(&self, frame: &[u8]) -> io::Result<()> {
        use crate::desktop;
        if !desktop::valid(frame) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "桌面传输帧无效"));
        }
        let mut q = self.inner.0.lock().unwrap();
        if frame[0] == desktop::CANCEL {
            q.discard(Lane::Desktop(desktop::id(frame)));
            self.inner.1.notify_all();
        }
        match &q.desktop {
            Some(tx) => tx
                .try_send(frame.to_vec())
                .map_err(|_| io::Error::other("桌面传输管道异常")),
            None if frame[0] == desktop::STATE => Ok(()),
            None => Err(io::Error::other("未连接桌面传输管道")),
        }
    }

    fn enqueue_desktop(&self, frame: Vec<u8>) -> bool {
        use crate::desktop;
        let lane = Lane::Desktop(desktop::id(&frame));
        let bulk = matches!(frame[0], desktop::DATA | desktop::FINISH);
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap();
        while !q.closed
            && q.finishing.is_none()
            && if bulk {
                q.low.get(&lane).is_some_and(|stream| stream.len() >= 128)
            } else {
                q.high.len() >= HIGH_LIMIT
            }
        {
            q = cv.wait(q).unwrap();
        }
        if q.closed || q.finishing.is_some() {
            return false;
        }
        if bulk {
            q.bulk(lane, frame);
        } else {
            if frame[0] == desktop::CANCEL {
                q.discard(lane);
            }
            q.high.push_back(frame);
        }
        cv.notify_all();
        true
    }
}

impl MuxSender {
    pub fn new() -> Self {
        Self {
            pty: Arc::new(Inbox::new(TERMINAL_WINDOW)),
            inner: Arc::new((
                Mutex::new(QueueInner {
                    closed: false,
                    finishing: None,
                    term_credit: TERMINAL_WINDOW,
                    pending_credit: 0,
                    high: VecDeque::new(),
                    low: HashMap::new(),
                    order: VecDeque::new(),
                    #[cfg(feature = "gui")]
                    desktop: None,
                }),
                Condvar::new(),
            )),
        }
    }

    // Each direction has its own byte window. Credit returns bypass the
    // data queue so two saturated producers cannot block one another.
    pub fn consumed(&self, bytes: usize) -> bool {
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap();
        if q.closed || q.finishing.is_some() {
            return false;
        }
        if bytes == 0 || bytes > TERMINAL_WINDOW - q.pending_credit {
            return false;
        }
        q.pending_credit += bytes;
        cv.notify_all();
        true
    }

    pub fn return_credit(&self, bytes: usize) -> bool {
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap();
        if bytes == 0 || bytes > TERMINAL_WINDOW - q.term_credit {
            return false;
        }
        q.term_credit += bytes;
        cv.notify_all();
        true
    }

    // A single uploader owns each direction. EOF waits for a full window,
    // meaning every preceding byte was consumed. User stop bypasses this wait.
    fn wait_terminal(
        &self,
        bytes: usize,
        stall: Option<Duration>,
    ) -> io::Result<std::sync::MutexGuard<'_, QueueInner>> {
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap();
        let mut since = Instant::now();
        while !q.closed
            && q.finishing.is_none()
            && (q.term_credit < bytes || q.high.len() >= HIGH_LIMIT)
        {
            let Some(limit) = stall else {
                q = cv.wait(q).unwrap();
                continue;
            };
            let left = limit.saturating_sub(since.elapsed());
            if left.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "等待终端输出确认超时",
                ));
            }
            let old_credit = q.term_credit;
            let old_len = q.high.len();
            q = cv.wait_timeout(q, left).unwrap().0;
            if q.term_credit > old_credit || (old_credit >= bytes && q.high.len() < old_len) {
                since = Instant::now();
            }
        }
        Ok(q)
    }

    pub fn send_terminal(&self, data: &[u8], stall: Option<Duration>) -> io::Result<bool> {
        if data.is_empty() || data.len() > TERMINAL_WINDOW {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut q = self.wait_terminal(data.len(), stall)?;
        if q.closed || q.finishing.is_some() {
            return Ok(false);
        }
        q.term_credit -= data.len();
        let mut frame = Vec::with_capacity(1 + data.len());
        frame.push(FRAME_TERM_DATA);
        frame.extend_from_slice(data);
        q.high.push_back(frame);
        self.inner.1.notify_all();
        Ok(true)
    }

    pub fn close_input(&self) {
        self.pty.close();
    }

    pub fn finish_output(&self, stall: Duration) -> io::Result<()> {
        self.close_input();
        let mut q = self.wait_terminal(TERMINAL_WINDOW, Some(stall))?;
        if !q.closed && q.finishing.is_none() {
            q.seal(FRAME_END);
            self.inner.1.notify_all();
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn send_term(&self, data: &[u8]) -> bool {
        self.send_terminal(data, None).unwrap()
    }

    // EOF stays behind DATA. A concurrent close wakes blocked producers and
    // prevents them from recreating an already discarded stream queue.
    fn enqueue_stream(
        &self,
        id: StreamId,
        stream: &StreamHandle,
        kind: u8,
        data: &[u8],
        stall: Duration,
    ) -> io::Result<()> {
        let mut frame = Vec::with_capacity(PROXY_HEADER + data.len());
        frame.push(kind);
        frame.extend_from_slice(&id.to_be_bytes());
        frame.extend_from_slice(data);
        let (lock, cv) = &*self.inner;
        let high = !matches!(kind, FRAME_PROXY_DATA | FRAME_PROXY_EOF);
        let (mut q, wait) = cv
            .wait_timeout_while(lock.lock().unwrap(), stall, |q| {
                !stream.is_closed()
                    && !q.closed
                    && q.finishing.is_none()
                    && if high {
                        q.high.len() >= HIGH_LIMIT
                    } else {
                        q.low.values().map(VecDeque::len).sum::<usize>() >= LOW_LIMIT
                    }
            })
            .unwrap();
        if stream.is_closed() || q.closed || q.finishing.is_some() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if wait.timed_out() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "等待代理发送队列超时",
            ));
        }
        if high {
            q.high.push_back(frame);
        } else {
            q.bulk(Lane::Proxy(id), frame);
        }
        cv.notify_all();
        Ok(())
    }

    // The mux reader cannot wait for space that only the peer's reader
    // can free. Keep reply order with a bounded control reserve.
    fn reply(&self, kind: u8, id: StreamId, err: Option<u8>) -> io::Result<()> {
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap();
        if q.closed || q.finishing.is_some() {
            return Ok(());
        }
        // Even a full reply queue must leave room to release all live streams.
        let reserve = if kind == FRAME_PROXY_CLOSE {
            MAX_STREAMS
        } else {
            0
        };
        if q.high.len() >= 2 * HIGH_LIMIT + reserve {
            return Err(io::Error::other("代理控制回复队列已满"));
        }
        let mut frame = vec![kind];
        frame.extend_from_slice(&id.to_be_bytes());
        frame.extend(err);
        q.high.push_back(frame);
        cv.notify_all();
        Ok(())
    }

    pub fn drop_stream(&self, id: StreamId) {
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap();
        q.discard(Lane::Proxy(id));
        cv.notify_all();
    }

    pub fn stop(&self) {
        self.seal(FRAME_END);
    }
    pub fn acknowledge(&self) {
        self.seal(FRAME_ACK);
    }
    fn seal(&self, kind: u8) {
        self.pty.close();
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap();
        if q.closed
            || q.finishing == Some(FRAME_ACK)
            || (kind == FRAME_END && q.finishing.is_some())
        {
            return;
        }
        q.seal(kind);
        cv.notify_all();
    }
    pub fn finishing(&self) -> bool {
        self.inner.0.lock().unwrap().finishing.is_some()
    }
    pub fn recv_next(&self) -> Option<Vec<u8>> {
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap();
        loop {
            if q.pending_credit != 0 && !q.closed {
                let mut frame = vec![FRAME_TERM_WINDOW];
                frame.extend_from_slice(
                    &(std::mem::take(&mut q.pending_credit) as u32).to_be_bytes(),
                );
                return Some(frame);
            }
            if let Some(frame) = q.high.pop_front() {
                cv.notify_all();
                return Some(frame);
            }
            if let Some(id) = q.order.pop_front() {
                if let Some(queue) = q.low.get_mut(&id) {
                    if let Some(frame) = queue.pop_front() {
                        if !queue.is_empty() {
                            q.order.push_back(id);
                        } else {
                            q.low.remove(&id);
                        }
                        cv.notify_all();
                        return Some(frame);
                    }
                    q.low.remove(&id);
                }
                continue;
            }
            if q.closed {
                return None;
            }
            q = cv.wait(q).unwrap();
        }
    }

    pub fn close(&self) {
        self.pty.close();
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap();
        q.closed = true;
        #[cfg(feature = "gui")]
        q.desktop.take();
        q.high.clear();
        q.low.clear();
        q.order.clear();
        cv.notify_all();
    }
}

// Credit and memory are measured in bytes. Coalesce fragmented TCP input
// without ever blocking the shared mux reader behind one slow socket.
#[derive(Default)]
struct InboxState {
    bytes: Vec<u8>,
    eof: bool,
    closed: bool,
}
struct Inbox {
    limit: usize,
    state: Mutex<InboxState>,
    changed: Condvar,
}
impl Inbox {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            state: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    fn push(&self, data: &[u8]) -> bool {
        let mut q = self.state.lock().unwrap();
        if q.closed || q.eof || data.len() > self.limit - q.bytes.len() {
            return false;
        }
        if data.is_empty() {
            q.eof = true;
        } else {
            q.bytes.extend_from_slice(data);
        }
        self.changed.notify_one();
        true
    }
    fn recv(&self) -> OutMsg {
        let mut q = self.state.lock().unwrap();
        while !q.closed && !q.eof && q.bytes.is_empty() {
            q = self.changed.wait(q).unwrap();
        }
        if q.closed {
            OutMsg::Close
        } else if q.bytes.is_empty() {
            OutMsg::Eof
        } else {
            OutMsg::Data(std::mem::take(&mut q.bytes))
        }
    }
    fn close(&self) {
        let mut q = self.state.lock().unwrap();
        q.closed = true;
        q.bytes.clear();
        self.changed.notify_one();
    }
}
// PTY input has a separate byte window. A shell which stops reading must
// never block the mux thread that processes END, ACK and transport failure.
pub struct PtyInput(Arc<Inbox>);
impl PtyInput {
    pub fn start(mut writer: impl Write + Send + 'static, sender: MuxSender) -> Self {
        let queue = sender.pty.clone();
        let input = queue.clone();
        thread::spawn(move || {
            while let OutMsg::Data(data) = input.recv() {
                let mut left = data.as_slice();
                while !left.is_empty() {
                    if input.state.lock().unwrap().closed {
                        return;
                    }
                    match writer.write(left) {
                        Ok(0) => {
                            input.close();
                            return;
                        }
                        Ok(n) => left = &left[n..],
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            input.close();
                            return;
                        }
                    }
                }
                if writer.flush().is_err() {
                    input.close();
                    break;
                }
                // No further credit or writes after an output-side EOF,
                // even if a previously started OS write has just returned.
                let state = input.state.lock().unwrap();
                if state.closed || !sender.consumed(data.len()) {
                    break;
                }
            }
        });
        Self(queue)
    }
}
impl Drop for PtyInput {
    fn drop(&mut self) {
        self.0.close();
    }
}
impl Write for PtyInput {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        // An exited shell may close input before the last output is read.
        // Drop late keystrokes without returning credit or interrupting EOF.
        if data.is_empty() || self.0.push(data) || self.0.state.lock().unwrap().closed {
            Ok(data.len())
        } else {
            Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "终端输入超出窗口",
            ))
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

enum OutMsg {
    Data(Vec<u8>),
    Eof,
    Close,
}

struct WindowState {
    credit: usize,
    closed: bool,
}

enum OpenResult {
    Ok(Vec<u8>),
    Err(u8),
}

const EOF_LOCAL_READ: u8 = 1;
const EOF_REMOTE_WRITE: u8 = 2;
const EOF_BOTH: u8 = EOF_LOCAL_READ | EOF_REMOTE_WRITE;

struct StreamHandle {
    closed: AtomicBool,
    eof: AtomicU8,
    window: (Mutex<WindowState>, Condvar),
    open_tx: Mutex<Option<mpsc::Sender<OpenResult>>>,
    out_tx: Mutex<Option<Arc<Inbox>>>,
    tcp: Mutex<Option<Arc<TcpStream>>>,
    stats: Arc<Stats>,
}

impl StreamHandle {
    fn new(stats: Arc<Stats>, open_tx: Option<mpsc::Sender<OpenResult>>) -> Arc<Self> {
        Arc::new(Self {
            closed: AtomicBool::new(false),
            eof: AtomicU8::new(0),
            window: (
                Mutex::new(WindowState {
                    credit: PROXY_WINDOW,
                    closed: false,
                }),
                Condvar::new(),
            ),
            open_tx: Mutex::new(open_tx),
            out_tx: Mutex::new(None),
            tcp: Mutex::new(None),
            stats,
        })
    }

    fn mark_eof(&self, flag: u8) -> bool {
        (self.eof.fetch_or(flag, Ordering::AcqRel) | flag) == EOF_BOTH
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn close_local(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.stats.active.fetch_sub(1, Ordering::Relaxed);
        {
            let (lock, cv) = &self.window;
            let mut w = lock.lock().unwrap();
            w.closed = true;
            cv.notify_all();
        }
        if let Some(tx) = self.out_tx.lock().unwrap().take() {
            tx.close();
        }
        self.open_tx.lock().unwrap().take();
        if let Some(tcp) = self.tcp.lock().unwrap().take() {
            let _ = tcp.shutdown(Shutdown::Both);
        }
    }

    fn add_credit(&self, n: usize) {
        let (lock, cv) = &self.window;
        let mut w = lock.lock().unwrap();
        w.credit = w.credit.saturating_add(n).min(PROXY_WINDOW);
        cv.notify_all();
    }

    fn take_credit(&self, want: usize, stall: Duration) -> io::Result<usize> {
        let (lock, cv) = &self.window;
        let (mut w, wait) = cv
            .wait_timeout_while(lock.lock().unwrap(), stall, |w| w.credit == 0 && !w.closed)
            .unwrap();
        if w.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if wait.timed_out() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "等待对端归还代理窗口超时",
            ));
        }
        let grant = want.min(w.credit);
        w.credit -= grant;
        Ok(grant)
    }

    fn attach_tcp(&self, tcp: TcpStream) -> Option<(Arc<Inbox>, Arc<TcpStream>)> {
        if self.is_closed() {
            let _ = tcp.shutdown(Shutdown::Both);
            return None;
        }
        let shared = Arc::new(tcp);
        let rx = Arc::new(Inbox::new(PROXY_WINDOW));
        *self.tcp.lock().unwrap() = Some(shared.clone());
        *self.out_tx.lock().unwrap() = Some(rx.clone());
        if self.is_closed() {
            self.out_tx.lock().unwrap().take();
            if let Some(t) = self.tcp.lock().unwrap().take() {
                let _ = t.shutdown(Shutdown::Both);
            }
            return None;
        }
        Some((rx, shared))
    }
}

struct HubInner {
    listener: Option<thread::JoinHandle<()>>,
    handshakes: HashMap<SocketAddr, TcpStream>,

    closed: bool,
    next_id: StreamId,
    streams: HashMap<StreamId, Arc<StreamHandle>>,
}

#[derive(Clone)]
pub struct ProxyHub {
    inner: Arc<Mutex<HubInner>>,
    sender: MuxSender,
    pub(crate) stats: Arc<Stats>,
    allow_proxy: bool,
    server: bool,
    proxy_chunk: usize,
    stall: Duration,
    open_order: Arc<Mutex<()>>,
}

impl ProxyHub {
    pub fn new(
        sender: MuxSender,
        stats: Arc<Stats>,
        allow_proxy: bool,
        server: bool,
        kib: u8,
    ) -> Self {
        // Keep proxy data chunks bounded so terminal keystrokes interleave smoothly over Bluetooth.
        let proxy_chunk = ((kib as usize) * 1024).clamp(512, MAX_PROXY_DATA);
        Self {
            inner: Arc::new(Mutex::new(HubInner {
                listener: None,
                handshakes: HashMap::new(),
                closed: false,
                next_id: 1,
                streams: HashMap::new(),
            })),
            sender,
            stats,
            allow_proxy,
            server,
            proxy_chunk,
            stall: STREAM_STALL,
            open_order: Arc::default(),
        }
    }

    fn alloc_client_stream(
        &self,
    ) -> Option<(StreamId, Arc<StreamHandle>, mpsc::Receiver<OpenResult>)> {
        let mut h = self.inner.lock().unwrap();
        if h.closed || h.streams.len() >= MAX_STREAMS {
            return None;
        }
        // Never recycle an id within a session. Late dial completions and
        // already queued frames cannot refer to a newer connection.
        let id = h.next_id;
        h.next_id = id.checked_add(1)?;
        let (tx, rx) = mpsc::channel();
        let handle = StreamHandle::new(self.stats.clone(), Some(tx));
        h.streams.insert(id, handle.clone());
        self.stats.active.fetch_add(1, Ordering::Relaxed);
        self.stats.total.fetch_add(1, Ordering::Relaxed);
        Some((id, handle, rx))
    }

    fn register_server_stream(&self, id: StreamId) -> Option<Arc<StreamHandle>> {
        let mut h = self.inner.lock().unwrap();
        if h.closed || id < h.next_id {
            return None;
        }
        h.next_id = id.checked_add(1)?;
        if h.streams.len() >= MAX_STREAMS {
            return None;
        }
        let handle = StreamHandle::new(self.stats.clone(), None);
        h.streams.insert(id, handle.clone());
        self.stats.active.fetch_add(1, Ordering::Relaxed);
        self.stats.total.fetch_add(1, Ordering::Relaxed);
        Some(handle)
    }

    fn get(&self, id: StreamId) -> Option<Arc<StreamHandle>> {
        self.inner.lock().unwrap().streams.get(&id).cloned()
    }

    fn remove_and_close(&self, id: StreamId, notify_peer: bool) {
        self.remove_stream(id, notify_peer, true);
    }

    fn remove_stream(&self, id: StreamId, notify_peer: bool, drop_queued: bool) -> bool {
        let removed = self.inner.lock().unwrap().streams.remove(&id);
        if let Some(s) = removed {
            s.close_local();
            if drop_queued {
                self.sender.drop_stream(id);
            }
            if notify_peer && let Err(e) = self.sender.reply(FRAME_PROXY_CLOSE, id, None) {
                eprintln!("代理流 #{id} 关闭通知失败：{e}");
            }
            return true;
        }
        false
    }

    fn fail_stream(&self, id: StreamId, action: &str, error: io::Error) {
        if self.remove_stream(id, true, true) {
            {
                let q = self.sender.inner.0.lock().unwrap();
                if q.closed || q.finishing.is_some() {
                    return;
                }
            }
            if matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) {
                eprintln!(
                    "代理流 #{id} {action}停滞 {} 秒，已单独关闭：{error}",
                    self.stall.as_secs()
                );
            } else {
                eprintln!("代理流 #{id} {action}失败，已单独关闭：{error}");
            }
        }
    }

    pub fn close_all(&self) {
        let (drained, listener) = {
            let mut h = self.inner.lock().unwrap();
            h.closed = true;
            for (_, socket) in h.handshakes.drain() {
                let _ = socket.shutdown(Shutdown::Both);
            }
            (h.streams.drain().collect::<Vec<_>>(), h.listener.take())
        };
        if let Some(handle) = listener {
            let _ = handle.join();
        }
        for (id, s) in drained {
            s.close_local();
            self.sender.drop_stream(id);
        }
    }

    pub fn handle_frame(&self, kind: u8, payload: &[u8]) -> io::Result<()> {
        let Some((number, body)) = payload.split_first_chunk::<ID_BYTES>() else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "代理帧缺少流号"));
        };
        let id = StreamId::from_be_bytes(*number);
        if id == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "无效代理流号"));
        }
        match kind {
            FRAME_PROXY_OPEN => self.on_open(id, body)?,
            FRAME_PROXY_OK if is_valid_bound(body) => {
                if let Some(s) = self.get(id)
                    && let Some(tx) = s.open_tx.lock().unwrap().take()
                {
                    let _ = tx.send(OpenResult::Ok(body.to_vec()));
                }
            }
            FRAME_PROXY_ERR if matches!(body, [1..=8]) => {
                let rep = body[0];
                if let Some(s) = self.get(id) {
                    if let Some(tx) = s.open_tx.lock().unwrap().take() {
                        let _ = tx.send(OpenResult::Err(rep));
                    } else {
                        self.remove_and_close(id, false);
                    }
                }
            }
            FRAME_PROXY_DATA if (1..=MAX_PROXY_DATA).contains(&body.len()) => {
                if let Some(s) = self.get(id) {
                    let sent = {
                        let guard = s.out_tx.lock().unwrap();
                        match &*guard {
                            Some(tx) => tx.push(body),
                            None => false,
                        }
                    };
                    if sent {
                        self.stats
                            .rx_bytes
                            .fetch_add(body.len() as u64, Ordering::Relaxed);
                    } else {
                        self.remove_and_close(id, false);
                        self.sender.reply(FRAME_PROXY_CLOSE, id, None)?;
                    }
                }
            }
            FRAME_PROXY_EOF if body.is_empty() => {
                if let Some(s) = self.get(id) {
                    let delivered = s
                        .out_tx
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|tx| tx.push(&[]));
                    if !delivered {
                        self.remove_and_close(id, false);
                        self.sender.reply(FRAME_PROXY_CLOSE, id, None)?;
                    }
                }
            }
            FRAME_PROXY_CLOSE if body.is_empty() => {
                if self.remove_stream(id, false, true) {
                    eprintln!("代理流 #{id} 对端已单独关闭此连接");
                }
            }
            FRAME_PROXY_WINDOW if body.len() == 4 => {
                let credit = u32::from_be_bytes(body.try_into().unwrap()) as usize;
                if !(1..=PROXY_WINDOW).contains(&credit) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "无效代理窗口增量",
                    ));
                }
                if let Some(s) = self.get(id) {
                    s.add_credit(credit);
                }
            }
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "代理帧格式错误")),
        }
        Ok(())
    }

    fn on_open(&self, id: StreamId, body: &[u8]) -> io::Result<()> {
        if !self.server || !self.allow_proxy {
            return self.sender.reply(FRAME_PROXY_ERR, id, Some(0x02));
        }
        let Ok(target) = parse_open_body(body) else {
            return self.sender.reply(FRAME_PROXY_ERR, id, Some(0x08));
        };
        let Some(handle) = self.register_server_stream(id) else {
            return self.sender.reply(FRAME_PROXY_ERR, id, Some(0x01));
        };
        let hub = self.clone();
        thread::spawn(move || {
            let result = dial_target(&target, &handle);
            let tcp = match result {
                Ok(t) => t,
                Err(rep) => {
                    if let Err(e) =
                        hub.sender
                            .enqueue_stream(id, &handle, FRAME_PROXY_ERR, &[rep], hub.stall)
                    {
                        hub.fail_stream(id, "发送连接失败回复", e);
                    } else {
                        hub.remove_and_close(id, false);
                    }
                    return;
                }
            };
            if handle.is_closed() {
                let _ = tcp.shutdown(Shutdown::Both);
                hub.remove_and_close(id, false);
                return;
            }
            let _ = tcp.set_nodelay(true);
            let bound = tcp
                .local_addr()
                .map(encode_sockaddr)
                .unwrap_or_else(|_| vec![1, 0, 0, 0, 0, 0, 0]);
            // Attach channel before sending OK so immediate client DATA frames are never dropped.
            let Some((out_rx, shared_tcp)) = handle.attach_tcp(tcp) else {
                hub.remove_and_close(id, false);
                return;
            };
            if let Err(e) =
                hub.sender
                    .enqueue_stream(id, &handle, FRAME_PROXY_OK, &bound, hub.stall)
            {
                hub.fail_stream(id, "发送连接确认", e);
                return;
            }
            eprintln!("代理连接 #{id}  {}", target.display());
            hub.spawn_bridge_threads(id, handle, out_rx, shared_tcp);
        });
        Ok(())
    }

    fn spawn_bridge_threads(
        &self,
        id: StreamId,
        handle: Arc<StreamHandle>,
        out_rx: Arc<Inbox>,
        shared_tcp: Arc<TcpStream>,
    ) {
        if let Err(e) = shared_tcp.set_write_timeout(Some(self.stall)) {
            self.fail_stream(id, "设置 TCP 写超时", e);
            return;
        }
        let hub = self.clone();
        let writer = shared_tcp.clone();
        let stream = handle.clone();
        thread::spawn(move || {
            if let Err(e) = hub.write_stream(id, &stream, &out_rx, &writer) {
                hub.fail_stream(id, "接收转发", e);
            }
        });
        let hub = self.clone();
        thread::spawn(move || {
            if let Err(e) = hub.read_stream(id, &handle, &shared_tcp) {
                hub.fail_stream(id, "发送转发", e);
            }
        });
    }

    fn write_stream(
        &self,
        id: StreamId,
        stream: &StreamHandle,
        inbox: &Inbox,
        mut tcp: &TcpStream,
    ) -> io::Result<()> {
        let mut consumed = 0usize;
        let mut last = Instant::now();
        loop {
            match inbox.recv() {
                OutMsg::Data(data) => {
                    let mut remaining = &data[..];
                    while !remaining.is_empty() {
                        // Each successful short write starts a fresh socket timeout.
                        let n = match tcp.write(remaining) {
                            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            other => other?,
                        };
                        remaining = &remaining[n..];
                        consumed += n;
                        // On slow links report progress even below the batch size.
                        if consumed >= WINDOW_STEP || last.elapsed() >= Duration::from_secs(1) {
                            self.sender.enqueue_stream(
                                id,
                                stream,
                                FRAME_PROXY_WINDOW,
                                &(consumed as u32).to_be_bytes(),
                                self.stall,
                            )?;
                            consumed = 0;
                            last = Instant::now();
                        }
                    }
                }
                OutMsg::Eof => {
                    let _ = tcp.shutdown(Shutdown::Write);
                    if stream.mark_eof(EOF_REMOTE_WRITE) {
                        self.remove_stream(id, false, false);
                    }
                    return Ok(());
                }
                OutMsg::Close => return Ok(()),
            }
        }
    }

    fn read_stream(
        &self,
        id: StreamId,
        stream: &StreamHandle,
        mut tcp: &TcpStream,
    ) -> io::Result<()> {
        let mut buf = vec![0u8; self.proxy_chunk];
        loop {
            let allow = stream.take_credit(buf.len(), self.stall)?;
            let n = match tcp.read(&mut buf[..allow]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    stream.add_credit(allow);
                    continue;
                }
                other => other?,
            };
            if n < allow {
                stream.add_credit(allow - n);
            }
            if n == 0 {
                self.sender
                    .enqueue_stream(id, stream, FRAME_PROXY_EOF, &[], self.stall)?;
                if stream.mark_eof(EOF_LOCAL_READ) {
                    // Preserve queued data and EOF until the mux has sent them.
                    self.remove_stream(id, false, false);
                }
                return Ok(());
            }
            self.sender
                .enqueue_stream(id, stream, FRAME_PROXY_DATA, &buf[..n], self.stall)?;
            self.stats.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
        }
    }

    pub fn serve_socks_listener(self, listener: TcpListener) -> io::Result<()> {
        listener.set_nonblocking(true)?;
        let shared = self.inner.clone();
        let mut state = shared.lock().unwrap();
        if state.closed || state.listener.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        state.listener = Some(thread::Builder::new().name("socks-listener".into()).spawn(
            move || {
                loop {
                    if self.inner.lock().unwrap().closed {
                        break;
                    }
                    match listener.accept() {
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(15))
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                        Ok((stream, addr)) => {
                            let Ok(tracked) = stream.try_clone() else {
                                continue;
                            };
                            if stream.set_nonblocking(false).is_err() {
                                continue;
                            }
                            {
                                let mut h = self.inner.lock().unwrap();
                                if h.closed {
                                    break;
                                }
                                if h.handshakes.len() >= MAX_STREAMS {
                                    continue;
                                }
                                h.handshakes.insert(addr, tracked);
                            }
                            let hub = self.clone();
                            thread::spawn(move || {
                                hub.handle_socks_client(stream);
                                hub.inner.lock().unwrap().handshakes.remove(&addr);
                            });
                        }
                    }
                }
            },
        )?);
        Ok(())
    }

    fn handle_socks_client(&self, mut client: TcpStream) {
        let _ = client.set_nodelay(true);
        let _ = client.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
        let _ = client.set_write_timeout(Some(HANDSHAKE_TIMEOUT));

        // 1. Greeting
        let mut hdr = [0u8; 2];
        if client.read_exact(&mut hdr).is_err() || hdr[0] != 0x05 {
            return;
        }
        let mut methods = vec![0u8; hdr[1] as usize];
        if client.read_exact(&mut methods).is_err() {
            return;
        }
        if !methods.contains(&0x00) {
            let _ = client.write_all(&[0x05, 0xff]);
            return;
        }
        if client.write_all(&[0x05, 0x00]).is_err() {
            return;
        }

        // 2. Request
        let mut req = [0u8; 4];
        if client.read_exact(&mut req).is_err() || req[0] != 0x05 || req[2] != 0x00 {
            return;
        }
        if req[1] != 0x01 {
            let _ = socks_reply(&mut client, 0x07, &[1, 0, 0, 0, 0, 0, 0]);
            return;
        }
        let atyp = req[3];
        let mut addr_body = vec![atyp];
        match atyp {
            1 => {
                let mut ip = [0u8; 4];
                if client.read_exact(&mut ip).is_err() {
                    return;
                }
                addr_body.extend_from_slice(&ip);
            }
            3 => {
                let mut len = [0u8; 1];
                if client.read_exact(&mut len).is_err() || len[0] == 0 {
                    let _ = socks_reply(&mut client, 0x08, &[1, 0, 0, 0, 0, 0, 0]);
                    return;
                }
                let mut domain = vec![0u8; len[0] as usize];
                if client.read_exact(&mut domain).is_err() {
                    return;
                }
                addr_body.push(len[0]);
                addr_body.extend_from_slice(&domain);
            }
            4 => {
                let mut ip = [0u8; 16];
                if client.read_exact(&mut ip).is_err() {
                    return;
                }
                addr_body.extend_from_slice(&ip);
            }
            _ => {
                let _ = socks_reply(&mut client, 0x08, &[1, 0, 0, 0, 0, 0, 0]);
                return;
            }
        }
        let mut port_bytes = [0u8; 2];
        if client.read_exact(&mut port_bytes).is_err() {
            return;
        }
        addr_body.extend_from_slice(&port_bytes);

        if self.server || !self.allow_proxy {
            let _ = socks_reply(&mut client, 0x02, &[1, 0, 0, 0, 0, 0, 0]);
            return;
        }

        // 3. Register the receive queue before OPEN. A server may send data immediately after OK.
        // Serialize only allocation through OPEN enqueue. Never hold
        // HubInner while waiting for sender capacity or a dial response.
        let order = self.open_order.lock().unwrap();
        let Some((id, handle, open_rx)) = self.alloc_client_stream() else {
            let _ = socks_reply(&mut client, 0x01, &[1, 0, 0, 0, 0, 0, 0]);
            return;
        };
        let Some((out_rx, shared_tcp)) = handle.attach_tcp(client) else {
            self.remove_and_close(id, false);
            return;
        };
        let mut client = &*shared_tcp;
        let opened =
            self.sender
                .enqueue_stream(id, &handle, FRAME_PROXY_OPEN, &addr_body, self.stall);
        drop(order);
        if let Err(e) = opened {
            let _ = socks_reply(&mut client, 0x01, &[1, 0, 0, 0, 0, 0, 0]);
            if self.remove_stream(id, false, true) && e.kind() == io::ErrorKind::TimedOut {
                eprintln!("代理流 #{id} 连接请求排队超时，已单独关闭");
            }
            return;
        }

        // 4. Wait for remote dial result
        match open_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(OpenResult::Ok(bound)) => {
                if socks_reply(&mut client, 0x00, &bound).is_err() {
                    self.remove_and_close(id, true);
                    return;
                }
                if let Err(e) = client.set_read_timeout(None) {
                    self.fail_stream(id, "设置 TCP 读取", e);
                    return;
                }
                // Only now may the writer deliver queued bytes to the local application.
                self.spawn_bridge_threads(id, handle, out_rx, shared_tcp);
            }
            Ok(OpenResult::Err(rep)) => {
                let _ = socks_reply(&mut client, rep, &[1, 0, 0, 0, 0, 0, 0]);
                self.remove_and_close(id, false);
            }
            Err(_) => {
                let _ = socks_reply(&mut client, 0x04, &[1, 0, 0, 0, 0, 0, 0]);
                self.remove_and_close(id, true);
            }
        }
    }
}

fn socks_reply(w: &mut impl Write, rep: u8, bound: &[u8]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(3 + bound.len());
    buf.extend_from_slice(&[0x05, rep, 0x00]);
    buf.extend_from_slice(bound);
    w.write_all(&buf)?;
    w.flush()
}

fn is_valid_bound(b: &[u8]) -> bool {
    matches!(b, [1, ..] if b.len() == 7) || matches!(b, [4, ..] if b.len() == 19)
}

fn encode_sockaddr(addr: SocketAddr) -> Vec<u8> {
    let mut out = Vec::with_capacity(19);
    match addr {
        SocketAddr::V4(v4) => {
            out.push(1);
            out.extend_from_slice(&v4.ip().octets());
            out.extend_from_slice(&v4.port().to_be_bytes());
        }
        SocketAddr::V6(v6) => {
            out.push(4);
            out.extend_from_slice(&v6.ip().octets());
            out.extend_from_slice(&v6.port().to_be_bytes());
        }
    }
    out
}

enum Target {
    V4(Ipv4Addr, u16),
    V6(Ipv6Addr, u16),
    Domain(String, u16),
}

impl Target {
    fn display(&self) -> String {
        match self {
            Self::V4(ip, port) => format!("{ip}:{port}"),
            Self::V6(ip, port) => format!("[{ip}]:{port}"),
            Self::Domain(host, port) => format!("{host}:{port}"),
        }
    }
}

fn parse_open_body(body: &[u8]) -> io::Result<Target> {
    let (&atyp, rest) = body
        .split_first()
        .ok_or_else(|| io::Error::other("empty open frame"))?;
    match atyp {
        1 if rest.len() == 6 => Ok(Target::V4(
            Ipv4Addr::new(rest[0], rest[1], rest[2], rest[3]),
            u16::from_be_bytes([rest[4], rest[5]]),
        )),
        4 if rest.len() == 18 => {
            let mut ip = [0u8; 16];
            ip.copy_from_slice(&rest[..16]);
            Ok(Target::V6(
                Ipv6Addr::from(ip),
                u16::from_be_bytes([rest[16], rest[17]]),
            ))
        }
        3 if rest.len() >= 4 => {
            let n = rest[0] as usize;
            if n == 0 || rest.len() != 1 + n + 2 {
                return Err(io::Error::other("invalid domain length"));
            }
            let host =
                std::str::from_utf8(&rest[1..1 + n]).map_err(|_| io::Error::other("bad utf8"))?;
            let port = u16::from_be_bytes([rest[1 + n], rest[2 + n]]);
            Ok(Target::Domain(host.to_owned(), port))
        }
        _ => Err(io::Error::other("unsupported atyp")),
    }
}

fn error_to_rep(e: &io::Error) -> u8 {
    match e.kind() {
        io::ErrorKind::ConnectionRefused => 0x05,
        io::ErrorKind::TimedOut => 0x04,
        io::ErrorKind::NetworkUnreachable => 0x03,
        io::ErrorKind::HostUnreachable => 0x04,
        _ => 0x01,
    }
}

fn dial_target(target: &Target, handle: &StreamHandle) -> Result<TcpStream, u8> {
    let addrs: Vec<SocketAddr> = match target {
        Target::V4(ip, port) => vec![SocketAddr::V4(SocketAddrV4::new(*ip, *port))],
        Target::V6(ip, port) => vec![SocketAddr::V6(SocketAddrV6::new(*ip, *port, 0, 0))],
        Target::Domain(host, port) => (host.as_str(), *port)
            .to_socket_addrs()
            .map_err(|_| 0x04u8)?
            .collect(),
    };
    if addrs.is_empty() {
        return Err(0x04);
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last_rep = 0x04u8;
    for addr in addrs {
        if handle.is_closed() {
            return Err(0x01);
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&addr, remain.min(CONNECT_TIMEOUT)) {
            Ok(s) => return Ok(s),
            Err(e) => last_rep = error_to_rep(&e),
        }
    }
    Err(last_rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_stream(hub: &ProxyHub, id: u64) -> TcpStream {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (tcp, _) = listener.accept().unwrap();
        let stream = hub.register_server_stream(id).unwrap();
        let (inbox, tcp) = stream.attach_tcp(tcp).unwrap();
        hub.spawn_bridge_threads(id, stream, inbox, tcp);
        peer
    }

    fn frames(sender: &MuxSender) -> mpsc::Receiver<Vec<u8>> {
        let sender = sender.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            while let Some(frame) = sender.recv_next() {
                if tx.send(frame).is_err() {
                    break;
                }
            }
        });
        rx
    }

    #[test]
    fn missing_credit_closes_only_the_stalled_stream_and_preserves_idle_tcp() {
        let sender = MuxSender::new();
        let mut hub = ProxyHub::new(sender.clone(), Arc::default(), true, true, 8);
        hub.stall = Duration::from_millis(200);
        let mut idle = local_stream(&hub, 1);
        let mut stuck = local_stream(&hub, 2);
        let rx = frames(&sender);
        stuck.write_all(&[7; PROXY_WINDOW]).unwrap();
        let mut total = 0;
        loop {
            let f = rx.recv_timeout(Duration::from_secs(4)).unwrap();
            assert_eq!(&f[1..9], &2u64.to_be_bytes());
            if f[0] == FRAME_PROXY_CLOSE {
                break;
            }
            assert_eq!(f[0], FRAME_PROXY_DATA);
            total += f.len() - PROXY_HEADER;
        }
        assert_eq!(total, PROXY_WINDOW);
        assert!(hub.get(2).is_none());
        assert_eq!(hub.stats.snapshot().2, 1);
        assert!(sender.send_term(b"ok"));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), b"\x01ok");
        idle.write_all(b"active").unwrap();
        let frame = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(frame[0], FRAME_PROXY_DATA);
        assert_eq!(&frame[1..9], &1u64.to_be_bytes());
        assert_eq!(&frame[9..], b"active");
        hub.close_all();
        sender.close();
    }

    #[test]
    fn tcp_peer_that_stops_reading_is_reaped_without_link_shutdown() {
        let sender = MuxSender::new();
        let mut hub = ProxyHub::new(sender.clone(), Arc::default(), true, true, 8);
        hub.stall = Duration::from_millis(250);
        let _peer = local_stream(&hub, 1);
        let rx = frames(&sender);
        let mut credit = PROXY_WINDOW;
        let mut sent = 0;
        let mut payload = 1u64.to_be_bytes().to_vec();
        payload.resize(ID_BYTES + hub.proxy_chunk, 42);
        loop {
            while credit > 0 {
                let n = credit.min(hub.proxy_chunk);
                hub.handle_frame(FRAME_PROXY_DATA, &payload[..ID_BYTES + n])
                    .unwrap();
                credit -= n;
                sent += n;
                assert!(sent <= 64 * 1024 * 1024);
            }
            let frame = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if frame[0] == FRAME_PROXY_CLOSE {
                break;
            }
            assert_eq!(frame[0], FRAME_PROXY_WINDOW);
            credit += u32::from_be_bytes(frame[9..].try_into().unwrap()) as usize;
        }
        assert!(sent > PROXY_WINDOW);
        assert_eq!(hub.stats.snapshot().2, 0);
        assert!(hub.get(1).is_none());
        assert!(sender.send_term(b"live"));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            b"\x01live"
        );
        hub.close_all();
        sender.close();
    }

    #[test]
    fn full_queues_have_deadlines_and_a_closed_stream_cannot_requeue() {
        let sender = MuxSender::new();
        let hub = ProxyHub::new(sender.clone(), Arc::default(), true, true, 8);
        let stream = hub.register_server_stream(1).unwrap();
        let queue = |kind| sender.enqueue_stream(1, &stream, kind, b"x", Duration::from_millis(20));
        for _ in 0..LOW_LIMIT {
            queue(FRAME_PROXY_DATA).unwrap();
        }
        for _ in 0..HIGH_LIMIT {
            assert!(sender.send_term(b"a"));
        }
        for kind in [
            FRAME_PROXY_DATA,
            FRAME_PROXY_EOF,
            FRAME_PROXY_WINDOW,
            FRAME_PROXY_OPEN,
            FRAME_PROXY_OK,
            FRAME_PROXY_ERR,
        ] {
            assert_eq!(queue(kind).unwrap_err().kind(), io::ErrorKind::TimedOut);
        }
        for _ in 0..HIGH_LIMIT {
            sender.reply(FRAME_PROXY_ERR, 2, Some(1)).unwrap();
        }
        hub.remove_and_close(1, true);
        assert_eq!(
            queue(FRAME_PROXY_DATA).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        let q = sender.inner.0.lock().unwrap();
        assert!(q.low.is_empty() && q.order.is_empty());
        assert_eq!(q.high.back().unwrap()[0], FRAME_PROXY_CLOSE);
    }

    #[test]
    fn broken_pty_input_does_not_discard_shell_output() {
        let (reader, writer) = io::pipe().unwrap();
        drop(reader);
        let sender = MuxSender::new();
        let mut input = PtyInput::start(writer, sender.clone());
        input.write_all(b"exit").unwrap();
        let start = Instant::now();
        while !input.0.state.lock().unwrap().closed {
            assert!(start.elapsed() < Duration::from_secs(2));
            thread::yield_now();
        }
        input.write_all(b"late input").unwrap();
        assert!(sender.send_term(b"last output"));
        assert_eq!(&sender.recv_next().unwrap()[1..], b"last output");
        assert!(sender.return_credit(b"last output".len()));
        sender.finish_output(Duration::from_secs(1)).unwrap();
        assert_eq!(sender.recv_next().unwrap(), [FRAME_END]);
    }

    #[test]
    fn full_window_update_replenishes_only_its_stream() {
        let hub = ProxyHub::new(MuxSender::new(), Arc::default(), true, true, 8);
        let first = hub.register_server_stream(1).unwrap();
        let second = hub.register_server_stream(2).unwrap();
        let window = 256 * 1024;
        for stream in [&first, &second] {
            assert_eq!(stream.take_credit(window + 1, hub.stall).unwrap(), window);
        }
        let update = |n: u32| {
            let mut frame = 1u64.to_be_bytes().to_vec();
            frame.extend_from_slice(&n.to_be_bytes());
            hub.handle_frame(FRAME_PROXY_WINDOW, &frame)
        };
        assert!(update(0).is_err());
        assert!(update(window as u32 + 1).is_err());
        assert_eq!(first.window.0.lock().unwrap().credit, 0);
        update(window as u32).unwrap();
        assert_eq!(first.take_credit(window + 1, hub.stall).unwrap(), window);
        assert_eq!(second.window.0.lock().unwrap().credit, 0);
    }

    #[test]
    fn proxy_bulk_limits_are_independent_of_terminal_input() {
        let sender = MuxSender::new();
        assert!(sender.pty.push(&[0; TERMINAL_WINDOW]));
        assert!(!sender.pty.push(&[1]));
        let hub = ProxyHub::new(sender, Arc::default(), true, true, 8);
        assert_eq!(hub.proxy_chunk, MAX_PROXY_DATA);
        let stream = hub.register_server_stream(1).unwrap();
        let inbox = Arc::new(Inbox::new(PROXY_WINDOW));
        *stream.out_tx.lock().unwrap() = Some(inbox.clone());
        let mut data = 1u64.to_be_bytes().to_vec();
        data.resize(ID_BYTES + MAX_PROXY_DATA, 42);
        for _ in 0..PROXY_WINDOW / MAX_PROXY_DATA {
            hub.handle_frame(FRAME_PROXY_DATA, &data).unwrap();
        }
        assert!(!inbox.push(&[1]));
        let OutMsg::Data(bytes) = inbox.recv() else {
            panic!()
        };
        assert_eq!(bytes, vec![42; PROXY_WINDOW]);
        data.push(1);
        assert!(hub.handle_frame(FRAME_PROXY_DATA, &data).is_err());
    }

    #[test]
    fn terminal_input_credit_is_bounded_and_stop_wakes_senders() {
        let sender = MuxSender::new();
        for _ in 0..32 {
            assert!(sender.send_term(&[0; 1024]));
        }
        assert!(!sender.return_credit(TERMINAL_WINDOW + 1));
        assert!(sender.return_credit(1));
        assert!(sender.send_term(b"x"));
        let tx = sender.clone();
        let waiting = thread::spawn(move || tx.send_term(b"y"));
        sender.stop();
        assert!(!waiting.join().unwrap());
        assert_eq!(sender.recv_next().unwrap(), [FRAME_END]);
    }

    #[test]
    fn output_drain_requires_credit_and_user_stop_preempts_it() {
        let sender = MuxSender::new();
        assert!(sender.send_term(b"last"));
        assert_eq!(sender.recv_next().unwrap(), b"\x01last");
        assert!(!sender.return_credit(5));
        assert!(sender.return_credit(3));
        assert_eq!(
            sender
                .finish_output(Duration::from_millis(10))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(!sender.finishing());
        let tx = sender.clone();
        let waiter = thread::spawn(move || tx.finish_output(Duration::from_secs(5)));
        sender.stop();
        waiter.join().unwrap().unwrap();
        assert_eq!(sender.recv_next().unwrap(), [FRAME_END]);
    }

    #[test]
    fn receive_path_never_waits_on_full_outbound_queue() {
        let sender = MuxSender::new();
        let hub = ProxyHub::new(sender.clone(), Arc::new(Stats::default()), true, false, 8);
        for _ in 0..HIGH_LIMIT {
            assert!(sender.send_term(b"x"));
        }
        for _ in 0..HIGH_LIMIT {
            hub.handle_frame(FRAME_PROXY_OPEN, &1u64.to_be_bytes())
                .unwrap();
        }
        assert!(
            hub.handle_frame(FRAME_PROXY_OPEN, &1u64.to_be_bytes())
                .is_err()
        );
    }
    #[test]
    fn terminal_credit_bypasses_full_frame_queue() {
        let sender = MuxSender::new();
        for _ in 0..HIGH_LIMIT {
            assert!(sender.send_term(b"x"));
        }
        assert!(sender.consumed(1024));
        assert!(sender.consumed(1024));
        assert_eq!(sender.recv_next().unwrap(), [FRAME_TERM_WINDOW, 0, 0, 8, 0]);
    }

    #[test]
    fn fragmented_window_delivers_all_bytes_before_eof() {
        let hub = ProxyHub::new(MuxSender::new(), Arc::new(Stats::default()), true, true, 8);
        let stream = hub.register_server_stream(1).unwrap();
        let inbox = Arc::new(Inbox::new(PROXY_WINDOW));
        *stream.out_tx.lock().unwrap() = Some(inbox.clone());
        for n in 0..PROXY_WINDOW {
            hub.handle_frame(
                FRAME_PROXY_DATA,
                &[&1u64.to_be_bytes()[..], &[n as u8]].concat(),
            )
            .unwrap();
        }
        hub.handle_frame(FRAME_PROXY_EOF, &1u64.to_be_bytes())
            .unwrap();
        assert!(!stream.is_closed());
        let OutMsg::Data(bytes) = inbox.recv() else {
            panic!()
        };
        assert_eq!(
            bytes,
            (0..PROXY_WINDOW).map(|n| n as u8).collect::<Vec<_>>()
        );
        assert!(matches!(inbox.recv(), OutMsg::Eof));
        assert!(!inbox.push(&[1]));
        let inbox = Inbox::new(PROXY_WINDOW);
        assert!(inbox.push(&[0; PROXY_WINDOW]));
        assert!(!inbox.push(&[1]));
        inbox.close();
        assert!(matches!(inbox.recv(), OutMsg::Close));
    }
    #[test]
    fn socks_banner_is_queued_before_ok_and_delivered_after_reply() {
        let sender = MuxSender::new();
        let hub = ProxyHub::new(sender.clone(), Arc::new(Stats::default()), true, false, 8);
        let local = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut app = TcpStream::connect(local.local_addr().unwrap()).unwrap();
        app.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let peer = local.accept().unwrap().0;
        let client = hub.clone();
        let handler = thread::spawn(move || client.handle_socks_client(peer));
        app.write_all(&[5, 1, 0, 5, 1, 0, 1, 127, 0, 0, 1, 0, 80])
            .unwrap();
        let open = sender.recv_next().unwrap();
        let id = &open[1..PROXY_HEADER];
        let stream = hub
            .get(StreamId::from_be_bytes(id.try_into().unwrap()))
            .unwrap();
        assert!(stream.out_tx.lock().unwrap().is_some());
        hub.handle_frame(FRAME_PROXY_OK, &[id, &[1, 127, 0, 0, 1, 0, 80]].concat())
            .unwrap();
        hub.handle_frame(FRAME_PROXY_DATA, &[id, b"hello"].concat())
            .unwrap();
        let mut response = [0; 17];
        app.read_exact(&mut response).unwrap();
        assert_eq!(&response[..12], &[5, 0, 5, 0, 0, 1, 127, 0, 0, 1, 0, 80]);
        assert_eq!(&response[12..], b"hello");
        handler.join().unwrap();
        hub.close_all();
        sender.close();
    }

    #[test]
    fn concurrent_open_frames_are_ordered_before_dial_results() {
        const N: usize = 8;
        let sender = MuxSender::new();
        let hub = ProxyHub::new(sender.clone(), Arc::new(Stats::default()), true, false, 8);
        let socket = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut clients = Vec::new();
        let mut handlers = Vec::new();
        let start = Arc::new(std::sync::Barrier::new(N));
        for _ in 0..N {
            let mut client = TcpStream::connect(socket.local_addr().unwrap()).unwrap();
            let peer = socket.accept().unwrap().0;
            client
                .write_all(&[5, 1, 0, 5, 1, 0, 1, 127, 0, 0, 1, 0, 80])
                .unwrap();
            clients.push(client);
            let hub = hub.clone();
            let start = start.clone();
            handlers.push(thread::spawn(move || {
                start.wait();
                hub.handle_socks_client(peer);
            }));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while sender.inner.0.lock().unwrap().high.len() < N {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        for i in 1..=N as StreamId {
            let frame = sender.recv_next().unwrap();
            assert_eq!(frame[0], FRAME_PROXY_OPEN);
            assert_eq!(&frame[1..PROXY_HEADER], &i.to_be_bytes());
        }
        hub.close_all();
        for handler in handlers {
            handler.join().unwrap();
        }
    }

    #[test]
    fn malformed_proxy_frames_never_change_a_live_stream() {
        let hub = ProxyHub::new(MuxSender::new(), Arc::new(Stats::default()), true, false, 8);
        let (id, stream, result) = hub.alloc_client_stream().unwrap();
        for (kind, body) in [
            (FRAME_PROXY_CLOSE, &[1][..]),
            (FRAME_PROXY_EOF, &[0]),
            (FRAME_PROXY_DATA, &[]),
            (FRAME_PROXY_ERR, &[]),
            (FRAME_PROXY_ERR, &[0]),
            (FRAME_PROXY_ERR, &[1, 2]),
            (FRAME_PROXY_OK, &[4, 1]),
            (FRAME_PROXY_WINDOW, &[0, 1]),
            (FRAME_PROXY_WINDOW, &[0; 4]),
            (FRAME_PROXY_WINDOW, &[255; 4]),
        ] {
            let payload = [&id.to_be_bytes()[..], body].concat();
            assert_eq!(
                hub.handle_frame(kind, &payload).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(!stream.is_closed());
            assert!(matches!(result.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }
        hub.close_all();
    }

    #[test]
    fn stream_ids_never_alias_late_completions() {
        let client = ProxyHub::new(MuxSender::new(), Arc::new(Stats::default()), true, false, 8);
        let server = ProxyHub::new(MuxSender::new(), Arc::new(Stats::default()), true, true, 8);
        client.inner.lock().unwrap().next_id = 65535;
        let (old, _, _) = client.alloc_client_stream().unwrap();
        let pending = server.register_server_stream(old).unwrap();
        client.remove_and_close(old, false);
        server.remove_and_close(old, false);
        assert!(pending.is_closed());
        let (new, current, _) = client.alloc_client_stream().unwrap();
        assert_eq!(new, 65536);
        let active = server.register_server_stream(new).unwrap();
        assert!(server.register_server_stream(old).is_none());
        server.remove_and_close(old, false);
        client
            .handle_frame(FRAME_PROXY_CLOSE, &old.to_be_bytes())
            .unwrap();
        assert!(!current.is_closed() && !active.is_closed());
        assert!(client.handle_frame(FRAME_PROXY_CLOSE, &[1, 2]).is_err());
        assert!(
            client
                .handle_frame(FRAME_PROXY_CLOSE, &[0; ID_BYTES])
                .is_err()
        );
        client.inner.lock().unwrap().next_id = StreamId::MAX;
        assert!(client.alloc_client_stream().is_none());
        assert!(server.register_server_stream(StreamId::MAX).is_none());
        server.close_all();
        client.close_all();
    }

    #[test]
    fn client_rejects_reverse_opens_even_with_proxy_enabled() {
        let sender = MuxSender::new();
        let hub = ProxyHub::new(sender.clone(), Arc::new(Stats::default()), true, false, 8);
        hub.handle_frame(FRAME_PROXY_OPEN, &1u64.to_be_bytes())
            .unwrap();
        assert_eq!(
            sender.recv_next().unwrap(),
            [FRAME_PROXY_ERR, 0, 0, 0, 0, 0, 0, 0, 1, 2]
        );
    }

    #[test]
    fn stop_unblocks_saturated_queue_and_releases_listener() {
        let sender = MuxSender::new();
        for _ in 0..HIGH_LIMIT {
            assert!(sender.send_term(b"x"));
        }
        let s = sender.clone();
        let producer = thread::spawn(move || s.send_term(b"extra"));
        sender.close();
        assert!(!producer.join().unwrap());
        let hub = ProxyHub::new(MuxSender::new(), Arc::new(Stats::default()), true, false, 8);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        hub.clone().serve_socks_listener(listener).unwrap();
        hub.close_all();
        assert!(hub.inner.lock().unwrap().listener.is_none());
        // Parallel PTY tests fork before exec. During that interval even a
        // CLOEXEC socket may still be referenced by the child on Linux.
        let deadline = Instant::now() + Duration::from_millis(200);
        loop {
            match TcpListener::bind(addr) {
                Ok(_) => break,
                Err(e)
                    if cfg!(target_os = "linux")
                        && e.kind() == io::ErrorKind::AddrInUse
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("listener {addr} not released: {e}"),
            }
        }
    }

    #[test]
    fn priority_orders_high_before_low_and_round_robins() {
        let sender = MuxSender::new();
        let stream = StreamHandle::new(Arc::default(), None);
        for (id, bytes) in [(1, b"a1"), (1, b"a2"), (2, b"b1")] {
            sender
                .enqueue_stream(id, &stream, FRAME_PROXY_DATA, bytes, STREAM_STALL)
                .unwrap();
        }
        assert!(sender.send_term(b"key"));
        assert_eq!(sender.recv_next().unwrap(), b"\x01key");
        assert_eq!(sender.recv_next().unwrap(), b"\x05\0\0\0\0\0\0\0\x01a1");
        assert_eq!(sender.recv_next().unwrap(), b"\x05\0\0\0\0\0\0\0\x02b1");
        assert_eq!(sender.recv_next().unwrap(), b"\x05\0\0\0\0\0\0\0\x01a2");
    }

    #[test]
    fn open_frame_parsing() {
        assert!(matches!(
            parse_open_body(&[1, 127, 0, 0, 1, 0x00, 0x50]).unwrap(),
            Target::V4(ip, 80) if ip == Ipv4Addr::LOCALHOST
        ));
        assert!(matches!(
            parse_open_body(&[3, 9, b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't', 0x01, 0xbb]).unwrap(),
            Target::Domain(h, 443) if h == "localhost"
        ));
        assert!(parse_open_body(&[3, 0, 0x00, 0x50]).is_err());
        assert!(parse_open_body(&[9, 1, 2, 3, 4]).is_err());
    }
}
