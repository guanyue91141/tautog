use super::input::Input;
use crate::lifecycle::{End, Event, PREFIX};
pub use crate::proxy::SessionStats;
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
};
#[cfg(windows)]
pub const SHELLS: [&str; 3] = ["CMD", "PowerShell", "Windows PowerShell（无配置）"];
#[cfg(target_os = "linux")]
pub const SHELLS: [&str; 3] = ["Bash", "Zsh", "Sh"];
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub wireless: bool,
    pub board: String,
    pub server: bool,
    pub mac: String,
    pub shell: usize,
    pub channel: u8,
    pub chunk: u8,
    pub timeout: u8,
    pub connect: u8,
    pub font: u8,
    pub proxy_enabled: bool,
    pub allow_proxy: bool,
    pub proxy_port: u16,
    pub fixed_code: String,
    remembered: std::collections::BTreeMap<String, String>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            wireless: false,
            board: String::new(),
            server: cfg!(target_os = "linux"),
            mac: String::new(),
            shell: 0,
            channel: crate::CHANNEL,
            chunk: 8,
            timeout: 15,
            connect: 18,
            font: 15,
            proxy_enabled: false,
            allow_proxy: false,
            proxy_port: crate::PROXY_PORT,
            fixed_code: String::new(),
            remembered: Default::default(),
        }
    }
}
#[cfg(target_os = "linux")]
fn linux_root(xdg: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    xdg.filter(|p| p.is_absolute())
        .or_else(|| home.filter(|p| p.is_absolute()).map(|p| p.join(".config")))
}
pub(super) fn config_file() -> Option<PathBuf> {
    #[cfg(windows)]
    let root = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    #[cfg(target_os = "linux")]
    let root = linux_root(
        env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        env::var_os("HOME").map(PathBuf::from),
    );
    root.map(|p| p.join("tautog").join("settings.json"))
}
#[cfg(target_os = "linux")]
#[test]
fn config_root_never_depends_on_launch_directory() {
    for path in [None, Some("".into()), Some("relative".into())] {
        assert_eq!(
            linux_root(path.clone(), Some("/home/user".into())),
            Some("/home/user/.config".into())
        );
        assert_eq!(linux_root(path, Some(".".into())), None);
    }
    assert_eq!(
        linux_root(Some("/configs".into()), None),
        Some("/configs".into())
    );
}
// Serde also accepts positional arrays for structs. These records require named fields.
fn decode_object<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    if !bytes.trim_ascii_start().starts_with(b"{") {
        return None;
    }
    serde_json::from_slice(bytes).ok()
}
fn valid_code(code: &str) -> bool {
    crate::parse_pin(code.as_bytes()).is_ok()
}
impl Config {
    pub fn saved_code(&self) -> Option<&str> {
        if self.wireless {
            return None;
        }
        self.remembered
            .get(&self.mac.trim().to_ascii_uppercase())
            .map(String::as_str)
    }
    pub fn remember(&mut self, value: Option<&str>) {
        if self.wireless {
            return;
        }
        let key = self.mac.trim().to_ascii_uppercase();
        if let Some(code) = value {
            self.remembered.insert(key, code.into());
        } else {
            self.remembered.remove(&key);
        }
    }
    pub fn load() -> io::Result<Self> {
        let path = config_file().ok_or_else(|| io::Error::other("找不到用户配置目录"))?;
        match fs::read(path) {
            Ok(bytes) => Self::decode(&bytes),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }
    fn decode(bytes: &[u8]) -> io::Result<Self> {
        // Do not echo settings values (including saved codes) in GUI or MCP errors.
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "settings.json 格式或参数无效");
        let cfg: Self = decode_object(bytes).ok_or_else(invalid)?;
        if !(1..=30).contains(&cfg.channel)
            || !(1..=8).contains(&cfg.chunk)
            || !(3..=120).contains(&cfg.timeout)
            || !(5..=90).contains(&cfg.connect)
            || cfg.shell >= SHELLS.len()
            || !(12..=22).contains(&cfg.font)
            || cfg.proxy_port == 0
            || (!cfg.board.is_empty() && !crate::wireless::valid_serial(&cfg.board))
            || (!cfg.mac.is_empty() && crate::address(cfg.mac.trim()).is_none())
            || (!cfg.fixed_code.is_empty() && !valid_code(&cfg.fixed_code))
            || cfg.remembered.iter().any(|(mac, code)| {
                crate::address(mac).is_none()
                    || mac != &mac.to_ascii_uppercase()
                    || !valid_code(code)
            })
        {
            return Err(invalid());
        }
        Ok(cfg)
    }
    fn encode(&self) -> io::Result<Vec<u8>> {
        // Editing a target invalidates the saved choice immediately. Keep
        // incomplete text in the form only, even if another option is saved.
        let mut saved = self.clone();
        if crate::address(saved.mac.trim()).is_none() {
            saved.mac.clear();
        }
        if !valid_code(&saved.fixed_code) {
            saved.fixed_code.clear();
        }
        Ok(serde_json::to_vec_pretty(&saved)?)
    }
    pub fn save(&self) -> io::Result<()> {
        let path = config_file().ok_or_else(|| io::Error::other("找不到用户配置目录"))?;
        let dir = path.parent().unwrap();
        let mut dirs = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dirs.mode(0o700);
        }
        dirs.recursive(true).create(dir)?;
        let data = self.encode()?;
        let tmp = dir.join(format!("settings.json.tmp.{}", std::process::id()));
        let mut options = fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let write_result = (|| -> io::Result<()> {
            let mut file = options.create(true).truncate(true).write(true).open(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(&data)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &path)
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_result
    }
    pub fn command(&self) -> io::Result<Command> {
        let exe = env::current_exe()?;
        let mac = self.mac.trim();
        if self.wireless && !crate::wireless::valid_serial(&self.board) {
            return Err(io::Error::other("请选择本机无线板卡"));
        }
        if !self.wireless && crate::address(mac).is_none() {
            return Err(io::Error::other("请选择已配对的对端，或输入有效蓝牙地址"));
        }
        let mut c = Command::new(exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(0x08000000);
        }
        let channel = self.channel.to_string();
        c.args([
            if self.wireless {
                if self.server {
                    "--s2-serve"
                } else {
                    "--s2-client"
                }
            } else if self.server {
                "--bt-serve"
            } else {
                "--bt-client"
            },
            if self.wireless { &self.board } else { mac },
            if self.wireless { "v3" } else { &channel },
            &self.chunk.to_string(),
            &self.timeout.to_string(),
            &self.shell.to_string(),
            &self.connect.to_string(),
        ]);
        if self.server && self.allow_proxy {
            c.arg("--allow-proxy");
        } else if !self.server && self.proxy_enabled {
            c.args(["--socks", &self.proxy_port.to_string()]);
        }
        Ok(c)
    }
}

pub enum Msg {
    InputError(super::input::InputError),
    OutputError(String),
    Log(u64, String),
    Stats(SessionStats),
    State(Event),
    Exit(End, String),
}
pub struct Session {
    child: Child,
    pub desktop: Option<crate::stop_pipe::Port>,
    stop_writer: Option<io::PipeWriter>,
    pub id: u64,
    outcome: Option<(End, String)>,
    closing: Option<std::time::Instant>,
    pub tx: Input,
    pub rx: Receiver<Msg>,
    pub server: bool,
}
impl Session {
    #[cfg(test)]
    pub fn finished_worker(id: u64, server: bool) -> (Self, mpsc::SyncSender<Msg>) {
        #[cfg(windows)]
        let mut child = {
            use std::os::windows::process::CommandExt;
            Command::new("cmd.exe")
                .args(["/D", "/C", "exit", "0"])
                .creation_flags(0x08000000)
                .spawn()
                .unwrap()
        };
        #[cfg(target_os = "linux")]
        let mut child = Command::new("/bin/true").spawn().unwrap();
        child.wait().unwrap();
        let (msg, rx) = mpsc::sync_channel(8);
        (
            Self {
                child,
                desktop: None,
                stop_writer: None,
                id,
                outcome: None,
                closing: None,
                tx: Input::default(),
                rx,
                server,
            },
            msg,
        )
    }

    pub fn start(
        id: u64,
        cfg: &Config,
        pin: &str,
        ctx: &egui::Context,
        screen: super::terminal::Screen,
    ) -> io::Result<Self> {
        if !cfg.wireless && !valid_code(pin) {
            return Err(io::Error::other("请输入 6 位数字配对码"));
        }
        let command = cfg.command()?;
        let medium = if cfg.wireless { "S2" } else { "蓝牙" };
        let target = if cfg.wireless {
            cfg.board.clone()
        } else if cfg.server {
            "本机".into()
        } else {
            cfg.mac.clone()
        };
        let pin_bytes = if cfg.wireless {
            Vec::new()
        } else {
            pin.as_bytes().to_vec()
        };
        Self::launch(
            id,
            cfg.server,
            (medium, &target),
            command,
            &pin_bytes,
            ctx,
            screen,
        )
    }

    pub fn start_public(
        id: u64,
        cfg: &Config,
        settings: &crate::public::Settings,
        remote: &str,
        ctx: &egui::Context,
        screen: super::terminal::Screen,
    ) -> io::Result<Self> {
        settings.save()?;
        let (command, target) = if cfg.server {
            if !crate::public::valid_name(&settings.name) {
                return Err(io::Error::other("请先填写公网注册名称"));
            }
            (
                crate::public::serve_command(
                    &cfg.board,
                    cfg.chunk,
                    cfg.timeout,
                    u8::try_from(cfg.shell).unwrap_or(0),
                    cfg.connect,
                    cfg.allow_proxy,
                )?,
                cfg.board.clone(),
            )
        } else {
            if !settings.has_key() {
                return Err(io::Error::other("请先导入客户端私钥"));
            }
            let socks = cfg.proxy_enabled.then_some(cfg.proxy_port);
            (
                crate::public::client_command(remote, cfg.chunk, cfg.timeout, cfg.connect, socks)?,
                remote.to_owned(),
            )
        };
        Self::launch(id, cfg.server, ("公网", &target), command, b"", ctx, screen)
    }

    fn launch(
        id: u64,
        server: bool,
        (medium, target): (&str, &str),
        mut command: Command,
        pin: &[u8],
        ctx: &egui::Context,
        screen: super::terminal::Screen,
    ) -> io::Result<Self> {
        command
            .env("TAUTOG_SESSION", id.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (mut child, stop_writer, desktop) = crate::stop_pipe::spawn(&mut command, pin)?;
        let (msg, rx) = mpsc::sync_channel(128);
        let tx = Input::default();
        let input = child.stdin.take().unwrap();
        // Only the client routes terminal bytes to Console::display. The
        // server journal receives system diagnostics only.
        let role = if server { "服务端" } else { "客户端" };
        tx.1.lock()
            .unwrap()
            .journal()
            .start(&format!("{role} {medium}"), target);
        let keys = tx.clone();
        thread::spawn(move || keys.forward(input));
        let mut out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        let send = msg.clone();
        let replies = tx.clone();
        let client = !server;
        let wake = ctx.clone();
        thread::spawn(move || {
            if client {
                // Fixed-length private worker header precedes every PTY byte.
                let mut header = [0; 16];
                if out.read_exact(&mut header).is_err() {
                    return;
                }
                replies
                    .1
                    .lock()
                    .unwrap()
                    .configure(u128::from_be_bytes(header));
            }
            let mut buf = [0u8; 8192];
            loop {
                match out.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let visible;
                        let bytes = if client {
                            visible = replies.1.lock().unwrap().display(&buf[..n]);
                            &visible[..]
                        } else {
                            &buf[..n]
                        };
                        if let Err(err) = screen.feed(bytes, &replies) {
                            let _ = send.try_send(Msg::InputError(err));
                        }
                        wake.request_repaint();
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        let _ = send.send(Msg::OutputError(format!("终端输出读取失败 {e}")));
                        wake.request_repaint();
                        break;
                    }
                }
            }
        });
        let wake = ctx.clone();
        let diagnostics = tx.clone();
        thread::spawn(move || {
            let mut latest = None;
            for line in BufReader::new(err).split(b'\n').map_while(Result::ok) {
                let text = String::from_utf8_lossy(&line);
                let trimmed = text.trim();
                let item = if let Some(json) = trimmed.strip_prefix(PREFIX) {
                    let Some(event) = decode_object::<Event>(json.as_bytes()) else {
                        continue;
                    };
                    if event.id != id {
                        continue;
                    }
                    Msg::State(event)
                } else if let Some(json) = trimmed.strip_prefix(crate::proxy::STATS_PREFIX) {
                    let Some(stats) = decode_object::<SessionStats>(json.as_bytes()) else {
                        continue;
                    };
                    latest = Some((stats.total, stats.tx, stats.rx));
                    Msg::Stats(stats)
                } else {
                    let ms = super::history::now();
                    diagnostics
                        .1
                        .lock()
                        .unwrap()
                        .journal()
                        .diagnostic(ms, trimmed);
                    Msg::Log(ms, trimmed.to_owned())
                };
                // Reserve reliable delivery for lifecycle events. Telemetry
                // and logs must never stop the worker when painting pauses.
                if !matches!(item, Msg::State(_)) {
                    let _ = msg.try_send(item);
                } else if msg.send(item).is_err() {
                    break;
                }
                wake.request_repaint();
            }
            if let Some((total, tx, rx)) = latest
                && total > 0
            {
                diagnostics.1.lock().unwrap().journal().record(
                    "系统",
                    "诊断",
                    &format!("末次代理采样 · 累计连接 {total}，发 {tx} B，收 {rx} B"),
                );
            }
        });
        Ok(Self {
            child,
            desktop: Some(desktop),
            stop_writer: Some(stop_writer),
            id,
            outcome: None,
            closing: None,
            tx,
            rx,
            server,
        })
    }
    pub fn stop(&mut self) {
        if self.closing.is_none() {
            self.closing = Some(std::time::Instant::now());
            self.tx.close();
            self.stop_writer.take();
        }
    }
    pub fn poll(&mut self) -> Vec<Msg> {
        let mut items = Vec::new();
        if self
            .closing
            .is_some_and(|t| t.elapsed() >= crate::lifecycle::STOP_LIMIT)
            && matches!(self.child.try_wait(), Ok(None))
        {
            let _ = self.child.kill();
            self.outcome = Some((End::Worker, "关闭超时，已强制回收通信进程".into()));
        }
        for _ in 0..256 {
            match self.rx.try_recv() {
                Ok(Msg::State(ev)) => {
                    if let Some(reason) = ev.end {
                        self.outcome.get_or_insert((reason, ev.message.clone()));
                    }
                    items.push(Msg::State(ev));
                }
                Ok(m) => items.push(m),
                Err(mpsc::TryRecvError::Disconnected) => {
                    if let Ok(Some(status)) = self.child.try_wait() {
                        let (reason, note) = self
                            .outcome
                            .take()
                            .unwrap_or_else(|| (End::Worker, format!("通信进程异常退出 {status}")));
                        self.tx.1.lock().unwrap().journal().finish(&note);
                        items.push(Msg::Exit(reason, note));
                    }
                    break;
                }
                Err(_) => break,
            }
        }
        items
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.tx.close();
        // Normal shutdown has already been reaped by poll. Only window
        // destruction reaches this fallback with a live child.
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        self.stop();
        while self.closing.unwrap().elapsed() < crate::lifecycle::STOP_LIMIT {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            while self.rx.try_recv().is_ok() {}
            thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn s2_uses_only_the_selected_board() {
        let mut c = Config {
            server: false,
            wireless: true,
            fixed_code: "065432".into(),
            ..Default::default()
        };
        assert!(c.command().is_err());
        c.board = "ABCDEF012345".to_owned();
        c.remember(Some("123456"));
        assert!(c.saved_code().is_none());
        for (server, mode) in [(false, "--s2-client"), (true, "--s2-serve")] {
            c.server = server;
            let cmd = c.command().unwrap();
            let args: Vec<_> = cmd.get_args().collect();
            assert_eq!(&args[..3], [mode, "ABCDEF012345", "v3"]);
            assert!(!args.iter().any(|v| *v == "065432" || *v == "123456"));
        }
        let saved: Config = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
        assert!(saved.wireless && saved.board == c.board && saved.remembered.is_empty());
    }
    #[test]
    fn positional_records_are_rejected() {
        let settings = br#"[false,"",false,"",0,23,8,15,18,15,false,false,1080,"",{}]"#;
        assert!(Config::decode(settings).is_err());
        assert!(decode_object::<Event>(br#"[1,"Active",null,null,""]"#).is_none());
        assert!(decode_object::<SessionStats>(b"[0,0,0,0,0,0,0,0,0,0]").is_none());
        let stats = serde_json::to_string(&SessionStats::default()).unwrap();
        assert!(decode_object::<SessionStats>(format!(" \n {stats}").as_bytes()).is_some());
    }
    #[test]
    fn worker_event_requires_explicit_optional_fields() {
        let mut value = serde_json::json!({
            "id": 1, "phase": "Active", "end": null, "proxy": null, "message": ""
        });
        assert!(serde_json::from_value::<Event>(value.clone()).is_ok());
        for field in ["end", "proxy"] {
            let mut missing = value.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<Event>(missing).is_err());
        }
        value["extra"] = true.into();
        assert!(serde_json::from_value::<Event>(value).is_err());
    }
    #[test]
    fn settings_require_exact_fields_and_valid_ranges() {
        let complete = serde_json::to_value(Config::default()).unwrap();
        let parse = |v: &serde_json::Value| Config::decode(&serde_json::to_vec(v).unwrap());
        assert!(parse(&complete).unwrap().remembered.is_empty());
        for field in complete.as_object().unwrap().keys() {
            let mut v = complete.clone();
            v.as_object_mut().unwrap().remove(field);
            assert!(parse(&v).is_err(), "{field}");
        }
        for (field, bad) in [
            ("extra", 1),
            ("channel", 31),
            ("chunk", 0),
            ("timeout", 121),
            ("connect", 4),
            ("shell", 3),
            ("font", 11),
            ("proxy_port", 0),
        ] {
            let mut v = complete.clone();
            v[field] = bad.into();
            assert!(parse(&v).is_err(), "{field}");
        }
    }
    #[test]
    fn draft_fields_stay_in_the_form_and_invalid_saved_targets_are_rejected() {
        let draft = Config {
            mac: "11:22:".into(),
            fixed_code: "12".into(),
            ..Default::default()
        };
        let saved = Config::decode(&draft.encode().unwrap()).unwrap();
        assert!(saved.mac.is_empty() && saved.fixed_code.is_empty());
        assert_eq!(draft.mac, "11:22:");
        for (field, bad) in [
            ("mac", serde_json::json!("11:22:")),
            ("fixed_code", serde_json::json!("12")),
            ("board", serde_json::json!("zzzzzzzzzzzz")),
            (
                "remembered",
                serde_json::json!({"11:22:33:44:55:66":"abcdef"}),
            ),
            ("remembered", serde_json::json!({"bad":"001234"})),
        ] {
            let mut value = serde_json::to_value(&saved).unwrap();
            value[field] = bad;
            assert!(Config::decode(&serde_json::to_vec(&value).unwrap()).is_err());
        }
    }
    #[test]
    fn saved_codes_are_per_device() {
        let mut c = Config {
            mac: "aa:bb:cc:dd:ee:ff".into(),
            ..Default::default()
        };
        assert!(c.fixed_code.is_empty() && c.saved_code().is_none());
        c.remember(Some("012345"));
        c.fixed_code = "065432".into();
        let mut c: Config = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
        c.mac = "11:22:33:44:55:66".into();
        assert!(c.saved_code().is_none());
        c.mac = "AA:BB:CC:DD:EE:FF".into();
        assert_eq!(c.saved_code(), Some("012345"));
        c.remember(None);
        assert!(c.saved_code().is_none());
        assert_eq!(c.fixed_code, "065432");
        c.server = true;
        let cmd = c.command().unwrap();
        assert_eq!(cmd.get_args().next().unwrap(), "--bt-serve");
        assert!(!cmd.get_args().any(|v| v == "065432"));
    }
    #[test]
    fn only_local_worker() {
        let mut c = Config {
            server: false,
            mac: "11:22:33:44:55:66".into(),
            ..Default::default()
        };
        let cmd = c.command().unwrap();
        assert_eq!(cmd.get_program(), env::current_exe().unwrap());
        assert_eq!(cmd.get_args().count(), 7);
        c.proxy_enabled = true;
        c.proxy_port = 2080;
        let cmd = c.command().unwrap();
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(&args[7..], ["--socks", "2080"]);
        c.server = true;
        c.allow_proxy = true;
        let cmd = c.command().unwrap();
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(&args[7..], ["--allow-proxy"]);
        c.mac.push(';');
        assert!(c.command().is_err());
        assert!(!serde_json::to_string(&c).unwrap().contains("pin"));
    }
}
