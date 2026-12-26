use std::{
    io::{self, Read, Write},
    mem::size_of_val,
    os::windows::io::{AsRawSocket, FromRawSocket, OwnedSocket},
    sync::Arc,
};
use windows_sys::Win32::{Devices::Bluetooth::*, Networking::WinSock::*};
pub struct Link(Arc<OwnedSocket>);

fn error() -> io::Error {
    io::Error::from_raw_os_error(unsafe { WSAGetLastError() })
}
fn check(n: i32) -> io::Result<usize> {
    if n == SOCKET_ERROR {
        Err(error())
    } else {
        Ok(n as usize)
    }
}
fn owned(s: SOCKET) -> io::Result<Link> {
    if s == INVALID_SOCKET {
        return Err(error());
    }
    Ok(Link(Arc::new(unsafe {
        OwnedSocket::from_raw_socket(s as _)
    })))
}
fn socket(peer: Option<u64>, channel: u8) -> io::Result<Link> {
    let addr = SOCKADDR_BTH {
        addressFamily: AF_BTH,
        btAddr: peer.unwrap_or_default(),
        port: channel.into(),
        ..Default::default()
    };
    // Both CLI roles run in their own process. Winsock stays initialized until process exit.
    unsafe {
        let mut data = WSADATA::default();
        let status = WSAStartup(0x0202, &mut data);
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status));
        }
        let link = owned(windows_sys::Win32::Networking::WinSock::socket(
            AF_BTH.into(),
            SOCK_STREAM,
            BTHPROTO_RFCOMM as _,
        ))?;
        let s = link.raw();
        for opt in [SO_BTH_AUTHENTICATE, SO_BTH_ENCRYPT] {
            link.option(SOL_RFCOMM as _, opt as _, 1)?;
        }
        let ptr = (&raw const addr).cast();
        let size = size_of_val(&addr) as _;
        if peer.is_some() {
            check(windows_sys::Win32::Networking::WinSock::connect(
                s, ptr, size,
            ))?;
        } else {
            check(bind(s, ptr, size))?;
            check(windows_sys::Win32::Networking::WinSock::listen(s, 1))?;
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
    fn raw(&self) -> SOCKET {
        self.0.as_raw_socket() as _
    }
    fn option(&self, level: i32, key: i32, value: i32) -> io::Result<()> {
        unsafe {
            check(setsockopt(
                self.raw(),
                level,
                key,
                (&raw const value).cast(),
                size_of_val(&value) as _,
            ))?;
        }
        Ok(())
    }
    pub fn duplicate(&self) -> io::Result<Self> {
        Ok(Self(self.0.clone()))
    }
    pub fn stop(&self) {
        unsafe {
            shutdown(self.raw(), SD_BOTH);
        }
    }
    pub fn timeout(&self, secs: u8) -> io::Result<()> {
        self.option(SOL_SOCKET, SO_SNDTIMEO, i32::from(secs) * 1000)
    }
    pub fn accept(&self) -> io::Result<(Self, u64)> {
        let mut remote = SOCKADDR_BTH::default();
        let mut len = size_of_val(&remote) as i32;
        let link = unsafe { owned(accept(self.raw(), (&raw mut remote).cast(), &mut len))? };
        Ok((link, remote.btAddr))
    }
}
impl Read for Link {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        check(unsafe {
            recv(
                self.raw(),
                b.as_mut_ptr(),
                b.len().min(i32::MAX as _) as _,
                0,
            )
        })
    }
}
impl Write for Link {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        check(unsafe { send(self.raw(), b.as_ptr(), b.len().min(8192) as _, 0) })
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
