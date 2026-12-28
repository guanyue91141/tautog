//! Only the desktop process touches the OS clipboard. Operations and image
//! codecs run off the UI and transport threads. There is one pending value
//! per direction, replaced on a newer copy and discarded on a pause.
use crate::desktop::{PNG, TEXT};
use arboard::{Clipboard, ImageData};
use image::{
    ExtendedColorType, ImageEncoder, ImageFormat, ImageReader, Limits, codecs::png::PngEncoder,
};
use sha2::{Digest, Sha256};
use std::{
    io::Cursor,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

const MAX_TEXT: u64 = 4 * 1024 * 1024;
const MAX_PNG: u64 = 32 * 1024 * 1024;
const MAX_PIXELS: usize = 32_000_000;

pub(super) struct Payload {
    pub kind: u8,
    pub bytes: Vec<u8>,
}
pub(super) fn permitted(kind: u8, len: u64) -> bool {
    match kind {
        TEXT => (1..=MAX_TEXT).contains(&len),
        PNG => (1..=MAX_PNG).contains(&len),
        _ => false,
    }
}
fn check_dimensions(w: usize, h: usize) -> Result<(), &'static str> {
    if w > 0 && h > 0 && w.saturating_mul(h) <= MAX_PIXELS {
        Ok(())
    } else {
        Err("图片超过 3200 万像素或尺寸无效")
    }
}
enum Content {
    Text(String),
    Picture(ImageData<'static>),
}
impl Content {
    fn fingerprint(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        match self {
            Self::Text(t) => {
                hash.update([TEXT]);
                hash.update(t.replace("\r\n", "\n").as_bytes());
            }
            Self::Picture(img) => {
                hash.update([PNG]);
                hash.update(img.width.to_be_bytes());
                hash.update(img.height.to_be_bytes());
                hash.update(&img.bytes);
            }
        }
        hash.finalize().into()
    }
    fn encode(self) -> Result<Payload, &'static str> {
        match self {
            Self::Text(t) => {
                if !permitted(TEXT, t.len() as u64) {
                    return Err("文本超过 4 MiB 或为空");
                }
                Ok(Payload {
                    kind: TEXT,
                    bytes: t.into_bytes(),
                })
            }
            Self::Picture(img) => {
                check_dimensions(img.width, img.height)?;
                if img.width * img.height * 4 != img.bytes.len() {
                    return Err("图片格式无效");
                }
                let mut bytes = Vec::new();
                PngEncoder::new(&mut bytes)
                    .write_image(
                        &img.bytes,
                        img.width as u32,
                        img.height as u32,
                        ExtendedColorType::Rgba8,
                    )
                    .map_err(|_| "图片编码失败")?;
                if !permitted(PNG, bytes.len() as u64) {
                    return Err("图片超过 32 MiB");
                }
                Ok(Payload { kind: PNG, bytes })
            }
        }
    }
    fn decode(p: Payload) -> Result<Self, &'static str> {
        if !permitted(p.kind, p.bytes.len() as u64) {
            return Err("剪贴板内容大小无效");
        }
        if p.kind == TEXT {
            let t = String::from_utf8(p.bytes).map_err(|_| "剪贴板文本无效")?;
            if t.contains('\0') {
                return Err("文本含空字符");
            }
            return Ok(Self::Text(t));
        }
        // Validate the PNG dimensions before allocating any decoded pixels.
        let reader = || ImageReader::with_format(Cursor::new(&p.bytes), ImageFormat::Png);
        let (w, h) = reader().into_dimensions().map_err(|_| "PNG 格式无效")?;
        check_dimensions(w as usize, h as usize)?;
        let mut limits = Limits::default();
        limits.max_alloc = Some(256 * 1024 * 1024);
        limits.max_image_width = Some(w);
        limits.max_image_height = Some(h);
        let mut r = reader();
        r.limits(limits);
        let img = r.decode().map_err(|_| "PNG 解码失败")?.into_rgba8();
        Ok(Self::Picture(ImageData {
            width: w as usize,
            height: h as usize,
            bytes: img.into_raw().into(),
        }))
    }
    fn write(&self, cb: &mut Clipboard) -> Result<(), arboard::Error> {
        match self {
            Self::Text(t) => cb.set_text(t.as_str()),
            Self::Picture(img) => cb.set_image(ImageData {
                width: img.width,
                height: img.height,
                bytes: img.bytes.as_ref().into(),
            }),
        }
    }
}

#[derive(Default)]
struct State {
    enabled: bool,
    unavailable: bool,
    receipt: Option<(u64, bool)>,
    epoch: u64,
    revision: u64,
    local: Option<Payload>,
    remote: Option<(u64, Payload)>,
    notice: Option<String>,
}
#[derive(Clone, Default)]
pub(super) struct Mailbox(Arc<Mutex<State>>);
impl Mailbox {
    #[cfg(test)]
    pub fn received(&self) -> Option<Payload> {
        let mut s = self.0.lock().unwrap();
        let (id, p) = s.remote.take()?;
        s.receipt = Some((id, true));
        Some(p)
    }
    pub fn receipt(&self) -> Option<(u64, bool)> {
        self.0.lock().unwrap().receipt.take()
    }
    #[cfg(test)]
    pub fn copied(&self, value: Payload) {
        self.0.lock().unwrap().local = Some(value);
    }
    pub fn enable(&self, enabled: bool) {
        let mut s = self.0.lock().unwrap();
        *s = State {
            enabled,
            epoch: s.epoch + 1,
            ..State::default()
        };
    }
    pub fn invalidate(&self) {
        let mut s = self.0.lock().unwrap();
        s.remote = None;
        s.revision = 0;
    }
    pub fn apply(&self, id: u64, payload: Payload) -> bool {
        let mut s = self.0.lock().unwrap();
        if !s.enabled || s.local.is_some() {
            return false;
        }
        if s.unavailable {
            s.receipt = Some((id, false));
            return true;
        }
        s.remote = Some((id, payload));
        s.revision = id;
        true
    }
    pub fn take(&self) -> (Option<Payload>, Option<String>) {
        let mut s = self.0.lock().unwrap();
        (s.local.take(), s.notice.take())
    }
    pub fn watch(&self) {
        let weak = Arc::downgrade(&self.0);
        thread::spawn(move || {
            let mut active = None;
            let mut epoch = 0;
            loop {
                thread::sleep(Duration::from_millis(100));
                let Some(state) = weak.upgrade() else { break };
                let (on, version) = {
                    let s = state.lock().unwrap();
                    (s.enabled, s.epoch)
                };
                if !on {
                    active = None;
                    continue;
                }
                if version != epoch {
                    epoch = version;
                    active = Monitor::start().ok();
                    if active.is_none() {
                        let mut s = state.lock().unwrap();
                        if s.epoch == epoch {
                            s.unavailable = true;
                            s.notice = Some("系统剪贴板不可用".into());
                            if let Some((id, _)) = s.remote.take() {
                                s.receipt = Some((id, false));
                            }
                        }
                    }
                }
                if let Some(monitor) = &mut active
                    && let Err(message) = monitor.poll(&state, epoch)
                {
                    let mut s = state.lock().unwrap();
                    if s.epoch == epoch {
                        s.notice = Some(message.to_owned());
                    }
                }
            }
        });
    }
}

#[cfg(windows)]
struct Changes(u32);
#[cfg(windows)]
impl Changes {
    fn start() -> Option<Self> {
        Some(Self(unsafe {
            windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber()
        }))
    }
    fn changed(&mut self) -> bool {
        let next =
            unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() };
        next != std::mem::replace(&mut self.0, next)
    }
}
#[cfg(target_os = "linux")]
struct Changes(x11rb::rust_connection::RustConnection);
#[cfg(target_os = "linux")]
impl Changes {
    fn start() -> Option<Self> {
        use x11rb::{
            connection::Connection,
            protocol::{
                xfixes::{ConnectionExt as _, SelectionEventMask},
                xproto::ConnectionExt as _,
            },
        };
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return None;
        }
        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots[screen].root;
        let clipboard = conn
            .intern_atom(false, b"CLIPBOARD")
            .ok()?
            .reply()
            .ok()?
            .atom;
        conn.xfixes_query_version(5, 0).ok()?.reply().ok()?;
        conn.xfixes_select_selection_input(
            root,
            clipboard,
            SelectionEventMask::SET_SELECTION_OWNER,
        )
        .ok()?
        .check()
        .ok()?;
        Some(Self(conn))
    }
    fn changed(&mut self) -> bool {
        use x11rb::connection::Connection;
        let mut changed = false;
        while let Ok(Some(e)) = self.0.poll_for_event() {
            if matches!(e, x11rb::protocol::Event::XfixesSelectionNotify(_)) {
                changed = true;
            }
        }
        changed
    }
}

struct Monitor {
    cb: Clipboard,
    changes: Option<Changes>,
    previous: Option<[u8; 32]>,
    baseline: bool,
    retry: u8,
    scans: u8,
}
impl Monitor {
    fn start() -> Result<Self, arboard::Error> {
        let cb = Clipboard::new()?;
        let changes = Changes::start();
        let baseline = changes.is_none();
        Ok(Self {
            cb,
            changes,
            previous: None,
            baseline,
            retry: 0,
            scans: 0,
        })
    }
    fn read(&mut self) -> Result<Option<Content>, arboard::Error> {
        use arboard::Error::ContentNotAvailable;
        if self
            .cb
            .get()
            .file_list()
            .is_ok_and(|paths| !paths.is_empty())
        {
            return Ok(None);
        }
        match self.cb.get_text() {
            Ok(t) if !t.is_empty() => return Ok(Some(Content::Text(t))),
            Ok(_) | Err(ContentNotAvailable) => (),
            Err(e) => return Err(e),
        }
        match self.cb.get_image() {
            Ok(img) => Ok(Some(Content::Picture(img))),
            Err(ContentNotAvailable) => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn poll(&mut self, state: &Mutex<State>, epoch: u64) -> Result<(), &'static str> {
        self.scans = self.scans.wrapping_add(1);
        let pending = state.lock().unwrap().remote.is_some();
        let changed = self.changes.as_mut().map_or(
            self.baseline || pending || self.scans.is_multiple_of(6),
            Changes::changed,
        );
        if changed || self.retry != 0 {
            let local = match self.read() {
                Ok(v) => {
                    self.retry = 0;
                    v
                }
                Err(_) if self.retry < 4 => {
                    self.retry += 1;
                    return Ok(());
                }
                Err(_) => {
                    self.retry = 0;
                    return Err("暂时无法读取剪贴板");
                }
            };
            let fingerprint = local.as_ref().map(Content::fingerprint);
            let fresh = !self.baseline && fingerprint != self.previous;
            self.previous = fingerprint;
            self.baseline = false;
            if fresh && let Some(content) = local {
                let payload = content.encode()?;
                let mut s = state.lock().unwrap();
                if s.epoch == epoch && s.enabled {
                    s.local = Some(payload);
                    s.remote = None;
                    s.revision = 0;
                }
                return Ok(());
            }
        }
        let incoming = {
            let mut s = state.lock().unwrap();
            if !s.enabled || s.epoch != epoch {
                return Ok(());
            }
            s.remote.take()
        };
        if let Some((id, data)) = incoming {
            let result = self.write_remote(state, epoch, id, data);
            let mut s = state.lock().unwrap();
            if s.epoch == epoch && s.revision == id {
                s.receipt = Some((id, matches!(result, Ok(true))));
            }
            result?;
        }
        Ok(())
    }
    fn write_remote(
        &mut self,
        state: &Mutex<State>,
        epoch: u64,
        id: u64,
        data: Payload,
    ) -> Result<bool, &'static str> {
        let value = Content::decode(data)?;
        let fingerprint = value.fingerprint();
        for attempt in 0..4 {
            // A newer local copy has precedence over an in-flight PNG.
            if self.changes.as_mut().is_some_and(Changes::changed) {
                self.retry = 1;
                return Ok(false);
            }
            {
                let s = state.lock().unwrap();
                if s.epoch != epoch || !s.enabled || s.revision != id || s.local.is_some() {
                    return Ok(false);
                }
            }
            if value.write(&mut self.cb).is_ok() {
                self.previous = Some(fingerprint);
                return Ok(true);
            }
            if attempt != 3 {
                thread::sleep(Duration::from_millis(40));
            }
        }
        Err("无法写入系统剪贴板")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "Uses a disposable X11 display and replaces its clipboard"]
    fn isolated_x11_text_png_pause_and_no_echo() {
        use std::time::Instant;
        assert_eq!(
            std::env::var("TAUTOG_ISOLATED_X11").unwrap(),
            std::env::var("DISPLAY").unwrap()
        );
        let mut cb = Clipboard::new().unwrap();
        cb.set_text("连接前").unwrap();
        let mailbox = Mailbox::default();
        mailbox.watch();
        mailbox.enable(true);
        let quiet = || {
            thread::sleep(Duration::from_millis(450));
            let (value, error) = mailbox.take();
            assert!(
                value.is_none() && error.is_none(),
                "unexpected update: {error:?}"
            );
        };
        let copied = || {
            let start = Instant::now();
            loop {
                let (value, error) = mailbox.take();
                assert!(error.is_none(), "{error:?}");
                if let Some(data) = value {
                    return data;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "no clipboard update"
                );
                thread::sleep(Duration::from_millis(40));
            }
        };
        quiet();
        cb.set_text("中文\n第二行").unwrap();
        assert_eq!(copied().bytes, "中文\n第二行".as_bytes());
        let remote = Content::Text("来自对端".into()).encode().unwrap();
        assert!(mailbox.apply(2, remote));
        quiet();
        assert_eq!(cb.get_text().unwrap(), "来自对端");
        let picture = Content::Picture(ImageData {
            width: 1024,
            height: 768,
            bytes: vec![191; 1024 * 768 * 4].into(),
        });
        let expected = picture.fingerprint();
        picture.write(&mut cb).unwrap();
        let incoming = copied();
        assert_eq!(incoming.kind, PNG);
        assert_eq!(Content::decode(incoming).unwrap().fingerprint(), expected);
        cb.set_text("测试文本").unwrap();
        assert_eq!(copied().bytes, "测试文本".as_bytes());
        assert!(mailbox.apply(4, picture.encode().unwrap()));
        quiet();
        assert_eq!(
            Content::Picture(cb.get_image().unwrap()).fingerprint(),
            expected
        );
        mailbox.enable(false);
        cb.set_text("暂停时段").unwrap();
        quiet();
        mailbox.enable(true);
        quiet();
        cb.set_text("恢复后").unwrap();
        assert_eq!(copied().bytes, "恢复后".as_bytes());
    }

    #[test]
    fn text_and_rgba_round_trip_without_echo() {
        let text = Content::Text("中文\r\n多行".into());
        let fingerprint = text.fingerprint();
        assert_eq!(
            Content::Text("中文\n多行".into()).fingerprint(),
            fingerprint
        );
        assert_eq!(
            Content::decode(text.encode().unwrap())
                .unwrap()
                .fingerprint(),
            fingerprint
        );
        let p = Content::Picture(ImageData {
            width: 2,
            height: 1,
            bytes: vec![0, 12, 34, 56, 78, 90, 111, 255].into(),
        });
        let hash = p.fingerprint();
        assert_eq!(
            Content::decode(p.encode().unwrap()).unwrap().fingerprint(),
            hash
        );
        assert!(!permitted(TEXT, MAX_TEXT + 1));
        assert!(!permitted(PNG, MAX_PNG + 1));
        assert!(check_dimensions(8000, 4000).is_ok());
        assert!(check_dimensions(8000, 4001).is_err());
        assert!(
            Content::decode(Payload {
                kind: PNG,
                bytes: vec![1; 40]
            })
            .is_err()
        );
    }
}
