//! Local transcript of visible terminal text and submitted public commands.
//! The writer never sees raw keyboard events or the Bluetooth handshake.
use super::session::config_file;
use ::time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
use eframe::egui::*;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
const BEIJING: UtcOffset = match UtcOffset::from_hms(8, 0, 0) {
    Ok(offset) => offset,
    Err(_) => unreachable!(),
};
fn local(ms: u64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
        .to_offset(BEIJING)
}
fn stamp(t: OffsetDateTime) -> String {
    format!(
        "{} {:02}:{:02}:{:02}.{:03}",
        t.date(),
        t.hour(),
        t.minute(),
        t.second(),
        t.millisecond()
    )
}
pub(super) fn timestamp(ms: u64) -> String {
    stamp(local(ms))
}
fn stored_time(t: OffsetDateTime) -> String {
    format!("{}+08:00", stamp(t))
}
fn directory() -> io::Result<PathBuf> {
    let path = config_file()
        .ok_or_else(|| io::Error::other("未找到本机用户目录"))?
        .with_file_name("history");
    let mut b = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.recursive(true).create(&path)?;
    Ok(path)
}
fn create(file: &Path) -> io::Result<File> {
    let mut opts = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.create_new(true).write(true).open(file)
}
fn retention(dir: &Path) -> io::Result<u32> {
    match fs::read_to_string(dir.join("days")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(30),
        Err(e) => Err(e),
        Ok(s) => s
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=3650).contains(n))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "日志期限无效，请在历史窗口重新保存",
                )
            }),
    }
}
fn save_days(dir: &Path, days: u32) -> io::Result<()> {
    if !(1..=3650).contains(&days) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let tmp = dir.join(format!("days-{:016x}.tmp", rand::random::<u64>()));
    let mut f = create(&tmp)?;
    let result = (|| {
        write!(f, "{days}")?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, dir.join("days"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
fn files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file = entry.file_name();
        let name = file.to_string_lossy();
        if entry.file_type()?.is_file() && name.starts_with("session-") && name.ends_with(".jsonl")
        {
            names.push(entry.path())
        }
    }
    names.sort();
    Ok(names)
}
fn clean(dir: &Path) -> io::Result<()> {
    let keep = u64::from(retention(dir)?) * 86400;
    for file in files(dir)? {
        if file
            .metadata()?
            .modified()?
            .elapsed()
            .is_ok_and(|v| v.as_secs() > keep)
        {
            fs::remove_file(file)?;
        }
    }
    Ok(())
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    time: String,
    session: String,
    source: String,
    kind: String,
    text: String,
}
impl Row {
    fn line(&self) -> String {
        format!(
            "{} [{}] [{}] {}",
            self.time.trim_end_matches("+08:00"),
            self.source,
            self.kind,
            self.text
        )
    }
}
struct Event(u64, &'static str, &'static str, String);
fn persist(
    dir: &Path,
    rx: mpsc::Receiver<Event>,
    warning: &Mutex<Option<String>>,
) -> io::Result<()> {
    let id = format!("{}-{:016x}", now(), rand::random::<u64>());
    let mut part = 0;
    let mut writer = None;
    let mut size = 0;
    let mut day = None;
    for Event(ms, source, kind, text) in rx {
        let at = local(ms);
        if day != Some(at.date()) || size >= 8 * 1024 * 1024 || writer.is_none() {
            if day != Some(at.date()) {
                *warning.lock().unwrap() = clean(dir).err().map(|e| format!("历史清理失败 · {e}"));
            }
            day = Some(at.date());
            part += 1;
            writer = Some(create(&dir.join(format!("session-{id}-{part:06}.jsonl")))?);
            size = 0;
        }
        let mut bytes = serde_json::to_vec(&Row {
            time: stored_time(at),
            session: id.clone(),
            source: source.into(),
            kind: kind.into(),
            text,
        })?;
        bytes.push(b'\n');
        writer.as_mut().unwrap().write_all(&bytes)?;
        size += bytes.len();
    }
    Ok(())
}
#[derive(Default)]
pub struct Journal {
    pub paused: bool,
    sender: Option<mpsc::SyncSender<Event>>,
    error: Arc<Mutex<Option<String>>>,
    pub warning: Arc<Mutex<Option<String>>>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Journal {
    pub fn diagnostic(&mut self, ms: u64, line: &str) {
        // The server also prints proxy destinations on stderr. Persist only
        // transport counters and stream failures, never arbitrary log lines.
        if line.starts_with("USB IN 提交 ") || line.starts_with("代理流 #") {
            self.record_at(ms, "系统", "诊断", line);
        }
    }
    pub fn finish(&mut self, reason: &str) {
        self.record("系统", "结束", reason);
        self.sender.take();
    }
    pub fn start(&mut self, medium: &str, target: &str) {
        let dir = match directory() {
            Ok(d) => d,
            Err(e) => {
                *self.error.lock().unwrap() = Some(e.to_string());
                return;
            }
        };
        self.open(dir);
        self.record("系统", "连接", &format!("{medium} · {target}"));
    }
    fn open(&mut self, dir: PathBuf) {
        let (send, rx) = mpsc::sync_channel(512);
        self.sender = Some(send);
        let error = self.error.clone();
        let warning = self.warning.clone();
        self.worker = Some(thread::spawn(move || {
            if let Err(e) = persist(&dir, rx, &warning) {
                *error.lock().unwrap() = Some(e.to_string());
            }
        }));
    }
    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }
    pub fn toggle(&mut self) {
        if self.paused {
            self.paused = false;
            self.record("系统", "记录", "恢复记录")
        } else {
            self.record("系统", "记录", "暂停记录");
            self.paused = true;
        }
    }
    pub fn record(&mut self, source: &'static str, kind: &'static str, text: &str) {
        self.record_at(now(), source, kind, text)
    }
    fn record_at(&mut self, ms: u64, source: &'static str, kind: &'static str, text: &str) {
        if !self.paused
            && let Some(tx) = &self.sender
            && tx
                .try_send(Event(ms, source, kind, text.to_string()))
                .is_err()
        {
            self.sender = None;
            self.error
                .lock()
                .unwrap()
                .get_or_insert_with(|| "写入队列已满或文件不可用，已停止记录".into());
        }
    }
}
impl Drop for Journal {
    fn drop(&mut self) {
        self.finish("会话记录结束，未收到退出原因");
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
#[derive(Default, Clone)]
struct Query {
    session: String,
    date: String,
    keyword: String,
    source: usize,
    page: usize,
}
const SOURCES: [&str; 4] = ["全部", "人工", "Agent", "系统"];
const PAGE: usize = 120;
#[derive(Default)]
struct Results {
    lines: Vec<String>,
    count: usize,
    note: String,
}
fn search(dir: &Path, q: &Query, export: Option<&str>) -> io::Result<Results> {
    let Some(ext) = export else {
        return scan_rows(dir, q, None);
    };
    let stem = format!("export-{}-{:016x}", now(), rand::random::<u64>());
    let path = dir.join(format!("{stem}.{ext}"));
    let tmp = dir.join(format!(".{stem}.tmp"));
    let mut file = create(&tmp)?;
    let result = (|| {
        let mut report = scan_rows(dir, q, Some((&mut file, ext)))?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &path)?;
        report.note = format!("已导出到 {}{}", path.display(), report.note);
        Ok(report)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
fn scan_rows(dir: &Path, q: &Query, mut dest: Option<(&mut File, &str)>) -> io::Result<Results> {
    let mut result = Results::default();
    // Reassemble adjacent output from the same source, even across rotated
    // files. A PTY pipe read is not a logical transcript boundary.
    let mut pending: Option<Row> = None;
    let needle = q.keyword.trim();
    let mut emit = |row: &Row| -> io::Result<()> {
        if !row.session.contains(q.session.trim())
            || !row.time.starts_with(q.date.trim())
            || (q.source != 0 && row.source != SOURCES[q.source])
            || !row.text.contains(needle)
        {
            return Ok(());
        }
        if result.count / PAGE == q.page {
            result
                .lines
                .push(format!("{} · {}", row.session, row.line()))
        }
        result.count += 1;
        if let Some((out, ext)) = &mut dest {
            if *ext == "txt" {
                writeln!(
                    out,
                    "[{}] {} +08:00 [{}] [{}] {}",
                    row.session,
                    row.time.trim_end_matches("+08:00"),
                    row.source,
                    row.kind,
                    row.text
                )?
            } else {
                serde_json::to_writer(&mut **out, row)?;
                out.write_all(b"\n")?
            }
        }
        Ok(())
    };
    let mut skipped = 0;
    let paths = files(dir)?;
    for path in paths {
        let mut content = BufReader::new(File::open(path)?);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            use std::io::Read;
            if content
                .by_ref()
                .take(256 * 1024)
                .read_until(b'\n', &mut buf)?
                == 0
            {
                break;
            }
            let row = if !buf.ends_with(b"\n") {
                content.skip_until(b'\n')?;
                None
            } else {
                buf.trim_ascii_start()
                    .starts_with(b"{")
                    .then(|| serde_json::from_slice::<Row>(&buf).ok())
                    .flatten()
                    .and_then(|mut row| {
                        // Normalize the instant before date filtering and line reassembly.
                        let at = OffsetDateTime::parse(&row.time, &Rfc3339).ok()?;
                        row.time = stored_time(at.checked_to_offset(BEIJING)?);
                        Some(row)
                    })
            };
            let Some(row) = row else {
                if let Some(last) = pending.take() {
                    emit(&last)?
                }
                skipped += 1;
                continue;
            };
            if pending.as_ref().is_some_and(|last| {
                row.kind != "输出"
                    || row.session != last.session
                    || row.source != last.source
                    || row.time.get(..10) != last.time.get(..10)
            }) {
                emit(&pending.take().unwrap())?
            }
            if row.kind != "输出" {
                emit(&row)?;
                continue;
            }
            for piece in row.text.split_inclusive('\n') {
                let line = pending.get_or_insert_with(|| Row {
                    time: row.time.clone(),
                    source: row.source.clone(),
                    kind: row.kind.clone(),
                    session: row.session.clone(),
                    text: String::new(),
                });
                line.text.push_str(piece);
                if piece.ends_with('\n') {
                    emit(&pending.take().unwrap())?;
                } else if line.text.len() >= 32768 + needle.len() {
                    // Bound long lines. Keep a possible partial keyword at
                    // the boundary, without duplicating text in the export.
                    let mut at = line
                        .text
                        .len()
                        .saturating_sub(needle.len().saturating_sub(1));
                    while !line.text.is_char_boundary(at) {
                        at -= 1
                    }
                    if !needle.is_empty()
                        && let Some((pos, _)) = line
                            .text
                            .match_indices(needle)
                            .find(|(pos, _)| *pos < at && *pos + needle.len() > at)
                    {
                        at = pos + needle.len();
                    }
                    let tail = line.text.split_off(at);
                    emit(line)?;
                    if tail.is_empty() {
                        pending = None
                    } else {
                        line.text = tail;
                        line.time.clone_from(&row.time)
                    }
                }
            }
        }
    }
    if let Some(last) = pending {
        emit(&last)?
    }
    if skipped > 0 {
        result
            .note
            .push_str(&format!(" 已跳过 {skipped} 条未完成或无效记录"))
    }
    Ok(result)
}
#[derive(Default)]
pub struct Browser {
    pub(super) open: bool,
    days: u32,
    policy_status: String,
    query: Query,
    result: Results,
    wait: Option<mpsc::Receiver<io::Result<Results>>>,
}
impl Browser {
    pub fn show(&mut self) {
        self.open = true;
        self.policy_status.clear();
        self.days = directory().and_then(|p| retention(&p)).unwrap_or_else(|e| {
            self.policy_status = e.to_string();
            30
        });
        self.request(None);
    }
    fn request(&mut self, ext: Option<&'static str>) {
        if self.wait.is_some() {
            return;
        }
        let q = self.query.clone();
        let (tx, rx) = mpsc::channel();
        self.wait = Some(rx);
        thread::spawn(move || {
            let _ = tx.send(directory().and_then(|dir| search(&dir, &q, ext)));
        });
    }
    pub fn draw(&mut self, ctx: &Context) {
        if !self.open {
            return;
        }
        if let Some(rx) = &self.wait {
            ctx.request_repaint_after(std::time::Duration::from_millis(80));
            if let Ok(r) = rx.try_recv() {
                self.wait = None;
                self.result = r.unwrap_or_else(|e| Results {
                    note: e.to_string(),
                    ..Default::default()
                });
            }
        }
        let mut open = true;
        Window::new("会话历史 · 北京时间 (UTC+8)").open(&mut open).default_size([820.,490.]).show(ctx,|ui|{
            ui.label("服务端记录系统事件。客户端还记录可见回显和输出，可能含敏感文本。导出文件请自行保管。");
            ui.add_enabled_ui(self.wait.is_none(), |ui|{
                ui.horizontal_wrapped(|ui|{
                    ui.add(TextEdit::singleline(&mut self.query.session).hint_text("会话编号").desired_width(115.));
                    ui.add(TextEdit::singleline(&mut self.query.date).hint_text("YYYY-MM-DD").desired_width(108.));
                    ui.add(TextEdit::singleline(&mut self.query.keyword).hint_text("关键词").desired_width(155.));
                    ComboBox::from_id_salt("source").selected_text(SOURCES[self.query.source]).show_ui(ui,|ui|{
                        for (i,name) in SOURCES.iter().enumerate(){ui.selectable_value(&mut self.query.source,i,*name);}
                    });
                    if ui.button("查询").clicked(){self.query.page=0;self.request(None)}
                    for ext in ["txt","jsonl"]{if ui.button(format!("导出 {ext}")).clicked(){self.query.page=0;self.request(Some(ext))}}
                });
                ui.horizontal_wrapped(|ui|{
                    ui.label(format!("{} 条 · 第 {} 页",self.result.count,self.query.page+1));
                    if ui.add_enabled(self.query.page>0,Button::new("上一页")).clicked(){self.query.page-=1;self.request(None)}
                    if ui.add_enabled((self.query.page+1)*PAGE<self.result.count,Button::new("下一页")).clicked(){self.query.page+=1;self.request(None)}
                    ui.label("保留");
                    ui.add(DragValue::new(&mut self.days).range(1..=3650).suffix(" 天"));
                    if ui.button("保存期限").clicked(){
                        self.policy_status=match directory().and_then(|p|save_days(&p,self.days)){
                            Ok(())=>"已保存，下次创建记录时清理".into(),Err(e)=>e.to_string()
                        }
                    }
                });
            });
            if self.wait.is_some(){ui.spinner();}
            ui.label(&self.policy_status); ui.label(&self.result.note);
            ScrollArea::vertical().show(ui,|ui|{for line in &self.result.lines{ui.monospace(line);}});
        });
        self.open = open;
    }
}

#[cfg(test)]
mod tests {
    use super::super::input::Input;
    use super::*;
    #[test]
    fn invalid_retention_never_deletes() {
        let dir = std::env::temp_dir().join(format!("tautog-{:016x}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        let record = dir.join("session-test.jsonl");
        create(&record)
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
        assert_eq!(retention(&dir).unwrap(), 30);
        fs::write(dir.join("days"), "").unwrap();
        assert!(clean(&dir).is_err() && record.exists());
        save_days(&dir, 365).unwrap();
        assert_eq!(retention(&dir).unwrap(), 365);
        clean(&dir).unwrap();
        assert!(!record.exists());
        fs::remove_file(dir.join("days")).unwrap();
        fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn array_is_not_a_history_record() {
        let dir = std::env::temp_dir().join(format!("tautog-{:016x}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        let file = dir.join("session-test.jsonl");
        fs::write(&file, " [\"t\",\"s\",\"人工\",\"输出\",\"x\"]\n").unwrap();
        let res = search(&dir, &Query::default(), None).unwrap();
        assert_eq!(res.count, 0);
        assert!(res.note.contains("跳过 1"));
        fs::remove_file(file).unwrap();
        fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn keyword_crosses_fragments_but_not_an_interruption() {
        let dir = std::env::temp_dir().join(format!("tautog-{:016x}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        {
            let mut j = Journal::default();
            j.open(dir.clone());
            j.record("人工", "输出", "abc");
            j.record("人工", "输出", "def\n");
            j.record("人工", "输出", "abc");
            j.toggle();
            j.toggle();
            j.record("人工", "输出", "def\n");
            j.record("人工", "输出", "abc");
            j.record("Agent", "输出", "def\n");
        }
        let q = Query {
            keyword: "abcdef".into(),
            ..Default::default()
        };
        for ext in [None, Some("jsonl"), Some("txt")] {
            let result = search(&dir, &q, ext).unwrap();
            assert_eq!(result.count, 1);
            assert!(result.lines[0].contains("abcdef"));
        }
        for f in fs::read_dir(&dir).unwrap() {
            let path = f.unwrap().path();
            if path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("export-")
            {
                assert!(fs::read_to_string(&path).unwrap().contains("abcdef"))
            }
            fs::remove_file(path).unwrap()
        }
        fs::remove_dir(dir).unwrap()
    }
    #[test]
    fn diagnostics_exclude_destinations_and_keep_the_actual_exit_once() {
        let dir = std::env::temp_dir().join(format!("tautog-{:016x}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        {
            let mut j = Journal::default();
            j.open(dir.clone());
            j.diagnostic(now(), "代理连接 #7  private.test:443");
            j.diagnostic(now(), "USB IN 提交 123");
            j.diagnostic(now(), "代理流 #7 发送转发停滞 60 秒");
            j.toggle();
            j.diagnostic(now(), "代理流 #8 paused");
            j.toggle();
            j.finish("无线链路已断开 · 原因 10");
        }
        let files = files(&dir).unwrap();
        assert_eq!(files.len(), 1);
        let data = fs::read_to_string(&files[0]).unwrap();
        assert!(data.contains("USB IN 提交 123") && data.contains("代理流 #7"));
        assert!(data.contains("原因 10") && !data.contains("未收到退出原因"));
        assert!(!data.contains("private.test") && !data.contains("paused"));
        fs::remove_file(&files[0]).unwrap();
        fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn beijing_midnight_rotates_and_normalizes_before_filter_and_export() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let at = |s| OffsetDateTime::parse(s, &Rfc3339).unwrap().unix_timestamp() as u64 * 1000;
        let midnight = at("2026-12-31T16:00:00Z");
        for (ms, text) in [
            (midnight - 1, "年末"),
            (midnight, "新年"),
            (midnight + 8 * 3600000, "早上"),
        ] {
            tx.send(Event(ms, "人工", "输出", text.into())).unwrap();
        }
        drop(tx);
        persist(dir.path(), rx, &Mutex::default()).unwrap();
        let paths = files(dir.path()).unwrap();
        assert_eq!(paths.len(), 2);
        assert!(
            fs::read_to_string(&paths[0])
                .unwrap()
                .contains("2026-12-31 23:59:59.999+08:00")
        );
        let old = dir.path().join("session-utc.jsonl");
        let raw = r#"{"time":"2026-12-31 16:00:01.012Z","session":"a","source":"系统","kind":"记录","text":"旧记录"}"#;
        fs::write(&old, format!("{raw}\n")).unwrap();
        let q = Query {
            date: "2027-01-01".into(),
            ..Default::default()
        };
        for ext in [None, Some("txt"), Some("jsonl")] {
            let result = search(dir.path(), &q, ext).unwrap();
            assert_eq!(result.count, 2);
            assert!(result.lines[0].contains("新年早上"));
            assert!(result.lines[1].contains("2027-01-01 00:00:01.012"));
        }
        for file in fs::read_dir(dir.path()).unwrap().flatten() {
            if file.file_name().to_string_lossy().starts_with("export-") {
                let body = fs::read_to_string(file.path()).unwrap();
                assert!(
                    body.contains("+08:00") && body.contains("旧记录") && !body.contains("年末")
                );
            }
        }
        assert_eq!(fs::read_to_string(old).unwrap(), format!("{raw}\n"));
        assert_eq!(
            timestamp(at("2024-02-29T16:00:00Z")),
            "2024-03-01 00:00:00.000"
        );
    }
    #[test]
    fn visible_only_and_export() {
        assert_eq!(timestamp(0), "1970-01-01 08:00:00.000");
        let dir = std::env::temp_dir().join(format!("tautog-{:016x}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        {
            let tx = Input::default();
            tx.1.lock().unwrap().journal().open(dir.clone());
            tx.keys(b"hidden-password\r").unwrap();
            let mut c = tx.1.lock().unwrap();
            c.feed(b"\x1b]0;not-a-title\x07\x1b[32mvisible\x1b[0m\n");
            c.journal().toggle();
            c.feed(b"paused-value\n");
            c.journal().toggle();
            c.journal().record("Agent", "命令", "pwd");
        }
        let q = Query {
            source: 2,
            keyword: "pwd".into(),
            ..Default::default()
        };
        assert_eq!(search(&dir, &q, Some("txt")).unwrap().count, 1);
        let all = search(&dir, &Query::default(), Some("jsonl")).unwrap();
        assert_eq!(all.count, 5);
        for path in fs::read_dir(&dir).unwrap() {
            let f = path.unwrap().path();
            let data = fs::read_to_string(&f).unwrap();
            assert!(
                !data.contains("password")
                    && !data.contains("not-a-title")
                    && !data.contains("paused-value")
            );
            assert!(data.contains("pwd"));
            if f.extension().unwrap() == "jsonl" {
                assert!(data.contains("visible"))
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(&f).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
            fs::remove_file(f).unwrap();
        }
        fs::remove_dir(dir).unwrap()
    }
}
