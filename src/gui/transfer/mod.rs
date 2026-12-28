//! Desktop-only file exchange and clipboard sync. The session actor owns
//! all file handles, digest state and queues. Painting never waits for disk.
mod clipboard;
mod engine;
mod panel;
mod picker;
mod storage;

use crate::{desktop, stop_pipe::Port};
use clipboard::Mailbox;
use engine::{Engine, View};
pub(super) use panel::Panel;
use std::{
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

enum Command {
    Send(Vec<PathBuf>),
    Cancel(u64),
    Enable(bool),
}
#[derive(Default, Clone)]
struct Snapshot {
    view: View,
    failure: Option<String>,
}

struct Session {
    control: mpsc::SyncSender<Command>,
    status: Arc<Mutex<Snapshot>>,
    mailbox: Mailbox,
    live: Arc<AtomicBool>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
        self.mailbox.enable(false);
    }
}
impl Session {
    fn start(port: Port, server: bool, enabled: bool, ctx: eframe::egui::Context) -> Self {
        let (control, commands) = mpsc::sync_channel(16);
        let mailbox = Mailbox::default();
        let status = Arc::new(Mutex::new(Snapshot::default()));
        let live = Arc::new(AtomicBool::new(true));
        let session = Self {
            control,
            status: status.clone(),
            mailbox: mailbox.clone(),
            live: live.clone(),
        };
        mailbox.watch();
        thread::spawn(move || {
            let run = || -> io::Result<()> {
                let folders = storage::Folders::local()?;
                let mut engine =
                    Engine::new(port.output, folders, server, enabled, mailbox.clone());
                drive(&mut engine, port.input, commands, &live, |v| {
                    let mut current = status.lock().unwrap();
                    if current.view != *v {
                        current.view = v.clone();
                        drop(current);
                        ctx.request_repaint();
                    }
                })
            };
            let result = run();
            mailbox.enable(false);
            if live.load(Ordering::Acquire) {
                status.lock().unwrap().failure = Some(match result {
                    Ok(()) => "传输通道已关闭".to_owned(),
                    Err(e) => format!("传输通道异常 · {e}"),
                });
                ctx.request_repaint();
            }
        });
        session
    }
}

fn drive(
    engine: &mut Engine<io::PipeWriter>,
    mut input: io::PipeReader,
    commands: mpsc::Receiver<Command>,
    live: &AtomicBool,
    mut show: impl FnMut(&View),
) -> io::Result<()> {
    // Two 256 KiB windows plus bounded control records. The separate
    // command queue keeps pause/cancel responsive during a large transfer.
    let (tx, rx) = mpsc::sync_channel(192);
    thread::spawn(move || {
        while let Ok(data) = desktop::read(&mut input) {
            if tx.send(data).is_err() {
                break;
            }
        }
    });
    engine.set_enabled(engine.enabled())?;
    let mut refreshed = Instant::now();
    while live.load(Ordering::Acquire) {
        for cmd in commands.try_iter() {
            match cmd {
                Command::Send(paths) => engine.files(paths)?,
                Command::Cancel(id) => engine.cancel(id)?,
                Command::Enable(enabled) => engine.set_enabled(enabled)?,
            }
        }
        match rx.recv_timeout(Duration::from_millis(30)) {
            Ok(frame) => {
                if !live.load(Ordering::Acquire) {
                    break;
                }
                engine.handle(&frame)?;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if refreshed.elapsed() >= Duration::from_millis(60) {
            engine.tick()?;
            show(&engine.view);
            refreshed = Instant::now();
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn exercise_duplex(ports: [Port; 2], check_terminal: impl FnOnce()) {
    use std::fs;
    use std::time::Instant;
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let live = Arc::new(AtomicBool::new(true));
    let mut peers = Vec::new();
    let mut threads = Vec::new();
    for (i, port) in ports.into_iter().enumerate() {
        let (tx, rx) = mpsc::sync_channel(16);
        let mailbox = Mailbox::default();
        let snapshot = Arc::new(Mutex::new(View::default()));
        peers.push((tx, mailbox.clone(), snapshot.clone()));
        let active = live.clone();
        let folders = storage::Folders {
            primary: dirs[i].path().to_owned(),
            downloads: None,
        };
        threads.push(thread::spawn(move || {
            let mut engine = Engine::new(port.output, folders, i == 1, true, mailbox);
            drive(&mut engine, port.input, rx, &active, |v| {
                *snapshot.lock().unwrap() = v.clone()
            })
        }));
    }
    let until = |condition: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !condition() {
            assert!(
                start.elapsed() < Duration::from_secs(25),
                "等待双向传输超时"
            );
            thread::sleep(Duration::from_millis(5));
        }
    };
    until(&|| peers.iter().all(|p| p.2.lock().unwrap().ready));
    let names = ["客户端.bin", "服务端.bin"];
    let len = 16 * 1024 * 1024 + 123;
    for i in 0..2 {
        let path = dirs[i].path().join(names[i]);
        fs::write(&path, vec![i as u8 + 1; len]).unwrap();
        peers[i].0.send(Command::Send(vec![path])).unwrap();
    }
    let copy = vec![b'x'; 750_001];
    peers[1].1.copied(clipboard::Payload {
        kind: desktop::TEXT,
        bytes: copy.clone(),
    });
    check_terminal();
    until(&|| {
        peers.iter().all(|p| {
            let v = p.2.lock().unwrap();
            assert!(
                !v.receive.failed && !v.send.failed,
                "{} {}",
                v.receive.message,
                v.send.message
            );
            v.send.message == "发送完成" && v.receive.message == "接收完成"
        })
    });
    let mut received = None;
    let start = Instant::now();
    while received.is_none() && start.elapsed() < Duration::from_secs(5) {
        received = peers[0].1.received();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(received.unwrap().bytes, copy);
    for i in 0..2 {
        let saved = fs::read(dirs[i].path().join(names[1 - i])).unwrap();
        assert_eq!(saved.len(), len);
        assert!(saved.iter().all(|&b| b == 2 - i as u8));
    }
    live.store(false, Ordering::Release);
    for thread in threads {
        thread.join().unwrap().unwrap();
    }
}
