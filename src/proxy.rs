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

const MAX_STREAMS: usize = 32;
const HIGH_LIMIT: usize = 128;
const LOW_LIMIT: usize = 512;

const INITIAL_WINDOW: usize = 32 * 1024;
const WINDOW_STEP: usize = 16 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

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

struct QueueInner {
    closed: bool,
    finishing: Option<u8>,
    term_credit: usize,
    pending_credit: usize,
    high: VecDeque<Vec<u8>>,
    low: HashMap<u16, VecDeque<Vec<u8>>>,
    order: VecDeque<u16>,
}

impl QueueInner {
    fn seal(&mut self, kind: u8) {
        self.finishing = Some(kind);
        self.high.clear();
        self.low.clear();
        self.order.clear();
        self.pending_credit = 0;
        self.high.push_back(vec![kind]);
    }
}

/// Priority scheduler: terminal data and proxy control frames always drain before proxy data chunks.
/// Proxy data chunks are scheduled round-robin across active streams so no single stream starves others.
#[derive(Clone)]
pub struct MuxSender {
    // Input closes at shell EOF, independently of the final output drain.
    pty: Arc<Inbox>,
    inner: Arc<(Mutex<QueueInner>, Condvar)>,
}

impl MuxSender {
    pub fn new() -> Self {
        Self {
            pty: Arc::new(Inbox::default()),
            inner: Arc::new((
                Mutex::new(QueueInner {
                    closed: false,
                    finishing: None,
                    term_credit: INITIAL_WINDOW,
                    pending_credit: 0,
                    high: VecDeque::new(),
                    low: HashMap::new(),
                    order: VecDeque::new(),
                }),
                Condvar::new(),
            )),
        }
    }

    pub fn send_high(&self, frame: Vec<u8>) -> bool {
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap();
        while !q.closed && q.finishing.is_none() && q.high.len() >= HIGH_LIMIT {
            q = cv.wait(q).unwrap();
        }
        if q.closed || q.finishing.is_some() {
            return false;
        }
        q.high.push_back(frame);
        cv.notify_all();
        true
    }

    // Each direction has its own byte window. Credit returns bypass the
    // data queue so two saturated producers cannot block one another.
    pub fn consumed(&self, bytes: usize) -> bool {
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap();
        if q.closed || q.finishing.is_some() {
            return false;
        }
        if bytes == 0 || bytes > INITIAL_WINDOW - q.pending_credit {
            return false;
        }
        q.pending_credit += bytes;
        cv.notify_all();
        true
    }

    pub fn return_credit(&self, bytes: usize) -> bool {
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap();
        if bytes == 0 || bytes > INITIAL_WINDOW - q.term_credit {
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
        if data.is_empty() || data.len() > INITIAL_WINDOW {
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
        let mut q = self.wait_terminal(INITIAL_WINDOW, Some(stall))?;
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

    pub fn send_proxy_data(&self, id: u16, data: &[u8]) -> bool {
        let mut frame = Vec::with_capacity(3 + data.len());
        frame.push(FRAME_PROXY_DATA);
        frame.extend_from_slice(&id.to_be_bytes());
        frame.extend_from_slice(data);
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap();
        while !q.closed
            && q.finishing.is_none()
            && q.low.values().map(VecDeque::len).sum::<usize>() >= LOW_LIMIT
        {
            q = cv.wait(q).unwrap();
        }
        if q.closed || q.finishing.is_some() {
            return false;
        }
        let entry = q.low.entry(id).or_default();
        let was_empty = entry.is_empty();
        entry.push_back(frame);
        if was_empty {
            q.order.push_back(id);
        }
        cv.notify_all();
        true
    }

    pub fn send_ctrl(&self, kind: u8, id: u16) -> bool {
        let mut frame = Vec::with_capacity(3);
        frame.push(kind);
        frame.extend_from_slice(&id.to_be_bytes());
        self.send_high(frame)
    }

    /// Queue EOF behind pending data frames for the same stream so clean half-close never truncates data.
    pub fn send_eof(&self, id: u16) -> bool {
        let mut frame = Vec::with_capacity(3);
        frame.push(FRAME_PROXY_EOF);
        frame.extend_from_slice(&id.to_be_bytes());
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap();
        while !q.closed
            && q.finishing.is_none()
            && q.low.values().map(VecDeque::len).sum::<usize>() >= LOW_LIMIT
        {
            q = cv.wait(q).unwrap();
        }
        if q.closed || q.finishing.is_some() {
            return false;
        }
        let entry = q.low.entry(id).or_default();
        let was_empty = entry.is_empty();
        entry.push_back(frame);
        if was_empty {
            q.order.push_back(id);
        }
        cv.notify_all();
        true
    }

    pub fn send_err(&self, id: u16, rep: u8) -> bool {
        let [hi, lo] = id.to_be_bytes();
        self.send_high(vec![FRAME_PROXY_ERR, hi, lo, rep])
    }

    pub fn send_ok(&self, id: u16, bound: &[u8]) -> bool {
        let mut frame = Vec::with_capacity(3 + bound.len());
        frame.push(FRAME_PROXY_OK);
        frame.extend_from_slice(&id.to_be_bytes());
        frame.extend_from_slice(bound);
        self.send_high(frame)
    }

    pub fn send_window(&self, id: u16, credit: u32) -> bool {
        let mut frame = Vec::with_capacity(7);
        frame.push(FRAME_PROXY_WINDOW);
        frame.extend_from_slice(&id.to_be_bytes());
        frame.extend_from_slice(&credit.to_be_bytes());
        self.send_high(frame)
    }

    pub fn drop_stream(&self, id: u16) {
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap();
        q.low.remove(&id);
        cv.notify_all();
        q.order.retain(|x| *x != id);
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
#[derive(Default)]
struct Inbox {
    state: Mutex<InboxState>,
    changed: Condvar,
}
impl Inbox {
    fn push(&self, data: &[u8]) -> bool {
        let mut q = self.state.lock().unwrap();
        if q.closed || q.eof || data.len() > INITIAL_WINDOW - q.bytes.len() {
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
                    credit: INITIAL_WINDOW,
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
        w.credit = w.credit.saturating_add(n).min(INITIAL_WINDOW);
        cv.notify_all();
    }

    fn take_credit(&self, want: usize) -> Option<usize> {
        let (lock, cv) = &self.window;
        let mut w = lock.lock().unwrap();
        while w.credit == 0 && !w.closed {
            w = cv.wait(w).unwrap();
        }
        if w.closed {
            return None;
        }
        let grant = want.min(w.credit);
        w.credit -= grant;
        Some(grant)
    }

    fn attach_tcp(&self, tcp: TcpStream) -> Option<(Arc<Inbox>, Arc<TcpStream>)> {
        if self.is_closed() {
            let _ = tcp.shutdown(Shutdown::Both);
            return None;
        }
        let shared = Arc::new(tcp);
        let rx = Arc::new(Inbox::default());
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
    next_id: u16,
    streams: HashMap<u16, Arc<StreamHandle>>,
}

#[derive(Clone)]
pub struct ProxyHub {
    inner: Arc<Mutex<HubInner>>,
    sender: MuxSender,
    pub(crate) stats: Arc<Stats>,
    allow_proxy: bool,
    server: bool,
    proxy_chunk: usize,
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
        let proxy_chunk = ((kib as usize) * 1024).clamp(512, 2048);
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
        }
    }

    fn alloc_client_stream(&self) -> Option<(u16, Arc<StreamHandle>, mpsc::Receiver<OpenResult>)> {
        let mut h = self.inner.lock().unwrap();
        if h.closed || h.streams.len() >= MAX_STREAMS {
            return None;
        }
        for _ in 0..u16::MAX {
            let id = h.next_id;
            h.next_id = h.next_id.wrapping_add(1).max(1);
            if id != 0 && !h.streams.contains_key(&id) {
                let (tx, rx) = mpsc::channel();
                let handle = StreamHandle::new(self.stats.clone(), Some(tx));
                h.streams.insert(id, handle.clone());
                self.stats.active.fetch_add(1, Ordering::Relaxed);
                self.stats.total.fetch_add(1, Ordering::Relaxed);
                return Some((id, handle, rx));
            }
        }
        None
    }

    fn register_server_stream(&self, id: u16) -> Option<Arc<StreamHandle>> {
        let mut h = self.inner.lock().unwrap();
        if h.closed || h.streams.len() >= MAX_STREAMS || h.streams.contains_key(&id) {
            return None;
        }
        let handle = StreamHandle::new(self.stats.clone(), None);
        h.streams.insert(id, handle.clone());
        self.stats.active.fetch_add(1, Ordering::Relaxed);
        self.stats.total.fetch_add(1, Ordering::Relaxed);
        Some(handle)
    }

    fn get(&self, id: u16) -> Option<Arc<StreamHandle>> {
        self.inner.lock().unwrap().streams.get(&id).cloned()
    }

    fn remove_and_close(&self, id: u16, notify_peer: bool) {
        self.remove_stream(id, notify_peer, true);
    }

    fn remove_stream(&self, id: u16, notify_peer: bool, drop_queued: bool) {
        let removed = self.inner.lock().unwrap().streams.remove(&id);
        if let Some(s) = removed {
            if drop_queued {
                self.sender.drop_stream(id);
            }
            if notify_peer {
                self.sender.send_ctrl(FRAME_PROXY_CLOSE, id);
            }
            s.close_local();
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
            self.sender.drop_stream(id);
            s.close_local();
        }
    }

    pub fn handle_frame(&self, kind: u8, payload: &[u8]) {
        if payload.len() < 2 {
            return;
        }
        let id = u16::from_be_bytes([payload[0], payload[1]]);
        let body = &payload[2..];
        match kind {
            FRAME_PROXY_OPEN => self.on_open(id, body),
            FRAME_PROXY_OK => {
                if let Some(s) = self.get(id)
                    && let Some(tx) = s.open_tx.lock().unwrap().take()
                {
                    let _ = tx.send(OpenResult::Ok(body.to_vec()));
                }
            }
            FRAME_PROXY_ERR => {
                let rep = body.first().copied().unwrap_or(0x01);
                if let Some(s) = self.get(id) {
                    if let Some(tx) = s.open_tx.lock().unwrap().take() {
                        let _ = tx.send(OpenResult::Err(rep));
                    } else {
                        self.remove_and_close(id, false);
                    }
                }
            }
            FRAME_PROXY_DATA => {
                if body.is_empty() {
                    return;
                }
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
                        self.remove_and_close(id, true);
                    }
                }
            }
            FRAME_PROXY_EOF => {
                if let Some(s) = self.get(id) {
                    let delivered = s
                        .out_tx
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|tx| tx.push(&[]));
                    if !delivered {
                        self.remove_and_close(id, true);
                    }
                }
            }
            FRAME_PROXY_CLOSE => {
                self.remove_and_close(id, false);
            }
            FRAME_PROXY_WINDOW => {
                if body.len() == 4
                    && let Some(s) = self.get(id)
                {
                    let credit = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
                    s.add_credit(credit);
                }
            }
            _ => {}
        }
    }

    fn on_open(&self, id: u16, body: &[u8]) {
        if !self.server || !self.allow_proxy {
            self.sender.send_err(id, 0x02);
            return;
        }
        let Ok(target) = parse_open_body(body) else {
            self.sender.send_err(id, 0x08);
            return;
        };
        let Some(handle) = self.register_server_stream(id) else {
            self.sender.send_err(id, 0x01);
            return;
        };
        let hub = self.clone();
        thread::spawn(move || {
            let result = dial_target(&target, &handle);
            let tcp = match result {
                Ok(t) => t,
                Err(rep) => {
                    hub.sender.send_err(id, rep);
                    hub.remove_and_close(id, false);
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
                hub.sender.send_err(id, 0x01);
                hub.remove_and_close(id, false);
                return;
            };
            if !hub.sender.send_ok(id, &bound) {
                hub.remove_and_close(id, false);
                return;
            }
            eprintln!("代理连接 #{id}  {}", target.display());
            hub.spawn_bridge_threads(id, handle, out_rx, shared_tcp);
        });
    }

    fn spawn_bridge_threads(
        &self,
        id: u16,
        handle: Arc<StreamHandle>,
        out_rx: Arc<Inbox>,
        shared_tcp: Arc<TcpStream>,
    ) {
        let hub_w = self.clone();
        let h_w = handle.clone();
        let writer_tcp = shared_tcp.clone();
        thread::spawn(move || {
            let mut consumed = 0usize;
            loop {
                match out_rx.recv() {
                    OutMsg::Data(data) => {
                        if (&*writer_tcp).write_all(&data).is_err() {
                            hub_w.remove_and_close(id, true);
                            return;
                        }
                        consumed += data.len();
                        if consumed >= WINDOW_STEP {
                            if !hub_w.sender.send_window(id, consumed as u32) {
                                hub_w.remove_and_close(id, false);
                                return;
                            }
                            consumed = 0;
                        }
                    }
                    OutMsg::Eof => {
                        let _ = writer_tcp.shutdown(Shutdown::Write);
                        if h_w.mark_eof(EOF_REMOTE_WRITE) {
                            // Keep already-queued outbound DATA/EOF frames for clean half-close drain.
                            hub_w.remove_stream(id, false, false);
                        }
                        break;
                    }
                    OutMsg::Close => break,
                }
            }
        });

        let hub_r = self.clone();
        let chunk = self.proxy_chunk;
        let reader_tcp = shared_tcp;
        thread::spawn(move || {
            let mut buf = vec![0u8; chunk];
            while let Some(allow) = handle.take_credit(chunk) {
                match (&*reader_tcp).read(&mut buf[..allow]) {
                    Ok(0) => {
                        handle.add_credit(allow);
                        let _ = hub_r.sender.send_eof(id);
                        if handle.mark_eof(EOF_LOCAL_READ) {
                            // Keep already-queued outbound DATA/EOF frames for clean half-close drain.
                            hub_r.remove_stream(id, false, false);
                        }
                        break;
                    }
                    Ok(n) => {
                        if n < allow {
                            handle.add_credit(allow - n);
                        }
                        if !hub_r.sender.send_proxy_data(id, &buf[..n]) {
                            hub_r.remove_and_close(id, false);
                            break;
                        }
                        hub_r.stats.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                        handle.add_credit(allow);
                        continue;
                    }
                    Err(_) => {
                        hub_r.remove_and_close(id, true);
                        break;
                    }
                }
            }
        });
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
        let Some((id, handle, open_rx)) = self.alloc_client_stream() else {
            let _ = socks_reply(&mut client, 0x01, &[1, 0, 0, 0, 0, 0, 0]);
            return;
        };
        let Some((out_rx, shared_tcp)) = handle.attach_tcp(client) else {
            self.remove_and_close(id, false);
            return;
        };
        let mut client = &*shared_tcp;
        let mut open_frame = Vec::with_capacity(3 + addr_body.len());
        open_frame.push(FRAME_PROXY_OPEN);
        open_frame.extend_from_slice(&id.to_be_bytes());
        open_frame.extend_from_slice(&addr_body);
        if !self.sender.send_high(open_frame) {
            self.remove_and_close(id, false);
            let _ = socks_reply(&mut client, 0x01, &[1, 0, 0, 0, 0, 0, 0]);
            return;
        }

        // 4. Wait for remote dial result
        match open_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(OpenResult::Ok(bound)) => {
                let bound = if is_valid_bound(&bound) {
                    bound.as_slice()
                } else {
                    &[1, 0, 0, 0, 0, 0, 0]
                };
                if socks_reply(&mut client, 0x00, bound).is_err() {
                    self.remove_and_close(id, true);
                    return;
                }
                let _ = client.set_read_timeout(None);
                let _ = client.set_write_timeout(None);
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
    fn terminal_input_credit_is_bounded_and_stop_wakes_senders() {
        let sender = MuxSender::new();
        for _ in 0..32 {
            assert!(sender.send_term(&[0; 1024]));
        }
        assert!(!sender.return_credit(INITIAL_WINDOW + 1));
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
        let inbox = Arc::new(Inbox::default());
        *stream.out_tx.lock().unwrap() = Some(inbox.clone());
        for n in 0..INITIAL_WINDOW {
            hub.handle_frame(FRAME_PROXY_DATA, &[0, 1, n as u8]);
        }
        hub.handle_frame(FRAME_PROXY_EOF, &[0, 1]);
        assert!(!stream.is_closed());
        let OutMsg::Data(bytes) = inbox.recv() else {
            panic!()
        };
        assert_eq!(
            bytes,
            (0..INITIAL_WINDOW).map(|n| n as u8).collect::<Vec<_>>()
        );
        assert!(matches!(inbox.recv(), OutMsg::Eof));
        assert!(!inbox.push(&[1]));
        let inbox = Inbox::default();
        assert!(inbox.push(&[0; INITIAL_WINDOW]));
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
        let id = &open[1..3];
        let stream = hub.get(u16::from_be_bytes([id[0], id[1]])).unwrap();
        assert!(stream.out_tx.lock().unwrap().is_some());
        hub.handle_frame(FRAME_PROXY_OK, &[id, &[1, 127, 0, 0, 1, 0, 80]].concat());
        hub.handle_frame(FRAME_PROXY_DATA, &[id, b"hello"].concat());
        let mut response = [0; 17];
        app.read_exact(&mut response).unwrap();
        assert_eq!(&response[..12], &[5, 0, 5, 0, 0, 1, 127, 0, 0, 1, 0, 80]);
        assert_eq!(&response[12..], b"hello");
        handler.join().unwrap();
        hub.close_all();
        sender.close();
    }

    #[test]
    fn client_rejects_reverse_opens_even_with_proxy_enabled() {
        let sender = MuxSender::new();
        let hub = ProxyHub::new(sender.clone(), Arc::new(Stats::default()), true, false, 8);
        hub.handle_frame(FRAME_PROXY_OPEN, &[0, 1]);
        assert_eq!(sender.recv_next().unwrap(), [FRAME_PROXY_ERR, 0, 1, 2]);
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
        assert!(TcpListener::bind(addr).is_ok());
    }

    #[test]
    fn priority_orders_high_before_low_and_round_robins() {
        let sender = MuxSender::new();
        assert!(sender.send_proxy_data(1, b"a1"));
        assert!(sender.send_proxy_data(1, b"a2"));
        assert!(sender.send_proxy_data(2, b"b1"));
        assert!(sender.send_term(b"key"));
        assert_eq!(sender.recv_next().unwrap(), b"\x01key");
        assert_eq!(sender.recv_next().unwrap(), b"\x05\x00\x01a1");
        assert_eq!(sender.recv_next().unwrap(), b"\x05\x00\x02b1");
        assert_eq!(sender.recv_next().unwrap(), b"\x05\x00\x01a2");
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
