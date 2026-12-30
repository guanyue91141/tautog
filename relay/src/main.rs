//! Path-gated byte relay. Hosts authenticate each other; this process only
//! routes a server name and then splices the two sockets.
use futures_util::{SinkExt, StreamExt};
use std::{collections::HashMap, sync::Arc};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot, Mutex},
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        handshake::server::{Request, Response},
        Message,
    },
    WebSocketStream,
};

const DEFAULT_PATH: &str = "/pJZpQdiRsQG4RdDB7iJr";
const SERVER: u8 = 1;
const CLIENT: u8 = 2;
const FIND: u8 = 3;
const OFFER: u8 = 4;
const SELECT: u8 = 5;
const BIND: u8 = 6;
const OK: u8 = 7;
const MAX_FRAME: usize = 256;

type Socket = WebSocketStream<TcpStream>;
type ReadHalf = futures_util::stream::SplitStream<Socket>;
type WriteHalf = futures_util::stream::SplitSink<Socket, Message>;

struct Frame {
    typ: u8,
    payload: Vec<u8>,
}

struct Reader {
    inner: ReadHalf,
    buf: Vec<u8>,
}

impl Reader {
    async fn frame(&mut self) -> Result<Frame, String> {
        loop {
            if self.buf.len() >= 3 {
                let n = u16::from_be_bytes([self.buf[1], self.buf[2]]) as usize;
                if n > MAX_FRAME {
                    return Err("帧过长".into());
                }
                if self.buf.len() >= 3 + n {
                    let typ = self.buf[0];
                    let payload = self.buf[3..3 + n].to_vec();
                    self.buf.drain(..3 + n);
                    return Ok(Frame { typ, payload });
                }
            }
            match self.inner.next().await {
                Some(Ok(Message::Binary(bytes))) => self.buf.extend_from_slice(&bytes),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(_))) | None => return Err("连接已关闭".into()),
                Some(Ok(_)) => return Err("只接受二进制帧".into()),
                Some(Err(err)) => return Err(err.to_string()),
            }
        }
    }
}

struct Halves {
    reader: Reader,
    writer: WriteHalf,
}

enum ToServer {
    Find(Vec<u8>),
    Bind(oneshot::Sender<Halves>),
}

enum ToClient {
    Offer(String),
}

struct Slot {
    generation: u64,
    tx: mpsc::Sender<ToServer>,
}

struct App {
    path: String,
    servers: Mutex<HashMap<String, Slot>>,
    clients: Mutex<HashMap<u64, mpsc::Sender<ToClient>>>,
}

fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len()) && name.chars().all(|c| !c.is_control())
}

async fn write_frame(writer: &mut WriteHalf, typ: u8, payload: &[u8]) -> Result<(), String> {
    if payload.len() > MAX_FRAME {
        return Err("帧过长".into());
    }
    let mut body = Vec::with_capacity(3 + payload.len());
    body.push(typ);
    body.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    body.extend_from_slice(payload);
    writer
        .send(Message::Binary(body.into()))
        .await
        .map_err(|err| err.to_string())
}

#[tokio::main]
async fn main() {
    let path = std::env::var("TAUTOG_PATH").unwrap_or_else(|_| DEFAULT_PATH.to_string());
    let path = if path.starts_with('/') {
        path
    } else {
        format!("/{path}")
    };
    let listen = std::env::var("TAUTOG_LISTEN").unwrap_or_else(|_| "0.0.0.0:8080".into());
    let listener = TcpListener::bind(&listen)
        .await
        .unwrap_or_else(|err| panic!("无法监听 {listen}：{err}"));
    let app = Arc::new(App {
        path,
        servers: Mutex::new(HashMap::new()),
        clients: Mutex::new(HashMap::new()),
    });
    eprintln!("tautog-relay listening");
    if let Err(err) = run(listener, app).await {
        eprintln!("relay stopped: {err}");
    }
}

async fn run(listener: TcpListener, app: Arc<App>) -> Result<(), String> {
    loop {
        let (sock, _) = listener.accept().await.map_err(|err| err.to_string())?;
        let app = app.clone();
        tokio::spawn(async move {
            let _ = handle(sock, app).await;
        });
    }
}

async fn handle(sock: TcpStream, app: Arc<App>) -> Result<(), String> {
    let path = app.path.clone();
    let ws = accept_hdr_async(sock, |req: &Request, response: Response| {
        if req.uri().path() == path {
            Ok(response)
        } else {
            Err(Response::builder().status(404).body(None).unwrap())
        }
    })
    .await
    .map_err(|err| err.to_string())?;
    let (writer, reader) = ws.split();
    let mut reader = Reader {
        inner: reader,
        buf: Vec::new(),
    };
    let first = reader.frame().await?;
    match first.typ {
        SERVER => serve(app, first.payload, reader, writer).await,
        CLIENT => client(app, reader, writer).await,
        _ => Err("未知连接角色".into()),
    }
}

async fn serve(
    app: Arc<App>,
    name: Vec<u8>,
    mut reader: Reader,
    mut writer: WriteHalf,
) -> Result<(), String> {
    let name = String::from_utf8(name).map_err(|_| "名称无效".to_string())?;
    if !valid_name(&name) {
        return Err("名称无效".into());
    }
    let (tx, mut rx) = mpsc::channel(16);
    let generation = rand_id();
    app.servers.lock().await.insert(
        name.clone(),
        Slot {
            generation,
            tx,
        },
    );
    write_frame(&mut writer, OK, &[]).await?;
    let mut bind_back = None;
    let ended = loop {
        tokio::select! {
            frame = reader.frame() => {
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(err) => break Err(err),
                };
                if frame.typ != OFFER || frame.payload.len() < 8 {
                    continue;
                }
                let mut cid = [0; 8];
                cid.copy_from_slice(&frame.payload[..8]);
                let cid = u64::from_be_bytes(cid);
                let offered = match String::from_utf8(frame.payload[8..].to_vec()) {
                    Ok(value) => value,
                    Err(_) => continue,
                };
                if offered != name {
                    continue;
                }
                if let Some(client) = app.clients.lock().await.get(&cid).cloned() {
                    let _ = client.send(ToClient::Offer(name.clone())).await;
                }
            }
            cmd = rx.recv() => match cmd {
                Some(ToServer::Find(payload)) => {
                    if write_frame(&mut writer, FIND, &payload).await.is_err() {
                        break Err("写入发现请求失败".into());
                    }
                }
                Some(ToServer::Bind(back)) => {
                    if write_frame(&mut writer, BIND, &[]).await.is_err() {
                        break Err("写入绑定失败".into());
                    }
                    bind_back = Some(back);
                    break Ok(());
                }
                None => break Err("服务端登记已结束".into()),
            }
        }
    };
    {
        let mut servers = app.servers.lock().await;
        if servers
            .get(&name)
            .is_some_and(|slot| slot.generation == generation)
        {
            servers.remove(&name);
        }
    }
    if let Some(back) = bind_back {
        let _ = back.send(Halves { reader, writer });
    }
    ended
}

async fn client(
    app: Arc<App>,
    mut reader: Reader,
    mut writer: WriteHalf,
) -> Result<(), String> {
    let cid = rand_id();
    let (tx, mut rx) = mpsc::channel(16);
    app.clients.lock().await.insert(cid, tx);
    write_frame(&mut writer, OK, &[]).await?;
    let mut offered = std::collections::HashSet::new();
    let mut bind_server = None;
    let ended = loop {
        tokio::select! {
            frame = reader.frame() => {
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(err) => break Err(err),
                };
                match frame.typ {
                    FIND if frame.payload.len() == 128 => {
                        let mut payload = Vec::with_capacity(136);
                        payload.extend_from_slice(&cid.to_be_bytes());
                        payload.extend_from_slice(&frame.payload);
                        let servers: Vec<_> = app
                            .servers
                            .lock()
                            .await
                            .values()
                            .map(|slot| slot.tx.clone())
                            .collect();
                        for server in servers {
                            let _ = server.send(ToServer::Find(payload.clone())).await;
                        }
                    }
                    SELECT => {
                        let name = String::from_utf8(frame.payload).unwrap_or_default();
                        if !offered.contains(&name) {
                            continue;
                        }
                        let Some(server) = app.servers.lock().await.get(&name).map(|slot| slot.tx.clone()) else {
                            continue;
                        };
                        let (back_tx, back_rx) = oneshot::channel();
                        if server.send(ToServer::Bind(back_tx)).await.is_err() {
                            continue;
                        }
                        bind_server = Some(back_rx);
                        break Ok(());
                    }
                    _ => {}
                }
            }
            cmd = rx.recv() => match cmd {
                Some(ToClient::Offer(name)) => {
                    offered.insert(name.clone());
                    if write_frame(&mut writer, OFFER, name.as_bytes()).await.is_err() {
                        break Err("写入主机列表失败".into());
                    }
                }
                None => break Err("客户端通道已关闭".into()),
            }
        }
    };
    app.clients.lock().await.remove(&cid);
    if let Some(back_rx) = bind_server {
        let server = back_rx.await.map_err(|_| "服务端未完成绑定".to_string())?;
        write_frame(&mut writer, BIND, &[]).await?;
        splice(server, Halves { reader, writer }).await;
    }
    ended
}

fn rand_id() -> u64 {
    let mut bytes = [0; 8];
    getrandom::getrandom(&mut bytes).expect("系统随机数不可用");
    u64::from_be_bytes(bytes)
}

async fn splice(server: Halves, client: Halves) {
    let mut server_read = server.reader;
    let mut server_write = server.writer;
    let mut client_read = client.reader;
    let mut client_write = client.writer;
    if !server_read.buf.is_empty() {
        let _ = client_write
            .send(Message::Binary(std::mem::take(&mut server_read.buf).into()))
            .await;
    }
    if !client_read.buf.is_empty() {
        let _ = server_write
            .send(Message::Binary(std::mem::take(&mut client_read.buf).into()))
            .await;
    }
    loop {
        tokio::select! {
            msg = server_read.inner.next() => {
                if forward(msg, &mut client_write).await.is_err() {
                    break;
                }
            }
            msg = client_read.inner.next() => {
                if forward(msg, &mut server_write).await.is_err() {
                    break;
                }
            }
        }
    }
}

async fn forward(msg: Option<Result<Message, tokio_tungstenite::tungstenite::Error>>, writer: &mut WriteHalf) -> Result<(), ()> {
    match msg {
        Some(Ok(Message::Binary(bytes))) if !bytes.is_empty() => {
            writer.send(Message::Binary(bytes)).await.map_err(|_| ())
        }
        Some(Ok(Message::Ping(_) | Message::Pong(_))) => Ok(()),
        _ => Err(()),
    }
}
