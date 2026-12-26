use eframe::egui::{Context, UserAttentionType, ViewportCommand};
use rustix::{
    io::Errno,
    net::{
        self, AddressFamily, Shutdown, SocketAddrUnix, SocketFlags, SocketType,
        sockopt::socket_peercred,
    },
    process::geteuid,
};
use std::{
    io,
    os::unix::net::UnixListener,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// A connection is the entire activation request. No commands or terminal
// data are accepted. Abstract socket names disappear with the last fd.
pub(super) struct Instance {
    listener: UnixListener,
    worker: Option<JoinHandle<()>>,
}

impl Instance {
    pub fn acquire() -> io::Result<Option<Self>> {
        let name = format!("tautog.gui.{}", geteuid().as_raw());
        Self::claim(&SocketAddrUnix::new_abstract_name(name.as_bytes())?)
    }

    fn claim(addr: &SocketAddrUnix) -> io::Result<Option<Self>> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let socket = net::socket_with(
                AddressFamily::UNIX,
                SocketType::STREAM,
                SocketFlags::CLOEXEC,
                None,
            )?;
            match net::bind(&socket, addr) {
                Ok(()) => {
                    net::listen(&socket, 64)?;
                    return Ok(Some(Self {
                        listener: UnixListener::from(socket),
                        worker: None,
                    }));
                }
                Err(Errno::ADDRINUSE) => {}
                Err(e) => return Err(e.into()),
            }
            // A full startup backlog must not hang a second invocation.
            rustix::io::ioctl_fionbio(&socket, true)?;
            match net::connect(&socket, addr) {
                Ok(()) if socket_peercred(&socket)?.uid == geteuid() => return Ok(None),
                Ok(()) => return Err(io::ErrorKind::PermissionDenied.into()),
                // The owner exited between bind and connect, or is still
                // between bind and listen during a concurrent launch.
                Err(Errno::CONNREFUSED | Errno::AGAIN) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub fn attach(&mut self, cc: &eframe::CreationContext<'_>) -> io::Result<()> {
        let ctx = cc.egui_ctx.clone();
        self.listen(move || activate(&ctx))
    }

    fn listen(&mut self, notify: impl Fn() + Send + 'static) -> io::Result<()> {
        let listener = self.listener.try_clone()?;
        self.worker = Some(thread::Builder::new().name("gui-activate".into()).spawn(
            move || {
                for request in listener.incoming() {
                    match request {
                        Ok(stream) => {
                            if socket_peercred(&stream).is_ok_and(|peer| peer.uid == geteuid()) {
                                notify();
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            },
        )?);
        Ok(())
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            // Wake accept even when no further GUI launch is pending.
            let _ = net::shutdown(&self.listener, Shutdown::Both);
            let _ = worker.join();
        }
    }
}

fn activate(ctx: &Context) {
    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(ViewportCommand::Focus);
    // On Wayland winit uses xdg_activation for attention requests.
    ctx.send_viewport_cmd(ViewportCommand::RequestUserAttention(
        UserAttentionType::Informational,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn concurrent_launch_queues_activation_before_window_and_releases_on_drop() {
        let addr = SocketAddrUnix::new_abstract_name(
            format!("tautog.test.{}", std::process::id()).as_bytes(),
        )
        .unwrap();
        let mut first = Instance::claim(&addr).unwrap().unwrap();
        assert!(Instance::claim(&addr).unwrap().is_none());
        let (tx, rx) = mpsc::channel();
        first.listen(move || tx.send(()).unwrap()).unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(Instance::claim(&addr).unwrap().is_none());
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(first);
        assert!(Instance::claim(&addr).unwrap().is_some());
    }
}
