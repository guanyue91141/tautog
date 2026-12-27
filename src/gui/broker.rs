//! Local, authenticated, single-attachment control channel. No terminal
//! bytes, secrets or command results are placed in the rendezvous file.
use super::session::config_file;
use eframe::egui::Context;
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

pub type Response = Result<Value, String>;
// Private to the stdio adapter. Never use a model-supplied display name
// as proof that a returning caller was approved.
pub type AgentId = [u8; 32];
// Dropping the socket acknowledges revocation. Serialize that transition
// with the final enqueue so no unsent command survives the acknowledgement.
pub struct Lease(std::sync::Mutex<bool>);
impl Lease {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(std::sync::Mutex::new(true)))
    }
    pub fn valid(&self) -> bool {
        *self.0.lock().unwrap()
    }
    pub fn revoke(&self) {
        *self.0.lock().unwrap() = false
    }
    pub fn dispatch<T>(&self, deadline: Instant, send: impl FnOnce() -> T) -> Option<T> {
        let guard = self.0.lock().unwrap();
        if !*guard || Instant::now() >= deadline {
            return None;
        }
        let result = send();
        drop(guard);
        Some(result)
    }
}
pub struct Request {
    pub message: Message,
    pub live: Arc<Lease>,
    pub deadline: Instant,
    pub answer: SyncSender<Response>,
}
impl Request {
    pub fn valid(&self) -> bool {
        self.live.valid() && Instant::now() < self.deadline
    }
    pub fn reply(self, response: Response) {
        let _ = self.answer.try_send(response);
    }
    pub fn reject(self, reason: &str) {
        self.reply(Err(reason.to_owned()));
    }
}
#[derive(Deserialize)]
#[serde(tag = "op", deny_unknown_fields)]
pub enum Message {
    Join { pin: String, agent: AgentId },
    Status {},
    Run { command: String, deadline_ms: u64 },
}

pub struct Broker {
    pub inbox: Receiver<Request>,
    file: PathBuf,
    stop: Arc<AtomicBool>,
}
impl Drop for Broker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = fs::remove_file(&self.file);
    }
}

fn endpoint() -> io::Result<PathBuf> {
    let dir = config_file()
        .ok_or_else(|| io::Error::other("未找到用户目录"))?
        .with_file_name("ipc");
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(&dir)?;
    #[cfg(windows)]
    let id = unsafe {
        use windows_sys::Win32::System::{
            RemoteDesktop::ProcessIdToSessionId, Threading::GetCurrentProcessId,
        };
        let mut id = 0;
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut id) == 0 {
            return Err(io::Error::last_os_error());
        }
        id
    };
    #[cfg(unix)]
    let id = 0;
    Ok(dir.join(format!("desktop-{id}.json")))
}

impl Broker {
    pub fn listen(ctx: Context) -> io::Result<Self> {
        let addr = endpoint()?;
        Self::bind(addr, ctx)
    }
    fn bind(file: PathBuf, ctx: Context) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let key = rand::random::<[u8; 32]>();
        let info = json!({"version":3,"port":listener.local_addr()?.port(),"key":key});
        let tmp = file.with_extension(format!("{:016x}.tmp", rand::random::<u64>()));
        let mut opts = fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.create_new(true).write(true).open(&tmp)?;
        if let Err(e) = (|| {
            f.write_all(info.to_string().as_bytes())?;
            drop(f);
            fs::rename(&tmp, &file)
        })() {
            let _ = fs::remove_file(tmp);
            return Err(e);
        }
        let (tx, inbox) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let host = Self {
            inbox,
            file,
            stop: stop.clone(),
        };
        thread::Builder::new()
            .name("desktop-ipc".into())
            .spawn(move || {
                let occupied = Arc::new(AtomicBool::new(false));
                let workers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                while !stop.load(Ordering::Acquire) {
                    let Ok((socket, _)) = listener.accept() else {
                        thread::sleep(Duration::from_millis(80));
                        continue;
                    };
                    if workers.load(Ordering::Acquire) >= 4 {
                        thread::sleep(Duration::from_millis(25));
                        continue;
                    }
                    let (out, ctx, stop, busy, n) = (
                        tx.clone(),
                        ctx.clone(),
                        stop.clone(),
                        occupied.clone(),
                        workers.clone(),
                    );
                    n.fetch_add(1, Ordering::AcqRel);
                    thread::spawn(move || {
                        let _ = serve(socket, key, &out, &ctx, &stop, &busy);
                        n.fetch_sub(1, Ordering::AcqRel);
                    });
                }
            })?;
        Ok(host)
    }
}

fn mac(key: &[u8], role: u8, challenge: &[u8]) -> Hmac<Sha256> {
    let mut h = Hmac::new_from_slice(key).expect("HMAC key");
    h.update(&[role]);
    h.update(challenge);
    h
}
fn read_packet(
    socket: &mut BufReader<TcpStream>,
    stop: &AtomicBool,
    live: &Lease,
    joined: bool,
) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut limit = (!joined).then(|| Instant::now() + Duration::from_secs(4));
    loop {
        if stop.load(Ordering::Acquire) || !live.valid() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        if limit.is_some_and(|d| Instant::now() > d) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match socket.fill_buf() {
            Ok([]) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(data) => {
                limit.get_or_insert_with(|| Instant::now() + Duration::from_secs(3));
                let end = data.iter().position(|c| *c == b'\n');
                let len = end.unwrap_or(data.len());
                if out.len() + len > 32768 {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                out.extend_from_slice(&data[..len]);
                socket.consume(len + usize::from(end.is_some()));
                if end.is_some() {
                    return Ok(out);
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                thread::sleep(Duration::from_millis(15));
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}
fn respond(socket: &mut TcpStream, result: Response) -> io::Result<()> {
    let msg = match result {
        Ok(v) => json!({"ok":v}),
        Err(e) => json!({"error":e}),
    };
    socket.set_nonblocking(false)?;
    writeln!(socket, "{msg}")?;
    socket.set_nonblocking(true)
}
fn serve(
    mut socket: TcpStream,
    key: [u8; 32],
    out: &SyncSender<Request>,
    ctx: &Context,
    stop: &AtomicBool,
    busy: &AtomicBool,
) -> io::Result<()> {
    use std::io::Read;
    // Accepted sockets inherit nonblocking mode on Windows.
    socket.set_nonblocking(false)?;
    socket.set_write_timeout(Some(Duration::from_secs(3)))?;
    socket.set_read_timeout(Some(Duration::from_secs(3)))?;
    socket.set_nodelay(true)?;
    let mut challenge = [0; 64];
    socket.read_exact(&mut challenge[..32])?;
    challenge[32..].copy_from_slice(&rand::random::<[u8; 32]>());
    socket.write_all(&challenge[32..])?;
    socket.write_all(&mac(&key, 1, &challenge).finalize().into_bytes())?;
    let mut code = [0u8; 32];
    socket.read_exact(&mut code)?;
    if mac(&key, 2, &challenge).verify_slice(&code).is_err() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    socket.set_nonblocking(true)?;
    if busy.swap(true, Ordering::AcqRel) {
        return respond(&mut socket, Err("已有 Agent 正在使用客户端".into()));
    }
    let mut reader = BufReader::new(socket);
    let live = Lease::new();
    let result = (|| {
        let mut joined = false;
        loop {
            let packet = read_packet(&mut reader, stop, &live, joined)?;
            if !packet.starts_with(b"{") {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let message: Message = serde_json::from_slice(&packet)?;
            let now = Instant::now();
            if !live.valid() {
                return Ok(());
            }
            let deadline = match &message {
                Message::Status {} if joined => {
                    respond(reader.get_mut(), Ok(json!({"connected":true})))?;
                    continue;
                }
                Message::Join { pin, agent }
                    if !joined
                        && *agent != [0; 32]
                        && (pin.is_empty() || crate::parse_pin(pin.as_bytes()).is_ok()) =>
                {
                    now + Duration::from_secs(360)
                }
                Message::Run {
                    command,
                    deadline_ms,
                } if joined && super::console::valid_line(command) => {
                    let Ok(left) = (std::time::UNIX_EPOCH
                        .checked_add(Duration::from_millis(*deadline_ms))
                        .unwrap_or(std::time::UNIX_EPOCH))
                    .duration_since(std::time::SystemTime::now()) else {
                        return respond(reader.get_mut(), Err("排队命令已超时".into()));
                    };
                    if left > Duration::from_secs(45) {
                        return respond(reader.get_mut(), Err("无效的截止时间".into()));
                    }
                    now + left
                }
                _ => return respond(reader.get_mut(), Err("桌面请求参数无效".into())),
            };
            let (answer, wait) = mpsc::sync_channel(1);
            let req = Request {
                message,
                live: live.clone(),
                deadline,
                answer,
            };
            if out.try_send(req).is_err() {
                return respond(reader.get_mut(), Err("客户端繁忙".into()));
            }
            ctx.request_repaint();
            loop {
                if stop.load(Ordering::Acquire) || !live.valid() {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    live.revoke();
                    return respond(
                        reader.get_mut(),
                        Err("请求超时，已退出共享。已发送的命令可能仍在运行".into()),
                    );
                }
                match wait.try_recv() {
                    Ok(response) => {
                        let failed = response.is_err();
                        respond(reader.get_mut(), response)?;
                        if failed {
                            return Ok(());
                        }
                        joined = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                    Err(mpsc::TryRecvError::Empty) => {}
                }
                if !reader.buffer().is_empty() {
                    return Ok(());
                }
                match reader.get_ref().peek(&mut [0]) {
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                        ) =>
                    {
                        thread::sleep(Duration::from_millis(10))
                    }
                    _ => return Ok(()),
                }
            }
        }
    })();
    live.revoke();
    busy.store(false, Ordering::Release);
    ctx.request_repaint();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn revocation_fences_pending_dispatch() {
        let lease = Lease::new();
        lease.revoke();
        assert!(
            lease
                .dispatch(Instant::now() + Duration::from_secs(5), || panic!(
                    "late dispatch"
                ))
                .is_none()
        );
    }
    #[test]
    fn real_loopback_join_and_revoke() {
        use std::io::Read;
        let file = std::env::temp_dir().join(format!("tautog-{:016x}.json", rand::random::<u64>()));
        let host = Broker::bind(file.clone(), Context::default()).unwrap();
        let info: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        let key: [u8; 32] = serde_json::from_value(info["key"].clone()).unwrap();
        let mut conn =
            TcpStream::connect(("127.0.0.1", info["port"].as_u64().unwrap() as u16)).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        let mut pair = [1u8; 64];
        conn.write_all(&pair[..32]).unwrap();
        conn.read_exact(&mut pair[32..]).unwrap();
        let mut auth = [0; 32];
        conn.read_exact(&mut auth).unwrap();
        mac(&key, 1, &pair).verify_slice(&auth).unwrap();
        conn.write_all(&mac(&key, 2, &pair).finalize().into_bytes())
            .unwrap();
        let mut peer = BufReader::new(conn);
        writeln!(
            peer.get_mut(),
            "{}",
            json!({"op":"Join","pin":"012345","agent":vec![7u8;32]})
        )
        .unwrap();
        let req = host.inbox.recv_timeout(Duration::from_secs(4)).unwrap();
        assert!(matches!(&req.message,Message::Join{pin,agent} if pin=="012345" && *agent==[7;32]));
        let live = req.live.clone();
        req.reply(Ok(json!({"connected":true})));
        let mut row = String::new();
        peer.read_line(&mut row).unwrap();
        assert!(row.contains("connected"));
        let deadline = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 10000;
        writeln!(
            peer.get_mut(),
            "{}",
            json!({"op":"Run","command":"pwd","deadline_ms":deadline})
        )
        .unwrap();
        let cmd = host.inbox.recv_timeout(Duration::from_secs(4)).unwrap();
        assert!(Arc::ptr_eq(&live, &cmd.live));
        peer.get_mut().shutdown(std::net::Shutdown::Write).unwrap();
        let mut ack = Vec::new();
        peer.read_to_end(&mut ack).unwrap();
        assert!(!cmd.valid());
        drop(host);
        assert!(!file.exists());
    }
}
