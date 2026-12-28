use super::{
    clipboard::{Mailbox, Payload, permitted},
    storage::{self, Download, Folders},
};
use crate::desktop::{self, *};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    io::{self, Cursor, Read, Write},
    path::PathBuf,
    time::{Duration, Instant},
};

const USER: u8 = 1;
const IO: u8 = 2;
const NAME: u8 = 3;
const CORRUPT: u8 = 4;
const SUPERSEDED: u8 = 5;
const TIMEOUT: u8 = 6;
const STALL: Duration = Duration::from_secs(60);
const STEP: usize = 16 * 1024;

#[derive(Default, Clone, PartialEq)]
pub(super) struct Progress {
    pub id: Option<u64>,
    pub name: String,
    pub bytes: u64,
    pub total: u64,
    pub since: Option<Instant>,
    pub message: String,
    pub failed: bool,
}
impl Progress {
    fn start(&mut self, id: u64, name: String, total: u64) {
        *self = Self {
            id: Some(id),
            name,
            total,
            since: Some(Instant::now()),
            ..Default::default()
        };
    }
    fn stop(&mut self, message: impl Into<String>, failed: bool) {
        self.id = None;
        self.message = message.into();
        self.failed = failed;
    }
}
#[derive(Clone, Default, PartialEq)]
pub(super) struct View {
    pub send: Progress,
    pub receive: Progress,
    pub remaining: usize,
    pub saved: Option<PathBuf>,
    pub ready: bool,
    pub peer_clip: bool,
    pub clip_notice: String,
    pub clip_busy: bool,
    pub failures: usize,
}

struct Sending {
    id: u64,
    source: Box<dyn Read + Send>,
    len: u64,
    opened: bool,
    sent: u64,
    acked: u64,
    digest: Sha256,
    last: Instant,
}
enum Sink {
    Disk(Download),
    Clipboard(Payload),
}
struct Receiving {
    id: u64,
    dest: Sink,
    len: u64,
    received: u64,
    credit_due: usize,
    digest: Sha256,
    last: Instant,
}

// Stream ids are a logical clock. The low bit identifies the creating side,
// so simultaneous copies have the same deterministic winner on both ends.
pub(super) struct Engine<W> {
    out: W,
    folders: Folders,
    server: bool,
    seq: u64,
    peer_seq: u64,
    local_epoch: u64,
    peer_epoch: u64,
    enabled: bool,
    newest_copy: u64,
    queued: VecDeque<PathBuf>,
    tx: [Option<Sending>; 2],
    rx: [Option<Receiving>; 2],
    pub view: View,
    pub clipboard: Mailbox,
}

impl<W: Write> Engine<W> {
    pub fn new(out: W, folders: Folders, server: bool, enabled: bool, clipboard: Mailbox) -> Self {
        Self {
            out,
            folders,
            server,
            seq: 0,
            peer_seq: 0,
            local_epoch: 0,
            peer_epoch: 0,
            enabled,
            newest_copy: 0,
            queued: VecDeque::new(),
            tx: [None, None],
            rx: [None, None],
            view: View::default(),
            clipboard,
        }
    }
    fn emit(&mut self, kind: u8, id: u64, body: &[u8]) -> io::Result<()> {
        desktop::write(&mut self.out, &frame(kind, id, body))
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }
    pub fn set_enabled(&mut self, enabled: bool) -> io::Result<()> {
        self.local_epoch += 1;
        self.enabled = enabled;
        self.reset_clip()?;
        self.emit(STATE, self.local_epoch, &[u8::from(enabled)])
    }
    fn reset_clip(&mut self) -> io::Result<()> {
        self.clipboard.enable(self.enabled && self.view.peer_clip);
        self.view.clip_notice.clear();
        self.cancel_copy()
    }
    fn cancel_copy(&mut self) -> io::Result<()> {
        if let Some(tx) = self.tx[1].take() {
            self.emit(CANCEL, tx.id, &[SUPERSEDED])?;
        }
        if let Some(rx) = self.rx[1].take() {
            self.emit(CANCEL, rx.id, &[SUPERSEDED])?;
        }
        Ok(())
    }

    fn offer(
        &mut self,
        source: impl Read + Send + 'static,
        len: u64,
        kind: u8,
        meta: &[u8],
    ) -> io::Result<u64> {
        self.seq = self
            .seq
            .checked_add(1)
            .filter(|s| *s <= u64::MAX / 2)
            .ok_or_else(|| io::Error::other("传输序号耗尽"))?;
        let id = self.seq * 2 + u64::from(self.server);
        let slot = usize::from(kind != FILE);
        let mut body = len.to_be_bytes().to_vec();
        body.push(kind);
        body.extend_from_slice(meta);
        self.emit(OFFER, id, &body)?;
        self.tx[slot] = Some(Sending {
            id,
            source: Box::new(source),
            len,
            opened: false,
            sent: 0,
            acked: 0,
            digest: Sha256::new(),
            last: Instant::now(),
        });
        Ok(id)
    }
    pub fn files(&mut self, paths: Vec<PathBuf>) -> io::Result<()> {
        if self.view.ready && self.tx[0].is_none() && self.queued.is_empty() && !paths.is_empty() {
            self.view.failures = 0;
            self.queued = paths.into();
            self.next_file()?;
        }
        Ok(())
    }
    fn next_file(&mut self) -> io::Result<()> {
        while let Some(path) = self.queued.pop_front() {
            self.view.remaining = self.queued.len();
            match storage::open(&path) {
                Ok((file, name, len)) => {
                    let id = self.offer(file, len, FILE, name.as_bytes())?;
                    self.view.send.start(id, name, len);
                    break;
                }
                Err(err) => {
                    self.view.failures += 1;
                    self.view.send.name = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    self.view.send.stop(format!("无法读取 · {err}"), true);
                }
            }
        }
        Ok(())
    }
    fn copy(&mut self, data: Payload) -> io::Result<()> {
        self.cancel_copy()?;
        let kind = data.kind;
        let len = data.bytes.len() as u64;
        self.newest_copy = self.offer(
            Cursor::new(data.bytes),
            len,
            kind,
            &self.peer_epoch.to_be_bytes(),
        )?;
        self.view.clip_notice.clear();
        Ok(())
    }

    pub fn cancel(&mut self, id: u64) -> io::Result<()> {
        if self.view.send.id == Some(id) {
            self.queued.clear();
            self.view.remaining = 0;
        } else if self.view.receive.id != Some(id) {
            return Ok(());
        }
        self.fail(id, USER, "已取消", true)
    }
    fn fail(&mut self, id: u64, code: u8, message: &str, notify: bool) -> io::Result<()> {
        if notify {
            self.emit(CANCEL, id, &[code])?;
        }
        for slot in 0..2 {
            if self.tx[slot].as_ref().is_some_and(|v| v.id == id) {
                self.tx[slot] = None;
                if slot == 0 {
                    self.view.send.stop(message, code != USER);
                    self.view.failures += usize::from(code != USER);
                    self.next_file()?;
                } else if code != SUPERSEDED {
                    self.view.clip_notice = message.to_owned();
                }
            }
            if self.rx[slot].as_ref().is_some_and(|v| v.id == id) {
                self.rx[slot] = None;
                if slot == 0 {
                    self.view.receive.stop(message, code != USER);
                } else if code != SUPERSEDED {
                    self.view.clip_notice = message.to_owned();
                }
            }
        }
        Ok(())
    }

    fn accept(&mut self, id: u64, body: &[u8]) -> io::Result<()> {
        let seq = id >> 1;
        if !self.view.ready
            || seq <= self.peer_seq
            || id & 1 == u64::from(self.server)
            || seq >= u64::MAX / 2
        {
            return Err(io::Error::other("无效的传输序号"));
        }
        self.peer_seq = seq;
        self.seq = self.seq.max(seq);
        let len = u64::from_be_bytes(body[..8].try_into().unwrap());
        let kind = body[8];
        let meta = &body[9..];
        let slot = usize::from(kind != FILE);
        let dest = if kind == FILE {
            if self.rx[0].is_some() {
                return self.emit(CANCEL, id, &[IO]);
            }
            let Ok(name) = std::str::from_utf8(meta) else {
                return self.emit(CANCEL, id, &[NAME]);
            };
            if !storage::valid_name(name) {
                return self.emit(CANCEL, id, &[NAME]);
            }
            self.view.receive.start(id, name.to_owned(), len);
            self.view.saved = None;
            match self.folders.receive(name) {
                Ok(file) => Sink::Disk(file),
                Err(e) => {
                    self.view.receive.stop(format!("无法保存 · {e}"), true);
                    return self.emit(CANCEL, id, &[IO]);
                }
            }
        } else {
            let epoch = u64::from_be_bytes(meta.try_into().unwrap());
            if !self.enabled
                || !self.view.peer_clip
                || epoch != self.local_epoch
                || id <= self.newest_copy
                || !permitted(kind, len)
            {
                return self.emit(CANCEL, id, &[SUPERSEDED]);
            }
            self.cancel_copy()?;
            self.newest_copy = id;
            self.clipboard.invalidate();
            self.view.clip_notice.clear();
            Sink::Clipboard(Payload {
                kind,
                bytes: Vec::new(),
            })
        };
        self.rx[slot] = Some(Receiving {
            id,
            dest,
            len,
            received: 0,
            credit_due: 0,
            digest: Sha256::new(),
            last: Instant::now(),
        });
        self.emit(CREDIT, id, &(WINDOW as u32).to_be_bytes())
    }

    fn grant(&mut self, id: u64, credit: u32) -> io::Result<()> {
        let Some(slot) = self
            .tx
            .iter()
            .position(|t| t.as_ref().is_some_and(|t| t.id == id))
        else {
            return Ok(());
        };
        let tx = self.tx[slot].as_mut().unwrap();
        if !tx.opened && credit as usize == WINDOW {
            tx.opened = true;
        } else if tx.opened && u64::from(credit) <= tx.sent - tx.acked {
            tx.acked += u64::from(credit);
            if slot == 0 {
                self.view.send.bytes = tx.acked;
            }
        } else {
            return self.fail(id, CORRUPT, "传输窗口无效", true);
        }
        tx.last = Instant::now();
        if tx.sent != 0 && tx.sent == tx.len {
            return Ok(());
        }
        let mut buf = [0; CHUNK];
        while tx.sent < tx.len && tx.sent - tx.acked < WINDOW as u64 {
            let n = (tx.len - tx.sent).min(CHUNK as u64) as usize;
            if tx.sent - tx.acked + n as u64 > WINDOW as u64 {
                break;
            }
            if let Err(e) = tx.source.read_exact(&mut buf[..n]) {
                return self.fail(id, IO, &format!("源文件读取失败 · {e}"), true);
            }
            tx.digest.update(&buf[..n]);
            desktop::write(&mut self.out, &frame(DATA, id, &buf[..n]))?;
            tx.sent += n as u64;
        }
        if tx.sent == tx.len {
            if !matches!(tx.source.read(&mut buf[..1]), Ok(0)) {
                return self.fail(id, IO, "传输期间源文件大小发生变化", true);
            }
            let digest = tx.digest.clone().finalize();
            self.emit(FINISH, id, &digest)?;
        }
        Ok(())
    }

    fn data(&mut self, id: u64, data: &[u8]) -> io::Result<()> {
        let Some(rx) = self.rx.iter_mut().flatten().find(|r| r.id == id) else {
            return Ok(());
        };
        if data.len() as u64 != (rx.len - rx.received).min(CHUNK as u64) {
            return self.fail(id, CORRUPT, "数据长度错误", true);
        }
        match &mut rx.dest {
            Sink::Disk(file) => {
                if let Err(e) = file.write(data) {
                    return self.fail(id, IO, &format!("写入失败 · {e}"), true);
                }
                self.view.receive.bytes += data.len() as u64;
            }
            Sink::Clipboard(payload) => payload.bytes.extend_from_slice(data),
        }
        rx.last = Instant::now();
        rx.digest.update(data);
        rx.received += data.len() as u64;
        rx.credit_due += data.len();
        if rx.credit_due >= STEP || rx.received == rx.len {
            let n = std::mem::take(&mut rx.credit_due) as u32;
            self.emit(CREDIT, id, &n.to_be_bytes())?;
        }
        Ok(())
    }
    fn finish(&mut self, id: u64, digest: &[u8]) -> io::Result<()> {
        let Some(slot) = self
            .rx
            .iter()
            .position(|t| t.as_ref().is_some_and(|t| t.id == id))
        else {
            return Ok(());
        };
        let rx = self.rx[slot].as_ref().unwrap();
        if rx.received != rx.len || rx.digest.clone().finalize()[..] != *digest {
            return self.fail(id, CORRUPT, "长度或 SHA-256 校验失败", true);
        }
        match self.rx[slot].take().unwrap().dest {
            Sink::Disk(file) => match file.finish() {
                Ok(path) => {
                    self.view.saved = Some(path);
                    self.view.receive.stop("接收完成", false);
                }
                Err(e) => {
                    self.view.receive.stop(format!("保存失败 · {e}"), true);
                    return self.emit(CANCEL, id, &[IO]);
                }
            },
            Sink::Clipboard(payload) => {
                if !self.clipboard.apply(id, payload) {
                    return self.emit(CANCEL, id, &[SUPERSEDED]);
                }
                // Confirm only after the OS has accepted the decoded clipboard.
                return Ok(());
            }
        }
        self.emit(SAVED, id, &[])
    }
    fn saved(&mut self, id: u64) -> io::Result<()> {
        if let Some(slot) = self
            .tx
            .iter()
            .position(|t| t.as_ref().is_some_and(|t| t.id == id))
        {
            let tx = self.tx[slot].as_ref().unwrap();
            if !tx.opened || tx.acked != tx.len {
                return self.fail(id, CORRUPT, "传输确认无效", true);
            }
            self.tx[slot] = None;
            if slot == 0 {
                self.view.send.stop("发送完成", false);
                self.next_file()?;
            }
        }
        Ok(())
    }

    // The IPC reader checks each frame shape, including its exact payload length.
    pub fn handle(&mut self, data: &[u8]) -> io::Result<()> {
        let id = desktop::id(data);
        let body = &data[9..];
        match data[0] {
            STATE => {
                if id <= self.peer_epoch {
                    return Err(io::Error::other("无效的剪贴板状态序号"));
                }
                self.peer_epoch = id;
                self.view.ready = true;
                self.view.peer_clip = body[0] != 0;
                self.reset_clip()
            }
            OFFER => self.accept(id, body),
            CREDIT => self.grant(id, u32::from_be_bytes(body.try_into().unwrap())),
            DATA => self.data(id, body),
            FINISH => self.finish(id, body),
            SAVED => self.saved(id),
            CANCEL => self.fail(
                id,
                body[0],
                match body[0] {
                    USER => "对端已取消",
                    IO => "对端读写失败",
                    NAME => "对端拒绝文件名",
                    CORRUPT => "对端校验失败",
                    TIMEOUT => "对端等待超时",
                    _ => "内容已更新",
                },
                false,
            ),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }
    pub fn tick(&mut self) -> io::Result<()> {
        if self.enabled && self.view.peer_clip {
            if let Some((id, success)) = self.clipboard.receipt() {
                if success {
                    self.emit(SAVED, id, &[])?;
                } else {
                    self.emit(CANCEL, id, &[IO])?;
                }
            }
            let (local, notice) = self.clipboard.take();
            if let Some(payload) = local {
                self.copy(payload)?;
            }
            if let Some(notice) = notice {
                self.view.clip_notice = notice;
            }
        }
        self.view.clip_busy = self.tx[1].is_some() || self.rx[1].is_some();
        for slot in 0..2 {
            if let Some(tx) = &self.tx[slot]
                && tx.last.elapsed() >= STALL
            {
                self.fail(tx.id, TIMEOUT, "发送超时", true)?;
            }
            if let Some(rx) = &self.rx[slot]
                && rx.last.elapsed() >= STALL
            {
                self.fail(rx.id, TIMEOUT, "接收超时", true)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};
    type Peer = Engine<Vec<u8>>;
    fn peer(server: bool, dir: &Path) -> Peer {
        let folders = Folders {
            primary: dir.into(),
            downloads: None,
        };
        let mut engine = Engine::new(Vec::new(), folders, server, true, Mailbox::default());
        engine.set_enabled(true).unwrap();
        engine
    }
    fn pass(from: &mut Peer, to: &mut Peer) {
        let bytes = std::mem::take(&mut from.out);
        let mut stream = bytes.as_slice();
        while !stream.is_empty() {
            let frame = desktop::read(&mut stream).unwrap();
            to.handle(&frame).unwrap();
        }
    }
    fn drain(a: &mut Peer, b: &mut Peer) {
        for _ in 0..200 {
            pass(a, b);
            pass(b, a);
            if a.out.is_empty() && b.out.is_empty() {
                return;
            }
        }
        panic!("传输未完成");
    }
    fn text(value: &str) -> Payload {
        Payload {
            kind: TEXT,
            bytes: value.as_bytes().to_vec(),
        }
    }
    #[test]
    fn queue_both_directions_and_number_collisions() {
        let da = tempfile::tempdir().unwrap();
        let db = tempfile::tempdir().unwrap();
        let a1 = da.path().join("同名.csv");
        let a2 = da.path().join("空");
        let b1 = db.path().join("同名.csv");
        fs::write(&a1, vec![41; WINDOW * 4 + 1]).unwrap();
        fs::write(&a2, []).unwrap();
        fs::write(&b1, vec![42; WINDOW + 56]).unwrap();
        let mut a = peer(false, da.path());
        let mut b = peer(true, db.path());
        drain(&mut a, &mut b);
        a.files(vec![a1.clone(), a2]).unwrap();
        b.files(vec![b1.clone()]).unwrap();
        drain(&mut a, &mut b);
        assert_eq!(a.view.send.message, "发送完成");
        assert_eq!(b.view.send.message, "发送完成");
        assert_eq!(
            fs::read(da.path().join("同名 (1).csv")).unwrap(),
            fs::read(b1).unwrap()
        );
        assert_eq!(
            fs::read(db.path().join("同名 (1).csv")).unwrap(),
            fs::read(a1).unwrap()
        );
        assert_eq!(fs::metadata(db.path().join("空")).unwrap().len(), 0);
        assert_eq!(a.view.remaining, 0);
        assert!(!a.view.send.failed);
    }
    #[test]
    fn cancellation_stall_corruption_and_disconnect_leave_nothing_partial() {
        let da = tempfile::tempdir().unwrap();
        let db = tempfile::tempdir().unwrap();
        for cause in 0..5 {
            let path = da.path().join("数据");
            fs::write(&path, vec![43; WINDOW * 2]).unwrap();
            let mut a = peer(false, da.path());
            let mut b = peer(true, db.path());
            drain(&mut a, &mut b);
            a.files(vec![path]).unwrap();
            pass(&mut a, &mut b);
            pass(&mut b, &mut a);
            assert_eq!(a.tx[0].as_ref().unwrap().sent, WINDOW as u64);
            let id = b.view.receive.id.unwrap();
            match cause {
                0 => a.cancel(id).unwrap(),
                1 => b.cancel(id).unwrap(),
                2 => {
                    *a.out.last_mut().unwrap() ^= 1;
                }
                3 => {
                    a.tx[0].as_mut().unwrap().last = Instant::now() - STALL;
                    a.tick().unwrap();
                }
                _ => {
                    pass(&mut a, &mut b);
                    drop(b);
                    assert_eq!(fs::read_dir(db.path()).unwrap().count(), 0);
                    continue;
                }
            }
            drain(&mut a, &mut b);
            assert_eq!(fs::read_dir(db.path()).unwrap().count(), 0);
            assert!(a.view.send.id.is_none() && b.view.receive.id.is_none());
            assert_eq!(a.view.send.failed, cause >= 2);
        }
    }
    #[test]
    fn clipboard_conflicts_pause_late_frames_and_no_echo() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = peer(false, dir.path());
        let mut b = peer(true, dir.path());
        drain(&mut a, &mut b);
        a.clipboard.copied(text("左"));
        b.clipboard.copied(text("右"));
        a.tick().unwrap();
        b.tick().unwrap();
        drain(&mut a, &mut b);
        assert_eq!(a.clipboard.received().unwrap().bytes, "右".as_bytes());
        assert!(b.clipboard.received().is_none());
        a.tick().unwrap();
        drain(&mut a, &mut b);
        b.tick().unwrap();
        assert!(b.tx[1].is_none());
        assert!(a.out.is_empty() && b.out.is_empty());
        a.copy(text("旧值")).unwrap();
        b.set_enabled(false).unwrap();
        b.set_enabled(true).unwrap();
        drain(&mut a, &mut b);
        assert!(b.clipboard.received().is_none());
        a.set_enabled(false).unwrap();
        drain(&mut a, &mut b);
        b.clipboard.copied(text("暂停期间"));
        b.tick().unwrap();
        a.set_enabled(true).unwrap();
        drain(&mut a, &mut b);
        b.tick().unwrap();
        assert!(b.out.is_empty());
        a.copy(text("新内容")).unwrap();
        drain(&mut a, &mut b);
        assert_eq!(b.clipboard.received().unwrap().bytes, "新内容".as_bytes());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn disk_full_discards_partial_and_keeps_the_queue_usable() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let mut a = peer(false, src.path());
        let mut b = peer(true, dst.path());
        drain(&mut a, &mut b);
        let large = src.path().join("大文件");
        let next = src.path().join("下一项");
        fs::write(&large, vec![7; WINDOW * 3]).unwrap();
        fs::write(&next, b"after error").unwrap();
        a.files(vec![large, next]).unwrap();
        pass(&mut a, &mut b);
        pass(&mut b, &mut a);
        pass(&mut a, &mut b);
        assert_eq!(b.view.receive.bytes, WINDOW as u64);
        let Sink::Disk(file) = &mut b.rx[0].as_mut().unwrap().dest else {
            panic!("expected a file");
        };
        file.simulate_full_disk();
        pass(&mut b, &mut a);
        pass(&mut a, &mut b);
        assert!(b.view.receive.failed);
        assert!(b.view.receive.message.starts_with("写入失败"));
        assert_eq!(fs::read_dir(dst.path()).unwrap().count(), 0);
        drain(&mut a, &mut b);
        assert_eq!(a.view.failures, 1);
        assert_eq!(a.view.send.message, "发送完成");
        assert_eq!(fs::read_dir(dst.path()).unwrap().count(), 1);
        assert_eq!(fs::read(dst.path().join("下一项")).unwrap(), b"after error");
    }
    #[test]
    fn rejects_bad_names_unexpected_windows_and_oversized_clipboard() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = peer(false, dir.path());
        let mut b = peer(true, dir.path());
        drain(&mut a, &mut b);
        a.offer(io::empty(), 0, FILE, b"../bad").unwrap();
        drain(&mut a, &mut b);
        assert!(a.view.send.failed);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        let id = a.offer(io::empty(), 33, FILE, b"test").unwrap();
        a.grant(id, 1).unwrap();
        assert!(a.tx[0].is_none());
        drain(&mut a, &mut b);
        a.offer(
            io::empty(),
            33 * 1024 * 1024,
            PNG,
            &b.local_epoch.to_be_bytes(),
        )
        .unwrap();
        drain(&mut a, &mut b);
        assert!(b.rx[1].is_none());
        assert!(!desktop::valid(&frame(CREDIT, 1, &0u32.to_be_bytes())));
        assert!(!desktop::valid(&frame(DATA, 1, &[0; CHUNK + 1])));
        assert!(!desktop::valid(&frame(OFFER, 1, &[0; 8])));
    }
}
