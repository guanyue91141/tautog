//! One writer per disposable session worker. Keep at most one display record
//! in flight. Completion means the bytes were flushed, so END cannot overtake
//! the tail. A blocked downstream pipe must not own the shutdown deadline.
use crate::proxy::MuxSender;
use std::{
    fs::File,
    io::{self, Write},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

pub fn stdout() -> io::Result<File> {
    // Avoid holding Rust's global stdout lock during a blocking system call.
    // The worker process owns this duplicate until write completion or exit.
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsFd;
        io::stdout().as_fd().try_clone_to_owned().map(File::from)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        io::stdout()
            .as_handle()
            .try_clone_to_owned()
            .map(File::from)
    }
}

pub struct Display {
    sender: MuxSender,
    write: mpsc::Sender<Vec<u8>>,
    done: mpsc::Receiver<io::Result<usize>>,
}
impl Display {
    pub fn start(mut writer: impl Write + Send + 'static, sender: MuxSender) -> Self {
        let (write, rx) = mpsc::channel::<Vec<u8>>();
        let (tx, done) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(data) = rx.recv() {
                let result = (|| {
                    let mut last = Instant::now();
                    let mut pending = 0;
                    let mut left = data.as_slice();
                    while !left.is_empty() {
                        match writer.write(&left[..left.len().min(1024)]) {
                            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                            Ok(n) => {
                                pending += n;
                                left = &left[n..];
                            }
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(e) => return Err(e),
                        }
                        // Fast path: one completion per frame. A slow sink
                        // reports partial flushes so both deadlines see progress.
                        if !left.is_empty() && last.elapsed() >= Duration::from_millis(200) {
                            writer.flush()?;
                            tx.send(Ok(pending))
                                .map_err(|_| io::ErrorKind::BrokenPipe)?;
                            pending = 0;
                            last = Instant::now();
                        }
                    }
                    writer.flush()?;
                    Ok(pending)
                })();
                if tx.send(result).is_err() {
                    break;
                }
            }
        });
        Self {
            sender,
            write,
            done,
        }
    }
}
impl Write for Display {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let mut remaining = bytes.len();
        self.write
            .send(bytes.to_vec())
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        let mut progress = Instant::now();
        loop {
            match self.done.recv_timeout(Duration::from_millis(20)) {
                Ok(Err(err)) => return Err(err),
                Ok(Ok(count)) => {
                    if self.sender.finishing() {
                        return Ok(bytes.len());
                    }
                    progress = Instant::now();
                    if !self.sender.consumed(count) && !self.sender.finishing() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "终端输出超过窗口",
                        ));
                    }
                    remaining -= count;
                    if remaining == 0 {
                        return Ok(bytes.len());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                Err(mpsc::RecvTimeoutError::Timeout) if self.sender.finishing() => {
                    // Local stop discards pending display data. Continue
                    // reading the encrypted stream to receive the peer ACK.
                    return Ok(bytes.len());
                }
                Err(_) if progress.elapsed() >= Duration::from_secs(2) => {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "终端输出阻塞"));
                }
                Err(_) => {}
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
