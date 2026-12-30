//! One WebSocket, separate read and write waits. Cancellation wakes both halves.
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use std::{
    collections::VecDeque,
    future::Future,
    io::{self, Read, Write},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    net::TcpStream,
    runtime::{Builder, Runtime},
    sync::watch,
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Error, Message, protocol::WebSocketConfig},
};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct SocketPair {
    runtime: Runtime,
    read: Mutex<SplitStream<Socket>>,
    write: Mutex<SplitSink<Socket, Message>>,
    stop: watch::Sender<bool>,
    write_timeout: Duration,
}

fn ws_error(e: Error) -> io::Error {
    match e {
        Error::Io(e) => e,
        Error::ConnectionClosed | Error::AlreadyClosed => io::ErrorKind::UnexpectedEof.into(),
        _ => io::Error::other("公网连接失败"),
    }
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "公网等待超时")
}

impl SocketPair {
    fn wait<T>(&self, future: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        let mut stopped = self.stop.subscribe();
        self.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = stopped.wait_for(|s| *s) => Err(io::ErrorKind::ConnectionAborted.into()),
                result = future => result,
            }
        })
    }
}

pub(super) struct NetLink {
    pair: Arc<SocketPair>,
    pending: VecDeque<u8>,
    pub(super) deadline: Option<Instant>,
}

impl NetLink {
    // The caller validates the configured wss URL. Plain WS is used in loopback tests.
    pub(super) fn connect(url: &str, wait: Duration, write_timeout: Duration) -> io::Result<Self> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let (socket, _) = runtime.block_on(async {
            let config = WebSocketConfig::default().max_message_size(Some(65536));
            timeout(wait, connect_async_with_config(url, Some(config), true))
                .await
                .map_err(|_| timed_out())?
                .map_err(ws_error)
        })?;
        let (write, read) = socket.split();
        Ok(Self {
            pair: Arc::new(SocketPair {
                runtime,
                read: Mutex::new(read),
                write: Mutex::new(write),
                stop: watch::channel(false).0,
                write_timeout,
            }),
            pending: VecDeque::new(),
            deadline: None,
        })
    }

    pub(super) fn duplicate(&self) -> Self {
        Self {
            pair: self.pair.clone(),
            pending: VecDeque::new(),
            deadline: self.deadline,
        }
    }

    #[cfg(test)]
    pub(super) fn wait_until_reading(&self) {
        let start = Instant::now();
        while self.pair.read.try_lock().is_ok() {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "reader never entered its wait"
            );
            std::thread::yield_now();
        }
    }

    pub(super) fn stop(&self) {
        self.pair.stop.send_replace(true);
    }
}

impl Read for NetLink {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if *self.pair.stop.borrow() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        while self.pending.is_empty() {
            if self.deadline.is_some_and(|at| Instant::now() >= at) {
                return Err(timed_out());
            }
            let mut reader = self.pair.read.lock().unwrap();
            let msg = self.pair.wait(async {
                let next = match self.deadline {
                    Some(at) => {
                        timeout(at.saturating_duration_since(Instant::now()), reader.next())
                            .await
                            .map_err(|_| timed_out())?
                    }
                    None => reader.next().await,
                };
                next.transpose().map_err(ws_error)
            })?;
            match msg {
                Some(Message::Binary(bytes)) => self.pending.extend(bytes),
                Some(Message::Ping(_) | Message::Pong(_)) => continue,
                Some(Message::Close(_)) | None => return Ok(0),
                _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "公网帧类型无效")),
            }
        }
        let n = self.pending.len().min(out.len());
        for (dst, byte) in out.iter_mut().zip(self.pending.drain(..n)) {
            *dst = byte;
        }
        Ok(n)
    }
}

impl Write for NetLink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let n = data.len().min(8192);
        let mut writer = self.pair.write.lock().unwrap();
        self.pair.wait(async {
            timeout(
                self.pair.write_timeout,
                writer.send(Message::Binary(data[..n].to_vec().into())),
            )
            .await
            .map_err(|_| timed_out())?
            .map_err(ws_error)
        })?;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        // SinkExt::send has already flushed this record.
        if *self.pair.stop.borrow() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(())
    }
}
