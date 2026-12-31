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

pub const DEFAULT_PATH: &str = "/pJZpQdiRsQG4RdDB7iJr";
#[cfg(test)]
mod tests;
const SERVER: u8 = 1;
const CLIENT: u8 = 2;
const FIND: u8 = 3;
const OFFER: u8 = 4;
const SELECT: u8 = 5;
const BIND: u8 = 6;
const OK: u8 = 7;
const MAX_FRAME: usize = 256;
const REGISTRATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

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
    Offer(String, u64),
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
    (1..=32).contains(&name.len())
        && !name.trim().is_empty()
        && name.chars().all(|c| !c.is_control())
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

pub async fn run(listener: TcpListener, path: String) -> Result<(), String> {
    if !path.starts_with('/')
        || !path
            .bytes()
            .all(|c| c.is_ascii_graphic() && !matches!(c, b'?' | b'#'))
    {
        return Err("TAUTOG_PATH 应为以 / 开头的路径，不含查询参数或片段".into());
    }
    let bound = listener.local_addr().map_err(|err| err.to_string())?;
    eprintln!("tautog-relay listening on {bound}");
    let app = Arc::new(App {
        path,
        servers: Mutex::new(HashMap::new()),
        clients: Mutex::new(HashMap::new()),
    });
    loop {
        let (sock, _) = listener.accept().await.map_err(|err| err.to_string())?;
        let app = app.clone();
        tokio::spawn(async move {
            let _ = handle(sock, app).await;
        });
    }
}

async fn handle(sock: TcpStream, app: Arc<App>) -> Result<(), String> {
    // A board can lose Wi-Fi between the upgrade and the first USB write.
    // Keep a single deadline across the upgrade and all role frame fragments.
    let (first, Halves { reader, writer }) =
        tokio::time::timeout(REGISTRATION_TIMEOUT, read_registration(sock, &app.path))
            .await
            .map_err(|_| "等待中继登记超时")??;
    match first.typ {
        SERVER => serve(app, first.payload, reader, writer).await,
        CLIENT if first.payload.is_empty() => client(app, reader, writer).await,
        _ => Err("未知连接角色".into()),
    }
}

async fn read_registration(sock: TcpStream, path: &str) -> Result<(Frame, Halves), String> {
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
    Ok((reader.frame().await?, Halves { reader, writer }))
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
    app.servers
        .lock()
        .await
        .insert(name.clone(), Slot { generation, tx });
    if let Err(error) = write_frame(&mut writer, OK, &[]).await {
        remove_server(&app, &name, generation).await;
        return Err(error);
    }
    let mut bind_back = None;
    let ended = loop {
        tokio::select! {
            frame = reader.frame() => {
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(err) => break Err(err),
                };
                if frame.typ != OFFER || frame.payload.len() < 8 || frame.payload[8..] != *name.as_bytes() {
                    break Err("主机响应无效".into());
                }
                let mut cid = [0; 8];
                cid.copy_from_slice(&frame.payload[..8]);
                let cid = u64::from_be_bytes(cid);
                let target = app.clients.lock().await.get(&cid).cloned();
                if let Some(client) = target {
                    let _ = client.send(ToClient::Offer(name.clone(),generation)).await;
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
    // Release any competing SELECT immediately, before waiting for the winner's ACK.
    drop(rx);
    remove_server(&app, &name, generation).await;
    if let Some(back) = bind_back {
        // A second client may have sent FIND before the first SELECT. Wait for
        // the server to finish those offers before splicing the raw byte stream.
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let frame = reader.frame().await?;
                match frame.typ {
                    OK if frame.payload.is_empty() => return Ok::<(), String>(()),
                    OFFER if frame.payload.len() >= 8 && frame.payload[8..] == *name.as_bytes() => {
                        continue
                    }
                    _ => return Err("服务端绑定确认无效".into()),
                }
            }
        })
        .await
        .map_err(|_| "服务端绑定确认超时")??;
        let _ = back.send(Halves { reader, writer });
    }
    ended
}

async fn remove_server(app: &App, name: &str, generation: u64) {
    let mut servers = app.servers.lock().await;
    if servers
        .get(name)
        .is_some_and(|slot| slot.generation == generation)
    {
        servers.remove(name);
    }
}

async fn client(app: Arc<App>, mut reader: Reader, mut writer: WriteHalf) -> Result<(), String> {
    let cid = rand_id();
    write_frame(&mut writer, OK, &[]).await?;
    let (tx, mut rx) = mpsc::channel(16);
    app.clients.lock().await.insert(cid, tx);
    let mut offered = HashMap::new();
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
                            // A quiet server must not hold up discovery of the others.
                            let _ = server.try_send(ToServer::Find(payload.clone()));
                        }
                    }
                    SELECT => {
                        let name = String::from_utf8(frame.payload).unwrap_or_default();
                        let Some(server) = app.servers.lock().await.get(&name)
                            .filter(|slot| offered.get(&name)==Some(&slot.generation))
                            .map(|slot| slot.tx.clone()) else {
                            break Err("请选择本次发现的在线主机".into());
                        };
                        let (back_tx, back_rx) = oneshot::channel();
                        if server.try_send(ToServer::Bind(back_tx)).is_err() {
                            break Err("服务端忙，请刷新重试".into());
                        }
                        bind_server = Some(back_rx);
                        break Ok(());
                    }
                    _ => break Err("客户端控制帧无效".into()),
                }
            }
            cmd = rx.recv() => match cmd {
                Some(ToClient::Offer(name,generation)) => {
                    offered.insert(name.clone(),generation);
                    if write_frame(&mut writer, OFFER, name.as_bytes()).await.is_err() {
                        break Err("写入主机列表失败".into());
                    }
                }
                None => break Err("客户端通道已关闭".into()),
            }
        }
    };
    // Wake offer senders even if the 16-slot queue filled while SELECT arrived.
    // The chosen server may itself be one of the blocked senders.
    drop(rx);
    app.clients.lock().await.remove(&cid);
    if let Some(back_rx) = bind_server {
        let server = tokio::time::timeout(std::time::Duration::from_secs(10), back_rx)
            .await
            .map_err(|_| "等待服务端绑定超时")?
            .map_err(|_| "服务端未完成绑定")?;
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
    tokio::select! {
        _ = forward(server.reader, client.writer) => {},
        _ = forward(client.reader, server.writer) => {},
    }
}

async fn forward(mut reader: Reader, mut writer: WriteHalf) -> Result<(), ()> {
    if !reader.buf.is_empty() {
        writer
            .send(Message::Binary(std::mem::take(&mut reader.buf).into()))
            .await
            .map_err(|_| ())?;
    }
    while let Some(Ok(message)) = reader.inner.next().await {
        match message {
            Message::Binary(bytes) if !bytes.is_empty() => {
                writer.send(Message::Binary(bytes)).await.map_err(|_| ())?;
            }
            Message::Ping(_) | Message::Pong(_) => {}
            _ => break,
        }
    }
    Ok(())
}
