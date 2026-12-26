use std::{
    fs::File,
    io::{self, Read, Write},
    mem::size_of_val,
    os::fd::{AsRawFd, FromRawFd},
};
pub struct Link(File);

// Linux UAPI sockaddr_rc, including the final alignment byte.
#[repr(C)]
#[derive(Default)]
struct RfAddr {
    family: libc::sa_family_t,
    addr: [u8; 6],
    channel: u8,
    pad: u8,
}

fn check(n: i32) -> io::Result<i32> {
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n)
    }
}

fn socket(peer: Option<u64>, channel: u8) -> io::Result<Link> {
    const BTPROTO_RFCOMM: i32 = 3;
    const BT_SECURITY: i32 = 4;
    const BT_SECURITY_HIGH: u8 = 3;
    let mut addr = RfAddr {
        family: libc::AF_BLUETOOTH as _,
        channel,
        ..Default::default()
    };
    addr.addr
        .copy_from_slice(&peer.unwrap_or_default().to_le_bytes()[..6]);
    let security = [BT_SECURITY_HIGH, 0];
    // All syscall pointers are valid through the call. File takes ownership immediately.
    unsafe {
        let fd = check(libc::socket(
            libc::AF_BLUETOOTH,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            BTPROTO_RFCOMM,
        ))?;
        let link = Link(File::from_raw_fd(fd));
        check(libc::setsockopt(
            fd,
            libc::SOL_BLUETOOTH,
            BT_SECURITY,
            security.as_ptr().cast(),
            size_of_val(&security) as _,
        ))?;
        let ptr = (&raw const addr).cast();
        let len = size_of_val(&addr) as _;
        if peer.is_some() {
            check(libc::connect(fd, ptr, len))?;
        } else {
            check(libc::bind(fd, ptr, len))?;
            check(libc::listen(fd, 1))?;
        }
        Ok(link)
    }
}
pub fn connect(peer: u64, ch: u8) -> io::Result<Link> {
    socket(Some(peer), ch)
}
pub fn listen(ch: u8) -> io::Result<Link> {
    socket(None, ch)
}
impl Link {
    pub fn duplicate(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }
    pub fn stop(&self) {
        unsafe {
            libc::shutdown(self.0.as_raw_fd(), libc::SHUT_RDWR);
        }
    }
    pub fn timeout(&self, secs: u8) -> io::Result<()> {
        let timeout = libc::timeval {
            tv_sec: secs.into(),
            tv_usec: 0,
        };
        unsafe {
            check(libc::setsockopt(
                self.0.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDTIMEO,
                (&raw const timeout).cast(),
                size_of_val(&timeout) as _,
            ))?;
        }
        Ok(())
    }
    pub fn accept(&self) -> io::Result<(Self, u64)> {
        let mut remote = RfAddr::default();
        let mut len = size_of_val(&remote) as libc::socklen_t;
        let file = unsafe {
            let fd = check(libc::accept4(
                self.0.as_raw_fd(),
                (&raw mut remote).cast(),
                &mut len,
                libc::SOCK_CLOEXEC,
            ))?;
            File::from_raw_fd(fd)
        };
        let mut bytes = [0; 8];
        bytes[..6].copy_from_slice(&remote.addr);
        Ok((Self(file), u64::from_le_bytes(bytes)))
    }
}
impl Read for Link {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.0.read(b)
    }
}
impl Write for Link {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
