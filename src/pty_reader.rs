//! Linux can keep a PTY slave open after the interactive shell exits.
//! Poll an owned duplicate and drain the kernel backlog, not future output
//! from background jobs. The timer never limits forwarding over the link.
use std::{
    fs::File,
    io::{self, Cursor, Read},
    os::fd::{AsRawFd, BorrowedFd},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub struct ShellReader {
    file: File,
    exited: Arc<AtomicBool>,
    tail: Option<Cursor<Vec<u8>>>,
}
impl ShellReader {
    // UnixMasterWriter::drop injects newline + VEOF. A plain descriptor must
    // be used for input so closing a session cannot submit a partial line.
    pub fn open(
        master: &dyn portable_pty::MasterPty,
        exited: Arc<AtomicBool>,
    ) -> io::Result<(Self, File)> {
        let fd = master
            .as_raw_fd()
            .ok_or_else(|| io::Error::other("无法取得终端描述符"))?;
        // The master is borrowed until we have our own close-on-exec fd.
        let own = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
        let input = File::from(own.try_clone()?);
        Ok((
            Self {
                file: own.into(),
                exited,
                tail: None,
            },
            input,
        ))
    }
    fn read_ready(&mut self, buf: &mut [u8], timeout: i32) -> io::Result<Option<usize>> {
        let mut p = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let result = unsafe { libc::poll(&raw mut p, 1, timeout) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        if result == 0 {
            return Ok(None);
        }
        match self.file.read(buf) {
            Err(e) if e.raw_os_error() == Some(libc::EIO) => Ok(Some(0)),
            r => r.map(Some),
        }
    }

    // Snapshot once, before any further wait for network credit. A background
    // job holding the slave open cannot extend the deadline with new bytes.
    fn snapshot(&mut self) -> io::Result<Cursor<Vec<u8>>> {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let mut tail = Vec::new();
        let mut block = [0; 8192];
        while tail.len() < 1024 * 1024 && start.elapsed() < Duration::from_millis(50) {
            match self.read_ready(&mut block, 5) {
                Ok(Some(0) | None) => break,
                Ok(Some(n)) => tail.extend_from_slice(&block[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(Cursor::new(tail))
    }
}
impl Read for ShellReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(tail) = &mut self.tail {
                return tail.read(buf);
            }
            if self.exited.load(Ordering::Acquire) {
                self.tail = Some(self.snapshot()?);
                continue;
            }
            match self.read_ready(buf, 100) {
                Ok(None) => continue,
                Ok(Some(n)) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
}
