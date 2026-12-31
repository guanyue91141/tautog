use crate::lifecycle::{End, Phase, SessionSupervisor};
mod broker;
mod console;
mod device;
mod history;
mod input;
#[cfg(target_os = "linux")]
#[path = "instance_linux.rs"]
mod instance;
#[cfg(windows)]
#[path = "instance_windows.rs"]
mod instance;
#[cfg(test)]
mod layout_tests;
mod proxy_browser;
mod public_mode;
use public_mode::{PublicBoard, WifiAction, WifiTask};
mod session;
mod sharing;
pub(super) mod terminal;
pub(crate) mod transfer;
use crate::wireless::{self, Board, Maintenance};
use eframe::egui::*;
pub(crate) use session::Config;
use session::{Msg, SHELLS, Session, SessionStats};
use std::{
    collections::VecDeque,
    fs, io,
    sync::{
        LazyLock,
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroize;

const INK: Color32 = Color32::from_rgb(28, 45, 73);
const SUB: Color32 = Color32::from_rgb(89, 108, 135);
const BLUE: Color32 = Color32::from_rgb(42, 94, 224);
const LINE: Color32 = Color32::from_rgb(218, 226, 238);
const PALE: Color32 = Color32::from_rgb(237, 243, 255);
const WHITE: Color32 = Color32::WHITE;

static LOGO: LazyLock<IconData> = LazyLock::new(|| {
    let rgba = image::load_from_memory(include_bytes!("../../assets/tautog-icon-bridge.png"))
        .expect("无法解码内置应用图标")
        .resize_exact(128, 128, image::imageops::FilterType::Lanczos3)
        .into_rgba8();
    IconData {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    }
});

// Scans can insert, remove or reorder rows between pointer down and up.
fn device_option(ui: &mut Ui, selected: &mut String, id: &str, text: String) -> Response {
    ui.push_id(id, |ui| ui.selectable_value(selected, id.to_owned(), text))
        .inner
}

fn accept_code_edit(code: &mut String, draft: String) -> bool {
    if draft.len() > 6 || !draft.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    *code = draft;
    true
}
fn code_input(ui: &mut Ui, code: &mut String, hint: &str) -> bool {
    let mut draft = code.clone();
    ui.add(
        TextEdit::singleline(&mut draft)
            .hint_text(hint)
            .desired_width(f32::INFINITY)
            .margin(vec2(9., 8.)),
    );
    accept_code_edit(code, draft)
}
fn label(ui: &mut Ui, s: impl Into<String>) {
    ui.label(RichText::new(s).size(13.).color(SUB));
}
fn styled_button(text: &str, primary: bool) -> Button<'static> {
    let (fg, bg) = if primary { (WHITE, BLUE) } else { (INK, WHITE) };
    Button::new(RichText::new(text).size(14.).color(fg))
        .fill(bg)
        .stroke(Stroke::new(1_f32, if primary { BLUE } else { LINE }))
        .corner_radius(7)
}
fn button(ui: &mut Ui, text: &str, width: f32, primary: bool) -> bool {
    ui.add_sized([width, 33.], styled_button(text, primary))
        .clicked()
}
fn bt_icon(p: &Painter, center: Pos2, scale: f32, color: Color32) {
    let points = [
        (-6., -6.),
        (5., 5.),
        (0., 10.),
        (0., -10.),
        (5., -5.),
        (-6., 6.),
    ];
    p.add(Shape::line(
        points
            .iter()
            .map(|(x, y)| center + vec2(*x, *y) * scale)
            .collect(),
        Stroke::new(1.8 * scale, color),
    ));
}
fn wifi_icon(p: &Painter, center: Pos2, scale: f32, color: Color32) {
    let origin = center + vec2(0., 7.) * scale;
    p.circle_filled(origin, 1.8 * scale, color);
    for radius in [6., 11., 16.] {
        let arc = (0..=20)
            .map(|i| {
                let a = (i as f32 - 10.) * 0.082;
                origin + vec2(a.sin(), -a.cos()) * radius * scale
            })
            .collect();
        p.add(Shape::line(arc, Stroke::new(2. * scale, color)));
    }
}
fn setup(ctx: &Context) {
    ctx.set_theme(ThemePreference::Light);
    let mut fonts = FontDefinitions::default();
    #[cfg(windows)]
    let paths = [r"C:\Windows\Fonts\msyh.ttc", r"C:\Windows\Fonts\malgun.ttf"]
        .map(std::path::PathBuf::from);
    #[cfg(target_os = "linux")]
    let paths = [":lang=zh-cn:charset=4e2d", ":charset=327f"].map(|pattern| {
        std::path::PathBuf::from(
            device::cmd("fc-match")
                .args(["-f", "%{file}", pattern])
                .output()
                .map(|r| String::from_utf8_lossy(&r.stdout).into_owned())
                .unwrap_or_default(),
        )
    });
    // Some Chinese fonts omit the ㉿ character used in some shell prompts.
    for (i, path) in paths.iter().enumerate() {
        if i > 0 && *path == paths[0] {
            continue;
        }
        let Ok(bytes) = fs::read(path) else { continue };
        let name = format!("cjk{i}");
        fonts
            .font_data
            .insert(name.clone(), FontData::from_owned(bytes).into());
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            fonts.families.get_mut(&family).unwrap().push(name.clone());
        }
    }
    ctx.set_fonts(fonts);
    let mut v = Visuals::light();
    v.override_text_color = Some(INK);
    v.selection.bg_fill = BLUE;
    v.extreme_bg_color = WHITE;
    v.widgets.inactive.bg_fill = LINE;
    v.slider_trailing_fill = true;
    v.widgets.inactive.weak_bg_fill = WHITE;
    v.widgets.inactive.bg_stroke = Stroke::new(1_f32, LINE);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1_f32, LINE);
    v.widgets.hovered.weak_bg_fill = PALE;
    v.widgets.hovered.bg_stroke = Stroke::new(1_f32, BLUE);
    v.window_fill = WHITE;
    ctx.set_visuals(v);
    ctx.style_mut(|s| {
        s.spacing.slider_width = 184.;
        s.spacing.item_spacing = vec2(8., 7.);
        s.spacing.interact_size.y = 31.;
        s.spacing.button_padding = vec2(9., 6.);
        s.text_styles
            .insert(TextStyle::Body, FontId::proportional(14.));
        s.text_styles
            .insert(TextStyle::Button, FontId::proportional(14.));
    });
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.)
    } else {
        format!("{:.2} MiB", bytes as f64 / (1024. * 1024.))
    }
}

fn format_rate(bps: u64) -> String {
    format!("{}/s", format_bytes(bps))
}

type Scan = Receiver<(device::Info, Result<String, String>)>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Discovery(Option<u64>),
    Action,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Refresh {
    Background,
    Queued,
    Manual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsFile {
    Main,
    Public,
}

struct App {
    logo: Option<TextureHandle>,
    sharing: sharing::Sharing,
    transfer: transfer::Panel,
    cfg: Config,
    info: device::Info,
    scan: Option<(Purpose, Scan)>,
    adapter_result: Option<Result<String, String>>,
    output_error: Option<String>,
    load_error: Option<(SettingsFile, io::Error)>,
    save_error: Option<String>,
    boards: Vec<Board>,
    usb_scan: Option<Receiver<io::Result<wireless::Scan>>>,
    confirm_board: Option<(Board, Maintenance)>,
    maintaining: Option<Receiver<io::Result<String>>>,
    discover_usb: fn(bool) -> io::Result<wireless::Scan>,
    refresh_mode: Refresh,
    usb_scan_failed: bool,
    pending_wireless_start: bool,
    supervisor: SessionSupervisor,
    next_scan: Instant,
    awake: device::Awake,
    job: Option<Session>,
    vt: terminal::Screen,
    settings: Option<Config>,
    focus: bool,
    log: VecDeque<String>,
    status: String,
    error: bool,
    active: bool,
    screen_published: bool,
    code: String,
    remember: bool,
    stats: SessionStats,
    proxy_ready: Option<bool>,
    public_cfg: crate::public::Settings,
    aps: Vec<crate::public::Ap>,
    wifi_ssid: String,
    wifi_pass: String,
    wifi_job: Option<WifiTask>,
    public_board: PublicBoard,
    hosts: Vec<String>,
    host_name: String,
    host_job: Option<Receiver<io::Result<Vec<String>>>>,
    key_hex: String,
    extra_hex: String,
}
impl App {
    fn new(ctx: &Context) -> Self {
        setup(ctx);
        let mut app = Self::startup(ctx, Config::load());
        if app.load_error.is_none() {
            app.listen(ctx)
        }
        app
    }
    fn startup(ctx: &Context, loaded: io::Result<Config>) -> Self {
        Self::startup_with(ctx, loaded, crate::public::Settings::load)
    }
    fn startup_with(
        ctx: &Context,
        loaded: io::Result<Config>,
        public: impl FnOnce() -> io::Result<crate::public::Settings>,
    ) -> Self {
        let cfg = match loaded {
            Ok(cfg) => cfg,
            Err(error) => {
                let mut app = Self::from_config(Config::default());
                app.load_error = Some((SettingsFile::Main, error));
                return app;
            }
        };
        let mut app = Self::from_config(cfg);
        match public() {
            Ok(settings) => {
                if settings.active {
                    app.cfg.wireless = true;
                }
                app.public_cfg = settings;
                app.init_mode(ctx);
            }
            Err(error) => app.load_error = Some((SettingsFile::Public, error)),
        }
        app
    }
    fn from_config(cfg: Config) -> Self {
        Self {
            cfg,
            logo: None,
            sharing: Default::default(),
            transfer: Default::default(),
            info: Default::default(),
            scan: None,
            adapter_result: None,
            output_error: None,
            load_error: None,
            save_error: None,
            boards: Vec::new(),
            usb_scan: None,
            confirm_board: None,
            maintaining: None,
            discover_usb: wireless::scan,
            refresh_mode: Refresh::Background,
            usb_scan_failed: false,
            pending_wireless_start: false,
            supervisor: SessionSupervisor::default(),
            next_scan: Instant::now(),
            awake: Default::default(),
            job: None,
            vt: Default::default(),
            settings: None,
            focus: false,
            log: VecDeque::new(),
            status: String::new(),
            error: false,
            active: false,
            screen_published: false,
            code: String::new(),
            remember: false,
            stats: SessionStats::default(),
            proxy_ready: None,
            public_cfg: crate::public::Settings::default(),
            aps: Vec::new(),
            wifi_ssid: String::new(),
            wifi_pass: String::new(),
            wifi_job: None,
            public_board: PublicBoard::default(),
            hosts: Vec::new(),
            host_name: String::new(),
            host_job: None,
            key_hex: String::new(),
            extra_hex: String::new(),
        }
    }
    fn medium(&self) -> u8 {
        if self.public_cfg.active {
            2
        } else if self.cfg.wireless {
            1
        } else {
            0
        }
    }
    fn idle(&self) -> bool {
        self.job.is_none()
            && self.wifi_job.is_none()
            && !self.public_board.releasing()
            && !self.supervisor.recovering()
            && !self.pending_wireless_start
            && self.maintaining.is_none()
            && self.confirm_board.is_none()
    }
    fn board(&self) -> Option<&Board> {
        self.boards
            .iter()
            .find(|b| b.serial.eq_ignore_ascii_case(&self.cfg.board))
    }
    fn update_board_status(&mut self) {
        if self.public_cfg.active {
            self.info.ready = !self.cfg.server || self.board().is_some_and(|b| !b.busy);
            if self.cfg.server {
                match self.board() {
                    None => self.note("请通过 USB 接入作为公网出口的 S2 板卡", false),
                    Some(board) if board.busy => self.note("板卡正在使用，等待上个会话结束", false),
                    Some(_) if self.status.contains("正在检测") || self.status.is_empty() => {
                        self.note("板卡已接入，可作为公网出口", false)
                    }
                    Some(_) => {}
                }
            }
            return;
        }
        self.info.ready = self.board().is_some_and(|b| b.up && !b.busy);
        let msg = match self.board() {
            Some(b) if b.busy => "板卡正在使用，等待上个会话结束".into(),
            Some(b) if b.up => "无线链路已就绪，将使用烧录时绑定的板卡进行验证".into(),
            Some(_) => "等待另一块配套板卡接入".into(),
            None if self.supervisor.recovering() => "等待原无线板卡重新接入，恢复监听".into(),
            None if !self.cfg.board.is_empty() => {
                format!("等待原板卡 {} 接入，或手动选择其他板卡", self.cfg.board)
            }
            None if self.boards.is_empty() => "请通过 USB 接入 S2 Mini 无线板卡".into(),
            None => "请选择本机无线板卡".into(),
        };
        self.note(msg, false);
    }
    fn select_board(&mut self, serial: String) {
        if serial != self.cfg.board {
            self.public_board.release();
            self.clear_networks();
        }
        self.cfg.board = serial;
        self.update_board_status();
    }
    fn init_mode(&mut self, ctx: &Context) {
        self.clear_hosts();
        self.clear_networks();
        self.key_hex.zeroize();
        self.extra_hex.clear();
        self.scan = None;
        self.adapter_result = None;
        self.output_error = None;
        self.usb_scan = None;
        self.usb_scan_failed = false;
        self.pending_wireless_start = false;
        self.supervisor.stop();
        self.info = Default::default();
        self.boards.clear();
        self.vt = Default::default();
        self.screen_published = false;
        self.restore_code();
        ctx.send_viewport_cmd(ViewportCommand::Title(
            if self.public_cfg.active {
                "无线终端 · 公网 · PTY"
            } else if self.cfg.wireless {
                "无线终端 · S2 · PTY"
            } else {
                "无线终端 · BT · PTY"
            }
            .into(),
        ));
        if self.uses_public_client() {
            self.info.ready = self.public_cfg.has_key();
            self.note(
                if self.info.ready {
                    "请刷新并选择公网主机"
                } else {
                    "请先导入客户端私钥"
                },
                false,
            );
        } else if self.cfg.wireless {
            self.note("正在检测 S2 无线板卡", false);
            self.scan_usb(ctx, false);
        } else {
            self.note("正在启用蓝牙并关闭适配器休眠", false);
            self.scan_device(ctx, self.discovery(), device::startup);
        }
    }
    fn scan_usb(&mut self, ctx: &Context, manual: bool) {
        if self.uses_public_client()
            || self.public_board.releasing()
            || self.job.is_some()
            || self.maintaining.is_some()
            || self.confirm_board.is_some()
            || self.wifi_job.is_some()
        {
            return;
        }
        if self.usb_scan.is_some() {
            if manual && self.refresh_mode == Refresh::Background {
                self.refresh_mode = Refresh::Queued;
            }
            return;
        }
        self.refresh_mode = if manual {
            Refresh::Manual
        } else {
            Refresh::Background
        };
        let (tx, rx) = mpsc::channel();
        self.usb_scan = Some(rx);
        let ctx = ctx.clone();
        let discover = self.discover_usb;
        thread::spawn(move || {
            let _ = tx.send(discover(manual));
            ctx.request_repaint();
        });
    }
    fn report_scan_error(&mut self, cause: String, cancelled: String) {
        // Preserve the action result while the same failure persists. An
        // explicit refresh or a new start is a separate user action.
        if std::mem::take(&mut self.pending_wireless_start) {
            self.note(cancelled, true);
        } else if self.status != cause
            && (self.refresh_mode == Refresh::Manual || self.status != cancelled)
        {
            self.note(cause, true);
        }
    }
    fn poll_usb(&mut self, ctx: &Context) {
        if let Some(rx) = &self.maintaining {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err(io::Error::other("板卡维护线程已退出"))
                }
            };
            self.maintaining = None;
            match result {
                Ok(message) => self.note(message, false),
                Err(e) => self.note(format!("板卡操作失败 · {e}"), true),
            }
            self.next_scan = Instant::now() + Duration::from_millis(900);
            return;
        }
        if self.job.is_some() || self.confirm_board.is_some() {
            return;
        }
        if let Some(rx) = &self.usb_scan {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err(io::Error::other("USB 检测线程已退出，请刷新"))
                }
            };
            self.usb_scan = None;
            if self.refresh_mode == Refresh::Queued {
                self.scan_usb(ctx, true);
                return;
            }
            let (boards, diagnostics, partial, error) = match result {
                Ok(scan) => (scan.boards, scan.diagnostics, scan.partial_error, None),
                Err(e) => (Vec::new(), Vec::new(), None, Some(e)),
            };
            // A missing board and an offline board are both unready, but
            // their status messages differ. Ignore unrelated list changes.
            let previous = self.board().map(|b| (b.up, b.busy));
            let changed = self.boards != boards || self.info.local.is_empty();
            self.boards = boards;
            // Discovery may suggest an initial target, never replace one.
            if self.idle()
                && self.cfg.board.is_empty()
                && self.boards.len() == 1
                && partial.is_none()
            {
                self.cfg.board = self.boards[0].serial.clone();
            }
            // Require a complete inventory for auto-selection. After choosing
            // a target, report failures only when it could not be identified.
            let partial = partial.filter(|_| self.board().is_none());
            self.info.local = error
                .as_ref()
                .map(|e| {
                    if e.kind() == io::ErrorKind::ResourceBusy {
                        "板卡被占用"
                    } else if e.kind() == io::ErrorKind::PermissionDenied {
                        "USB 权限不足"
                    } else {
                        "USB 不可用"
                    }
                })
                .unwrap_or_else(|| {
                    if partial.is_some() {
                        "部分板卡不可用"
                    } else if self.boards.is_empty() {
                        "未检测到板卡"
                    } else {
                        "USB 已连接"
                    }
                })
                .into();
            let current = self.board().map(|b| (b.up, b.busy));
            let ready = if self.public_cfg.active && self.cfg.server {
                current.is_some_and(|(_, busy)| !busy)
            } else if self.public_cfg.active {
                true
            } else {
                current == Some((true, false))
            };
            let failed = error.is_some() || partial.is_some();
            let recovered = std::mem::replace(&mut self.usb_scan_failed, failed) && !failed;
            if let Some(e) = error {
                // Before STATUS succeeds the failing device has no verified
                // identity. Keep waiting for the selected board during recovery.
                self.report_scan_error(e.to_string(), format!("已取消启动，请刷新重试 · {e}"));
            } else if let Some(error) = partial {
                self.report_scan_error(
                    format!("部分板卡读取失败，请刷新重试或手动选择 · {error}"),
                    format!("未能确认原板卡状态，已取消启动，请刷新重试 · {error}"),
                );
            } else if !self.pending_wireless_start
                && (recovered
                    || self.refresh_mode == Refresh::Manual
                    || previous != current
                    || (changed && (!self.error || self.supervisor.recovering())))
            {
                self.update_board_status();
            }
            self.info.ready = ready;
            for (serial, line) in diagnostics {
                if !self.pending_wireless_start
                    && serial.eq_ignore_ascii_case(&self.cfg.board)
                    && self.board().is_some()
                {
                    self.note(line, false);
                } else {
                    self.log_line(&line);
                }
            }
            if self.pending_wireless_start {
                self.pending_wireless_start = false;
                if self.board().is_none() {
                    self.note("原板卡已移除，已取消启动，请重新选择板卡", true);
                } else if self.board().is_some_and(|b| b.busy) {
                    self.note("板卡正在使用，已取消启动，请等上个会话结束后重试", true);
                } else if self.cfg.server
                    && !self.public_cfg.active
                    && self.board().is_some_and(|b| !b.up)
                {
                    self.wait_board();
                    self.note("等待无线链路建立后开始监听", false);
                    self.save_config();
                } else if ready {
                    self.start_stop(ctx);
                } else {
                    self.note("无线板卡尚未就绪，已取消启动，请检查后重试", true);
                }
            } else if self.supervisor.recovering()
                && ready
                && self.supervisor.retry.is_some_and(|at| at <= Instant::now())
            {
                self.launch(ctx);
            }
            // Schedule from the resulting state, after a queued start resolves.
            self.next_scan = Instant::now()
                + Duration::from_secs(if self.supervisor.recovering() { 1 } else { 2 });
        }
        if self.next_scan <= Instant::now()
            && !ctx.input(|i| i.pointer.any_down() || i.pointer.any_released())
        {
            self.scan_usb(ctx, false);
        }
    }
    fn restore_code(&mut self) {
        self.code.clear();
        self.remember = false;
        if !self.cfg.server
            && let Some(code) = self.cfg.saved_code()
        {
            self.code.push_str(code);
            self.remember = true;
        }
    }
    fn save_config(&mut self) {
        self.record_save(self.cfg.save());
    }
    fn record_save(&mut self, result: io::Result<()>) {
        let showing_error = self.save_error.as_ref() == Some(&self.status);
        self.save_error = result.err().map(|e| format!("设置保存失败：{e}"));
        if let Some(message) = self.save_error.clone() {
            self.note(message, true);
        } else if showing_error {
            self.note("设置已保存", false);
        }
    }
    fn input_error(&mut self, error: input::InputError) {
        if self.status != error.message() {
            self.note(error.message(), true);
        }
    }
    fn note(&mut self, s: impl Into<String>, error: bool) {
        let s = s.into();
        if s.is_empty() {
            return;
        }
        self.status = s.clone();
        self.error = error;
        self.log_line(&s);
    }
    fn log_line(&mut self, s: &str) {
        self.log_at(history::now(), s);
    }
    fn log_at(&mut self, ms: u64, s: &str) {
        if self.log.len() >= 160 {
            self.log.pop_front();
        }
        self.log
            .push_back(format!("{}  {s}", history::timestamp(ms)));
    }
    fn setting(
        &mut self,
        ctx: &Context,
        apply: impl FnOnce() -> io::Result<()> + Send + 'static,
        confirm: impl FnOnce(&device::Info) -> io::Result<String> + Send + 'static,
    ) {
        self.scan_device(ctx, Purpose::Action, move || {
            device::apply_setting(apply, device::info, confirm)
        });
    }
    fn discovery(&self) -> Purpose {
        Purpose::Discovery(self.idle().then_some(self.supervisor.id))
    }
    fn begin_scan(&mut self, purpose: Purpose, rx: Scan) {
        self.adapter_result = None;
        self.scan = Some((purpose, rx));
    }
    fn scan_device(
        &mut self,
        ctx: &Context,
        purpose: Purpose,
        task: impl FnOnce() -> (device::Info, io::Result<String>) + Send + 'static,
    ) {
        if self.scan.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.begin_scan(purpose, rx);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let (info, result) = task();
            let _ = tx.send((info, result.map_err(|e| e.to_string())));
            ctx.request_repaint();
        });
    }
    fn refresh(&mut self, ctx: &Context) {
        if self.uses_public_client() {
            self.refresh_hosts(ctx);
        } else if self.cfg.wireless {
            self.note("正在检测 S2 无线板卡", false);
            self.scan_usb(ctx, true);
        } else {
            self.scan_device(ctx, self.discovery(), || {
                (device::info(), Ok(String::new()))
            });
        }
    }
    fn finish_scan(
        &mut self,
        purpose: Purpose,
        message: Option<(device::Info, Result<String, String>)>,
    ) {
        let announce = self.idle() && purpose == Purpose::Discovery(Some(self.supervisor.id));
        let result = if let Some((mut info, result)) = message {
            let error = info.peers_error.clone();
            info.retain_list(&mut self.info);
            info.peers.sort_by_key(|(_, name)| name.to_lowercase());
            self.info = info;
            if error.is_none() && announce && self.cfg.mac.is_empty() && self.info.peers.len() == 1
            {
                self.cfg.mac = self.info.peers[0].0.clone();
                self.restore_code();
            }
            match (result, error) {
                (Err(e), _) => Err(e),
                (Ok(message), Some(e)) if !message.is_empty() => Err(format!("{message} · {e}")),
                (Ok(_), Some(e)) => Err(e),
                (Ok(message), _) if !message.is_empty() => Ok(message),
                _ if self.info.ready => Ok(format!(
                    "本机蓝牙已就绪，已配对 {} 台设备",
                    self.info.peers.len()
                )),
                _ => Err("蓝牙尚未就绪，请启用适配器后刷新".into()),
            }
        } else {
            Err("蓝牙检测线程已退出，请重新刷新".into())
        };
        // A user command owns its own feedback even if the session changes
        // while a permission dialog is open. Discovery never owns that slot.
        let text = match &result {
            Ok(s) | Err(s) => s,
        };
        if announce {
            self.note(text, result.is_err());
        } else if purpose == Purpose::Action || result.is_err() {
            self.log_line(text);
            self.adapter_result = Some(result);
        }
    }
    fn poll(&mut self, ctx: &Context) {
        self.poll_with(ctx, Config::save);
    }
    fn poll_public_jobs(&mut self, ctx: &Context) {
        if let Some(result) = self.public_board.poll() {
            if let Err(error) = result {
                self.note(format!("恢复板卡配对失败 · {error}"), true);
            }
            self.next_scan = Instant::now();
        }
        if self.wifi_job.as_ref().is_some_and(WifiTask::finished) {
            match self.wifi_job.take().unwrap().finish() {
                Ok(done) => {
                    if let Some(aps) = done.aps {
                        if self.wifi_ssid.is_empty()
                            && let Some(first) = aps.first()
                        {
                            self.wifi_ssid.clone_from(&first.ssid);
                        }
                        self.aps = aps;
                    }
                    self.note(done.message, false);
                }
                Err(error) => self.note(error.to_string(), true),
            }
            ctx.request_repaint();
        }
        if let Some(rx) = &self.host_job {
            let result = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err(io::Error::other("主机列表获取失败")))
                }
            };
            if let Some(result) = result {
                self.host_job = None;
                match result {
                    Ok(hosts) => {
                        if !hosts.contains(&self.host_name) {
                            self.host_name.clear();
                        }
                        if self.host_name.is_empty() && hosts.len() == 1 {
                            self.host_name.clone_from(&hosts[0]);
                        }
                        let count = hosts.len();
                        self.hosts = hosts;
                        self.note(format!("发现 {count} 台已授权主机"), false);
                    }
                    Err(error) => self.note(error.to_string(), true),
                }
                ctx.request_repaint();
            }
        }
    }
    fn poll_with(&mut self, ctx: &Context, persist: fn(&Config) -> io::Result<()>) {
        self.poll_public_jobs(ctx);
        if self.cfg.wireless
            && !self.uses_public_client()
            && !self.public_board.releasing()
            && self.wifi_job.is_none()
        {
            self.poll_usb(ctx);
        }
        if let Some((purpose, rx)) = &self.scan {
            let purpose = *purpose;
            let received = match rx.try_recv() {
                Ok(result) => Some(Some(result)),
                Err(mpsc::TryRecvError::Disconnected) => Some(None),
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(message) = received {
                self.scan = None;
                self.finish_scan(purpose, message);
            }
        }
        if self.awake.failed() {
            self.note("系统未授予阻止睡眠的权限", true)
        }
        if self.supervisor.recovering()
            && !self.cfg.wireless
            && self.supervisor.retry.is_some_and(|at| Instant::now() >= at)
        {
            self.launch(ctx);
        }
        if let Some(job) = &mut self.job {
            let (server, id) = (job.server, job.id);
            for msg in job.poll() {
                match msg {
                    Msg::InputError(err) => {
                        if self.supervisor.id == id {
                            self.input_error(err)
                        }
                    }
                    Msg::Stats(st) => self.stats = st,
                    Msg::Log(ms, line) => {
                        if server {
                            self.status.clone_from(&line);
                            self.error = false;
                        }
                        self.log_at(ms, &line);
                    }
                    Msg::OutputError(err) => {
                        self.log_line(&err);
                        self.output_error = Some(err);
                    }
                    Msg::State(ev) => {
                        if !self.supervisor.observe(&ev) {
                            continue;
                        }
                        self.active = ev.phase == Phase::Active;
                        if self.active {
                            self.screen_published = !server;
                            self.proxy_ready = ev.proxy;
                            if let Some(port) = self.job.as_mut().and_then(|s| s.desktop.take()) {
                                self.transfer.connect(port, server, ctx);
                            }
                        } else {
                            self.transfer.close();
                        }
                        if ev.end.is_none() {
                            let extra = match ev.proxy {
                                Some(true) if server => " · 允许代理",
                                Some(true) => " · SOCKS5 已就绪",
                                Some(false) => " · 未允许代理",
                                None => "",
                            };
                            self.note(format!("{}{extra}", ev.message), false);
                        }
                        if self.active
                            && !server
                            && self.remember
                            && !self.cfg.wireless
                            && !self.sharing.supplied_pin
                        {
                            self.cfg.remember(Some(&self.code));
                            self.record_save(persist(&self.cfg));
                        }
                    }
                    Msg::Exit(reason, description) => {
                        self.transfer.close();
                        self.job = None;
                        self.active = false;
                        self.proxy_ready = None;
                        self.stats = SessionStats::default();
                        if server || !self.remember {
                            self.code.clear();
                        }
                        let stopping = id != self.supervisor.id;
                        if stopping {
                            if reason == End::Worker {
                                self.note(description, true)
                            } else {
                                self.note("已停止", false)
                            }
                        } else if let Some(delay) = self.supervisor.finish(id, reason) {
                            self.next_scan = Instant::now() + delay.min(Duration::from_secs(1));
                            let msg = if reason == End::Authentication {
                                format!("认证失败 {}/5，准备恢复监听", self.supervisor.failures)
                            } else {
                                format!("{description} · {:.1} 秒后恢复监听", delay.as_secs_f32())
                            };
                            self.note(msg, !reason.normal());
                        } else if self.supervisor.failures >= 5 {
                            self.note("连续认证失败五次，已停止监听", true);
                        } else {
                            self.note(description, !reason.normal());
                        }
                        if !self.supervisor.recovering() {
                            self.public_board.release();
                        }
                    }
                }
            }
        }
        ctx.request_repaint_after(Duration::from_millis(if !self.idle() { 100 } else { 700 }));
    }
    fn wait_board(&mut self) {
        let id = self.supervisor.start(true);
        self.supervisor.finish(id, End::Missing);
    }
    fn start_stop(&mut self, ctx: &Context) {
        if self.public_board.releasing() {
            return;
        }
        if self.wifi_job.is_some() {
            drop(self.wifi_job.take());
            self.public_board.release();
            self.note("已取消配网", false);
            return;
        }
        if !self.idle() {
            self.supervisor.stop();
            self.pending_wireless_start = false;
            self.active = false;
            self.transfer.close();
            if let Some(job) = &mut self.job {
                job.stop();
                self.note("正在关闭会话…", false);
            } else {
                self.public_board.release();
                self.note("已停止", false);
            }
            return;
        }
        self.launch(ctx)
    }
    fn launch(&mut self, ctx: &Context) {
        self.launch_with_pin(ctx, None)
    }
    fn launch_with_pin(&mut self, ctx: &Context, pin: Option<&str>) {
        self.sharing.draft.clear();
        self.sharing.supplied_pin = pin.is_some();
        let id = self.supervisor.start(self.cfg.server);
        let code = if self.cfg.wireless {
            ""
        } else if self.cfg.server {
            &self.cfg.fixed_code
        } else {
            pin.unwrap_or(&self.code)
        };
        let screen = terminal::Screen::default();
        let started = if self.public_cfg.active {
            Session::start_public(
                id,
                &self.cfg,
                &self.public_cfg,
                &self.host_name,
                ctx,
                screen.clone(),
            )
        } else {
            Session::start(id, &self.cfg, code, ctx, screen.clone())
        };
        match started {
            Ok(s) => {
                if self.public_cfg.active && self.cfg.server {
                    self.public_board.acquire(&self.cfg.board);
                }
                self.output_error = None;
                self.vt = screen;
                self.screen_published = false;
                self.focus = !s.server;
                self.job = Some(s);
                self.active = false;
                self.proxy_ready = None;
                self.stats = SessionStats::default();
                self.note("正在启动…", false);
                self.save_config();
            }
            Err(e) => {
                self.supervisor.finish(id, End::Configuration);
                self.public_board.release();
                self.note(e.to_string(), true);
            }
        }
    }
    fn selected_target(&self) -> &str {
        if self.uses_public_client() {
            &self.host_name
        } else if self.cfg.wireless {
            &self.cfg.board
        } else {
            &self.cfg.mac
        }
    }
    fn session_button(&self, ui: &mut Ui, width: f32) -> bool {
        let idle = self.idle();
        let title = match (self.cfg.server, idle) {
            _ if self.public_board.releasing() => "正在恢复配对…",
            _ if self.wifi_job.is_some() => "取消配网",
            (true, true) => "开始监听",
            (true, false) => "停止服务",
            (false, true) => "连接终端",
            (false, false) => "断开连接",
        };
        let can_start = if !idle {
            !self.public_board.releasing()
        } else if self.public_cfg.active && self.cfg.server {
            self.board().is_some_and(|board| !board.busy)
                && crate::public::valid_name(&self.public_cfg.name)
        } else if self.public_cfg.active {
            self.public_client_ready()
        } else if !self.cfg.wireless {
            true
        } else {
            self.board()
                .is_some_and(|board| !board.busy && (board.up || self.cfg.server))
        };
        let target = self.selected_target();
        // Automatic retries change attempt ID but keep the same stop action.
        ui.push_id(
            (
                "session_action",
                idle.then_some(self.supervisor.id),
                self.cfg.server,
                self.medium(),
                target,
            ),
            |ui| {
                ui.add_enabled_ui(can_start, |ui| {
                    ui.add_sized(
                        [width, 40.],
                        Button::new(RichText::new(title).size(16.).strong().color(WHITE))
                            .fill(if idle {
                                BLUE
                            } else {
                                Color32::from_rgb(187, 66, 69)
                            })
                            .corner_radius(8),
                    )
                    .clicked()
                })
                .inner
            },
        )
        .inner
    }
    fn board_picker(&mut self, ui: &mut Ui, width: f32) {
        ui.horizontal(|ui| {
            label(ui, "本机无线板卡");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let available = self.usb_scan.is_none() && self.board().is_some_and(|b| !b.busy);
                ui.add_enabled_ui(available, |ui| {
                    ui.menu_button("维护", |ui| {
                        for action in [Maintenance::Reboot, Maintenance::Bootloader] {
                            if ui.button(action.title()).clicked() {
                                self.confirm_board = self.board().cloned().map(|b| (b, action));
                                ui.close_menu();
                            }
                        }
                    });
                });
            });
        });
        let title = |b: &Board| format!("S2 Mini  ·  {}  ·  {}", b.role(), b.serial);
        let current = self.board().map(title).unwrap_or_else(|| {
            if self.supervisor.recovering() {
                format!("等待 {}", self.cfg.board)
            } else if self.boards.is_empty() {
                "请接入 S2 Mini".into()
            } else {
                "选择 USB 板卡".into()
            }
        });
        let mut selected = self.cfg.board.clone();
        ComboBox::from_id_salt("board")
            .width(width)
            .selected_text(current)
            .truncate()
            .show_ui(ui, |ui| {
                for b in &self.boards {
                    device_option(ui, &mut selected, &b.serial, title(b));
                }
            });
        if selected != self.cfg.board {
            self.select_board(selected);
            self.save_config();
        }
        ui.label(
            RichText::new(if self.public_cfg.active {
                "仅所选板卡接入外部 Wi-Fi"
            } else {
                "使用烧录时绑定的板卡自动验证"
            })
            .color(SUB)
            .size(13.),
        );
    }
    fn board_dialog(&mut self, ctx: &Context) {
        let Some((board, action)) = self.confirm_board.clone() else {
            return;
        };
        let mut confirm = false;
        let mut cancel = false;
        let response = Modal::new(Id::new("s2-maintenance")).show(ctx, |ui| {
            ui.set_width(356.);
            ui.heading(action.title());
            ui.label(format!("{} · {}", board.role(), board.serial));
            ui.add_space(6.);
            ui.label(match action {
                Maintenance::Reboot => "无线链路会暂时断开，板卡重启后自动重新配对。",
                Maintenance::Bootloader => {
                    "板卡会断开无线连接并切换为下载串口。完成烧录或按 RST 后才能恢复使用。"
                }
            });
            ui.add_space(10.);
            ui.horizontal(|ui| {
                cancel = ui.button("取消").clicked();
                confirm = ui.button(action.title()).clicked();
            });
        });
        if cancel || response.should_close() {
            self.confirm_board = None;
        } else if confirm {
            self.confirm_board = None;
            if !self.idle()
                || self.usb_scan.is_some()
                || !self.cfg.wireless
                || self
                    .board()
                    .is_none_or(|b| b.serial != board.serial || b.busy || b.ap != board.ap)
            {
                self.note("板卡状态变化，请刷新后重试", true);
                return;
            }
            let (tx, rx) = mpsc::channel();
            self.maintaining = Some(rx);
            self.info.ready = false;
            self.note(format!("正在请求{}…", action.title()), false);
            let ctx = ctx.clone();
            thread::spawn(move || {
                let result = action
                    .send(&board)
                    .map(|()| format!("{} 已确认{}请求", board.serial, action.title()));
                let _ = tx.send(result);
                ctx.request_repaint();
            });
        }
    }
    fn browser_port(&self) -> Option<u16> {
        let job = self.job.as_ref()?;
        (!self.cfg.server
            && !job.server
            && job.id == self.supervisor.id
            && self.cfg.proxy_enabled
            && self.active
            && self.proxy_ready == Some(true))
        .then_some(self.cfg.proxy_port)
    }

    fn refresh_hosts(&mut self, ctx: &Context) {
        if self.host_job.is_some() || !self.uses_public_client() || !self.idle() {
            return;
        }
        if !self.public_cfg.has_key() {
            self.note("请先导入客户端私钥", true);
            return;
        }
        self.note("正在查找已授权主机…", false);
        let (tx, rx) = mpsc::channel();
        self.host_job = Some(rx);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let _ = tx.send(crate::public::list_hosts());
            ctx.request_repaint();
        });
    }
    fn public_wifi(&mut self, ui: &mut Ui, width: f32) {
        label(ui, "公网名称");
        let mut name = self.public_cfg.name.clone();
        ui.add(
            TextEdit::singleline(&mut name)
                .hint_text("供客户端选择的名称")
                .desired_width(width)
                .margin(vec2(9., 7.)),
        );
        if name != self.public_cfg.name {
            let mut next = self.public_cfg.clone();
            next.name = name;
            self.save_public(next);
        }
        label(ui, "板卡 Wi-Fi");
        if !self.aps.is_empty() {
            let aps = self.aps.clone();
            ComboBox::from_id_salt("public-ssid")
                .width(width)
                .selected_text(if self.wifi_ssid.is_empty() {
                    "选择扫描结果".to_owned()
                } else {
                    self.wifi_ssid.clone()
                })
                .show_ui(ui, |ui| {
                    for ap in &aps {
                        let title = format!(
                            "{}  {} dBm{}",
                            ap.ssid,
                            ap.rssi,
                            if ap.open { "  开放" } else { "" }
                        );
                        ui.selectable_value(&mut self.wifi_ssid, ap.ssid.clone(), title);
                    }
                });
        }
        ui.add(
            TextEdit::singleline(&mut self.wifi_ssid)
                .hint_text("Wi-Fi 名称")
                .desired_width(f32::INFINITY)
                .margin(vec2(9., 7.)),
        );
        ui.add(
            TextEdit::singleline(&mut self.wifi_pass)
                .password(true)
                .hint_text("Wi-Fi 密码，开放网络留空")
                .desired_width(f32::INFINITY)
                .margin(vec2(9., 7.)),
        );
        let ready = self.usb_scan.is_none() && self.board().is_some_and(|board| !board.busy);
        ui.horizontal(|ui| {
            if ui.add_enabled(ready, Button::new("扫描")).clicked() {
                self.start_wifi(WifiAction::Scan);
            }
            if ui
                .add_enabled(ready && !self.wifi_ssid.is_empty(), Button::new("连接"))
                .clicked()
            {
                self.start_wifi(WifiAction::Join);
            }
            if ui.add_enabled(ready, Button::new("忘记")).clicked() {
                self.start_wifi(WifiAction::Forget);
            }
        });
        label(ui, "额外授权公钥");
        ui.add(
            TextEdit::singleline(&mut self.extra_hex)
                .hint_text("64 位十六进制公钥")
                .desired_width(width)
                .font(TextStyle::Monospace)
                .margin(vec2(9., 7.)),
        );
        if ui.button("添加公钥").clicked() {
            let mut next = self.public_cfg.clone();
            match next.add_extra(&self.extra_hex) {
                Ok(()) => {
                    if self.save_public(next) {
                        self.extra_hex.clear();
                    }
                }
                Err(e) => self.note(e.to_string(), true),
            }
        }
        for extra in self.public_cfg.extras().to_vec() {
            ui.horizontal(|ui| {
                if ui.button("移除").clicked() {
                    let mut next = self.public_cfg.clone();
                    next.remove_extra(&extra);
                    self.save_public(next);
                }
                ui.add(Label::new(RichText::new(&extra).monospace().size(11.)).truncate())
                    .on_hover_text(&extra);
            });
        }
    }
    fn public_client(&mut self, ui: &mut Ui, width: f32, ctx: &Context) {
        label(ui, "客户端私钥");
        ui.add(
            TextEdit::singleline(&mut self.key_hex)
                .password(true)
                .hint_text("64 位十六进制种子")
                .desired_width(width)
                .font(TextStyle::Monospace)
                .margin(vec2(9., 7.)),
        );
        if ui.button("导入私钥").clicked() {
            let mut hex = std::mem::take(&mut self.key_hex);
            let mut next = self.public_cfg.clone();
            let result = next.set_key(&hex);
            hex.zeroize();
            match result {
                Ok(()) => {
                    if self.save_public(next) {
                        self.clear_hosts();
                        self.info.ready = true;
                        self.note("已导入客户端私钥，请刷新主机", false);
                    }
                }
                Err(error) => self.note(error.to_string(), true),
            }
        }
        if let Some(pubkey) = self.public_cfg.public_hex() {
            ui.label(
                RichText::new(format!("公钥 {pubkey}"))
                    .monospace()
                    .size(11.)
                    .color(SUB),
            );
        } else {
            label(ui, "尚未导入私钥");
        }
        label(ui, "已授权主机");
        let hosts = self.hosts.clone();
        ComboBox::from_id_salt("public-host")
            .width(width)
            .selected_text(if self.host_name.is_empty() {
                "选择主机".to_owned()
            } else {
                self.host_name.clone()
            })
            .show_ui(ui, |ui| {
                if hosts.is_empty() {
                    label(ui, "刷新后选择已授权主机");
                }
                for name in &hosts {
                    ui.selectable_value(&mut self.host_name, name.clone(), name);
                }
            });
        if ui
            .add_enabled(
                self.host_job.is_none() && self.public_cfg.has_key(),
                Button::new("刷新主机"),
            )
            .clicked()
        {
            self.refresh_hosts(ctx);
        }
    }
    fn side(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let width = ui.available_width();
        let half = (width - 8.) / 2.;
        let idle = self.idle();
        let previous = (self.cfg.server, self.cfg.mac.clone());
        ui.add_enabled_ui(idle, |ui| {
            ui.horizontal(|ui| {
                for (mode, title) in [(false, "客户端"), (true, "服务端")] {
                    let selected = mode == self.cfg.server;
                    if ui
                        .add_sized(
                            [half, 35.],
                            Button::new(RichText::new(title).strong().color(if selected {
                                BLUE
                            } else {
                                SUB
                            }))
                            .fill(if selected { PALE } else { WHITE })
                            .stroke(Stroke::new(1_f32, if selected { BLUE } else { LINE }))
                            .corner_radius(7),
                        )
                        .clicked()
                    {
                        self.change_role(mode, &ctx);
                    }
                }
            });
            ui.add_space(5.);
            if self.public_cfg.active && self.cfg.server {
                self.board_picker(ui, width);
                self.public_wifi(ui, width);
            } else if self.public_cfg.active {
                self.public_client(ui, width, &ctx);
            } else if self.cfg.wireless {
                self.board_picker(ui, width);
            } else {
                label(
                    ui,
                    if self.cfg.server {
                        "允许接入的设备"
                    } else {
                        "连接设备"
                    },
                );
                let selected = self
                    .info
                    .peers
                    .iter()
                    .find(|(mac, _)| mac.eq_ignore_ascii_case(&self.cfg.mac))
                    .map(|(_, name)| name.clone())
                    .unwrap_or_else(|| "选择已配对设备".into());
                ComboBox::from_id_salt("peer")
                    .width(width)
                    .selected_text(selected)
                    .truncate()
                    .show_ui(ui, |ui| {
                        if self.info.peers.is_empty() {
                            label(ui, "配对后点击刷新")
                        }
                        for (mac, name) in &self.info.peers {
                            device_option(ui, &mut self.cfg.mac, mac, format!("{name}   {mac}"));
                        }
                    });
                ui.add(
                    TextEdit::singleline(&mut self.cfg.mac)
                        .hint_text("对端蓝牙地址")
                        .desired_width(f32::INFINITY)
                        .font(TextStyle::Monospace)
                        .margin(vec2(9., 7.)),
                );
            }
            if previous.0 != self.cfg.server || !previous.1.eq_ignore_ascii_case(&self.cfg.mac) {
                self.restore_code();
            }
            // Invalidate the old saved target as soon as editing makes it
            // unusable. Do not write every intermediate keystroke.
            if previous.0 != self.cfg.server
                || !previous.1.eq_ignore_ascii_case(&self.cfg.mac)
                    && (self.cfg.mac.is_empty()
                        || crate::address(previous.1.trim()).is_some()
                        || crate::address(self.cfg.mac.trim()).is_some())
            {
                self.save_config();
            }
            if self.cfg.server {
                label(ui, "本机终端 · 使用当前账户权限");
                ComboBox::from_id_salt("shell")
                    .width(width)
                    .selected_text(SHELLS[self.cfg.shell])
                    .show_ui(ui, |ui| {
                        for (i, title) in SHELLS.iter().enumerate() {
                            if ui
                                .selectable_value(&mut self.cfg.shell, i, *title)
                                .changed()
                            {
                                self.save_config();
                            }
                        }
                    });
                if self.public_cfg.active {
                    label(ui, "板卡连接外部 Wi-Fi。停止服务后还原配对模式。");
                    return;
                }
                if self.cfg.wireless {
                    label(ui, "断开后自动继续监听，点击停止服务可关闭");
                    return;
                }
                label(ui, "固定配对码 · 断开后自动继续监听");
                let previous = self.cfg.fixed_code.clone();
                if !code_input(ui, &mut self.cfg.fixed_code, "设置 6 位数字配对码") {
                    self.note("配对码须为 6 位数字，已拒绝本次输入", true);
                }
                if previous != self.cfg.fixed_code
                    && (previous.len() == 6 || self.cfg.fixed_code.len() == 6)
                {
                    self.save_config();
                }
            } else if !self.public_cfg.active && !self.cfg.wireless {
                ui.horizontal(|ui| {
                    label(ui, "配对码");
                    if ui.checkbox(&mut self.remember, "记住配对码").changed() && !self.remember
                    {
                        self.cfg.remember(None);
                        self.save_config();
                    }
                });
                if !code_input(ui, &mut self.code, "输入服务端显示的 6 位数字") {
                    self.note("配对码须为 6 位数字，已拒绝本次输入", true);
                }
            }
        });
        ui.add_space(4.);
        if self.session_button(ui, width) {
            if idle && self.public_cfg.active && !self.cfg.server {
                self.start_stop(&ctx);
            } else if idle && self.cfg.wireless && self.usb_scan.is_some() {
                self.pending_wireless_start = true;
                self.note("正在检测并启动…", false);
            } else if idle
                && self.cfg.wireless
                && self.cfg.server
                && !self.public_cfg.active
                && !self.board().is_some_and(|b| b.up)
            {
                self.wait_board();
                self.note("等待无线链路建立后开始监听", false);
                self.save_config();
            } else {
                self.start_stop(&ctx)
            }
        }
        ui.add_space(5.);
        ui.separator();
        ui.add_space(2.);
        self.transfer.ui(ui);
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(RichText::new("网络代理").size(15.).strong());
            if !self.cfg.server && self.cfg.proxy_enabled {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(
                            Button::new(RichText::new("复制地址").color(BLUE).size(12.))
                                .frame(false),
                        )
                        .clicked()
                    {
                        ctx.copy_text(format!("socks5h://127.0.0.1:{}", self.cfg.proxy_port));
                        self.note("已复制 SOCKS5 代理地址", false);
                    }
                });
            }
        });
        ui.add_enabled_ui(idle, |ui| {
            if self.cfg.server {
                if ui
                    .checkbox(&mut self.cfg.allow_proxy, "允许网络代理（本机作为出口）")
                    .changed()
                {
                    self.save_config();
                }
                ui.label(
                    RichText::new("不新增网卡，复用本机现有网络出口")
                        .size(12.)
                        .color(SUB),
                );
            } else {
                ui.horizontal(|ui| {
                    if ui
                        .checkbox(&mut self.cfg.proxy_enabled, "启用 SOCKS5")
                        .changed()
                    {
                        self.save_config();
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("127.0.0.1:{}", self.cfg.proxy_port))
                                .monospace()
                                .size(12.)
                                .color(SUB),
                        );
                    });
                });
            }
        });
        if !self.cfg.server {
            let port = self.browser_port();
            let hint = if !self.cfg.proxy_enabled {
                "请先启用 SOCKS5 并连接终端"
            } else if self.proxy_ready == Some(false) {
                "服务端未允许网络代理"
            } else {
                "等待终端连接和代理协商完成"
            };
            let response = ui
                .add_enabled(
                    port.is_some(),
                    styled_button("打开代理浏览器", false).min_size(vec2(width, 33.)),
                )
                .on_disabled_hover_text(hint)
                .on_hover_text("使用当前 SOCKS5 代理打开独立的 Chromium 或 Chrome 窗口");
            if response.clicked()
                && let Some(port) = port
            {
                match proxy_browser::open(port) {
                    Ok(()) => {
                        self.note(format!("已启动代理浏览器 · SOCKS5 127.0.0.1:{port}"), false)
                    }
                    Err(e) => self.note(format!("代理浏览器启动失败：{e}"), true),
                }
            }
        }
        if self.active {
            let st = &self.stats;
            ui.label(
                RichText::new(format!(
                    "会话 ↑ {}   ↓ {}",
                    format_rate(st.wire_tx_bps),
                    format_rate(st.wire_rx_bps)
                ))
                .size(12.)
                .color(SUB),
            )
            .on_hover_text(format!(
                "含加密和帧头，共发送 {}，接收 {}",
                format_bytes(st.wire_tx),
                format_bytes(st.wire_rx)
            ));
        }
        let show_proxy_stats = !idle
            && ((self.cfg.server && self.cfg.allow_proxy)
                || (!self.cfg.server && self.cfg.proxy_enabled)
                || self.stats.total > 0);
        if show_proxy_stats {
            let st = &self.stats;
            let badge = match (self.cfg.server, self.proxy_ready) {
                (_, Some(true)) => ("代理已就绪", Color32::from_rgb(16, 148, 114)),
                (_, Some(false)) => ("服务端未允许代理", Color32::from_rgb(176, 55, 51)),
                (true, None) if self.active => ("客户端未请求代理", SUB),
                (true, None) => ("等待客户端接入", SUB),
                (false, None) => ("等待协商", SUB),
            };
            Frame::new()
                .fill(PALE)
                .stroke(Stroke::new(1_f32, LINE))
                .corner_radius(7)
                .inner_margin(Margin::symmetric(9, 6))
                .show(ui, |ui| {
                    ui.set_width(width - 2.);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(badge.0).size(12.).strong().color(badge.1));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("连接 {} / {}", st.conns, st.total))
                                    .monospace()
                                    .size(12.)
                                    .color(SUB),
                            );
                        });
                    });
                    ui.label(
                        RichText::new(format!(
                            "↑ {} ({})   ↓ {} ({})",
                            format_rate(st.tx_bps),
                            format_bytes(st.tx),
                            format_rate(st.rx_bps),
                            format_bytes(st.rx)
                        ))
                        .monospace()
                        .size(11.5)
                        .color(INK),
                    );
                });
        }
        ui.add_space(4.);
        ui.separator();
        ui.add_space(3.);
        ui.horizontal(|ui| {
            ui.label(RichText::new("快捷操作").size(15.).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add_enabled(
                        idle,
                        Button::new(RichText::new("调整参数").color(BLUE)).frame(false),
                    )
                    .clicked()
                {
                    self.settings = Some(self.cfg.clone());
                }
            });
        });
        ui.add_enabled_ui(self.scan.is_none(), |ui| {
            let state = self.info.suspend;
            let name = match state {
                Some(true) => "关闭蓝牙休眠",
                Some(false) => "恢复蓝牙休眠",
                None => "无电源控制",
            };
            ui.horizontal(|ui| {
                if !self.cfg.wireless {
                    ui.add_enabled_ui(state.is_some(), |ui| {
                        if button(ui, name, half, false) {
                            let desired = !state.unwrap();
                            self.setting(
                                &ctx,
                                move || device::toggle_suspend(desired),
                                move |info| {
                                    device::confirm_setting("适配器自动休眠", desired, info.suspend)
                                },
                            );
                        }
                    })
                    .response
                    .on_hover_text(
                        "更改本机蓝牙适配器的省电设置，退出后仍生效。可能需要管理员权限。",
                    );
                }
                if button(
                    ui,
                    if self.awake.active() {
                        "允许电脑睡眠"
                    } else {
                        "阻止电脑睡眠"
                    },
                    if self.cfg.wireless { width } else { half },
                    false,
                ) {
                    match self.awake.toggle() {
                        Err(e) => self.note(e.to_string(), true),
                        Ok(()) => self.note(
                            if self.awake.active() {
                                "本程序运行期间阻止电脑自动睡眠"
                            } else {
                                "已释放电脑睡眠限制"
                            },
                            false,
                        ),
                    }
                }
            });
            if self.cfg.wireless {
                return;
            }
            ui.horizontal(|ui| {
                if button(ui, "蓝牙设置", half, false)
                    && let Err(e) = device::settings()
                {
                    self.note(e.to_string(), true)
                }
                #[cfg(target_os = "linux")]
                if !self.info.ready {
                    if button(ui, "启用蓝牙", half, true) {
                        self.setting(&ctx, device::enable, |info| {
                            info.require_ready()?;
                            Ok("蓝牙已启用".into())
                        });
                    }
                } else {
                    let mut desired = self.info.fast;
                    ComboBox::from_id_salt("fast_connect")
                        .width(half)
                        .selected_text(match desired {
                            Some(true) => "快速连接 · 开",
                            Some(false) => "快速连接 · 关",
                            None => "快速连接 · 未知",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut desired, Some(true), "开启快速连接");
                            ui.selectable_value(&mut desired, Some(false), "关闭快速连接");
                        });
                    if let Some(on) = desired
                        && desired != self.info.fast
                    {
                        self.setting(
                            &ctx,
                            move || device::fast(on),
                            move |info| device::confirm_setting("快速连接", on, info.fast),
                        );
                    }
                }
                #[cfg(windows)]
                if button(ui, "复制本机地址", half, false) {
                    if let Some(mac) = self
                        .info
                        .local
                        .split_whitespace()
                        .next_back()
                        .filter(|s| crate::address(s).is_some())
                    {
                        ctx.copy_text(mac.to_owned());
                        self.note("已复制本机蓝牙地址", false);
                    } else {
                        self.note("未找到本机蓝牙地址", true);
                    }
                }
            });
        });
        if !self.cfg.wireless
            && let Some(result) = &self.adapter_result
        {
            let (message, color) = match result {
                Ok(msg) => (msg, BLUE),
                Err(err) => (err, Color32::from_rgb(176, 55, 51)),
            };
            ui.add(Label::new(RichText::new(message).color(color)).truncate())
                .on_hover_text(message);
        }
    }
    // A prompt can precede Active on a different pipe. Publish the screen
    // and the input focus together. Retain the last frame after shutdown.
    fn screen_visible(&self) -> bool {
        // Scrolling across blank pages must not destroy the history view.
        self.screen_published
    }
    fn console(&mut self, ui: &mut Ui, rect: Rect) {
        let p = ui.painter().clone();
        let ctx = ui.ctx().clone();
        let dim = Color32::from_rgb(150, 170, 199);
        p.rect_filled(rect, 13, terminal::BG);
        let tl = rect.min;
        p.text(
            tl + vec2(19., 25.),
            Align2::LEFT_CENTER,
            if self.cfg.server {
                "服务日志"
            } else {
                "交互终端"
            },
            FontId::proportional(16.),
            WHITE,
        );
        let medium = if self.public_cfg.active {
            "公网".to_owned()
        } else if self.cfg.wireless {
            "S2 Mini".to_owned()
        } else {
            format!("RFCOMM  /  {:02}", self.cfg.channel)
        };
        let header_meta = if !self.cfg.server && self.vt.selected() {
            "选区已暂停显示 · Esc 取消".to_owned()
        } else if !self.cfg.server && self.cfg.proxy_enabled {
            format!("{medium}  ·  SOCKS5 :{}", self.cfg.proxy_port)
        } else if self.cfg.server && self.cfg.allow_proxy {
            format!("{medium}  ·  允许代理出口")
        } else {
            medium
        };
        p.text(
            tl + vec2(111., 26.),
            Align2::LEFT_CENTER,
            header_meta,
            FontId::monospace(13.),
            dim,
        );
        p.hline(
            rect.x_range(),
            rect.top() + 51.,
            Stroke::new(1_f32, Color32::from_rgb(45, 60, 80)),
        );
        let mut inner = Rect::from_min_max(tl + vec2(19., 66.), rect.max - vec2(19., 15.));
        self.share_bar(ui, &mut inner);
        let toolbar = Rect::from_min_size(rect.right_top() + vec2(-222., 9.), vec2(206., 32.));
        ui.scope_builder(
            UiBuilder::new()
                .max_rect(toolbar)
                .layout(Layout::right_to_left(Align::Center)),
            |ui| {
                let link =
                    |s: &str| Button::new(RichText::new(s).color(dim).size(13.)).frame(false);
                let selected = !self.cfg.server && self.vt.selected();
                if ui
                    .add_enabled(
                        self.cfg.server || self.screen_visible(),
                        link(if selected { "复制选区" } else { "复制" }),
                    )
                    .on_hover_text(if self.cfg.server {
                        "复制服务日志"
                    } else if selected {
                        "复制选区并恢复实时显示 · Ctrl+C 复制 · Esc 取消"
                    } else {
                        "拖动鼠标选择文字，无选区时复制当前屏幕"
                    })
                    .clicked()
                {
                    if self.cfg.server {
                        ctx.copy_text(self.log.iter().cloned().collect::<Vec<_>>().join("\n"));
                    } else {
                        self.vt.copy_to(&ctx);
                        self.focus = true;
                    }
                }
                if !self.cfg.server
                    && self.active
                    && let Some(job) = &self.job
                    && ui.add(link("Ctrl+C")).clicked()
                {
                    self.vt.clear_selection();
                    if let Err(e) = job.tx.keys(&[3]) {
                        self.input_error(e);
                    }
                    self.focus = true;
                }
                if !self.cfg.server {
                    ui.menu_button("日志", |ui| {
                        ui.set_max_width(480.);
                        if ui.button("复制日志").clicked() {
                            ctx.copy_text(self.log.iter().cloned().collect::<Vec<_>>().join("\n"));
                            ui.close_menu();
                        }
                        ScrollArea::vertical()
                            .id_salt("session-log")
                            .max_height(260.)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for line in &self.log {
                                    ui.label(line);
                                }
                            });
                    });
                }
            },
        );
        if self.cfg.server {
            ui.scope_builder(UiBuilder::new().max_rect(inner), |ui| {
                ScrollArea::vertical()
                    .id_salt("service-log")
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for s in &self.log {
                            ui.label(RichText::new(s).color(dim).monospace().size(14.));
                        }
                    });
            });
        } else if self.screen_visible() {
            let tx = self.job.as_ref().filter(|_| self.active).map(|s| &s.tx);
            if let Err(err) = terminal::draw(
                ui,
                inner,
                &mut self.vt,
                tx,
                self.cfg.font,
                std::mem::take(&mut self.focus),
            ) {
                self.input_error(err)
            }
        } else {
            let center = inner.center() - vec2(0., 41.);
            for (r, c) in [
                (64., Color32::from_rgb(27, 43, 68)),
                (47., Color32::from_rgb(36, 57, 88)),
            ] {
                p.circle_stroke(center, r, Stroke::new(1_f32, c));
            }
            p.circle_filled(center, 32., Color32::from_rgb(30, 57, 98));
            let draw_icon = if self.cfg.wireless || self.public_cfg.active {
                wifi_icon
            } else {
                bt_icon
            };
            draw_icon(&p, center, 1.55, Color32::from_rgb(123, 179, 255));
            p.text(
                center + vec2(0., 91.),
                Align2::CENTER_CENTER,
                if self.job.is_some() {
                    "正在建立连接"
                } else {
                    "等待连接"
                },
                FontId::proportional(21.),
                WHITE,
            );
            p.text(
                center + vec2(0., 128.),
                Align2::CENTER_CENTER,
                if self.uses_public_client() {
                    "导入客户端私钥，刷新并选择已授权主机"
                } else if self.public_cfg.active {
                    "扫描外部 Wi-Fi，由板卡连接公网"
                } else if self.cfg.wireless {
                    "接入配套的 S2 Mini，等待服务端监听"
                } else {
                    "选择蓝牙设备，输入服务端配对码"
                },
                FontId::proportional(15.),
                dim,
            );
            p.text(
                center + vec2(0., 154.),
                Align2::CENTER_CENTER,
                if self.uses_public_client() {
                    "通过本机网络连接"
                } else if self.public_cfg.active {
                    "电脑不加入该 Wi-Fi，退出后恢复配对模式"
                } else if self.cfg.wireless {
                    "板卡自动验证，无需电脑加入热点"
                } else {
                    "可按设备记住配对码"
                },
                FontId::proportional(13.),
                dim,
            );
            if self.job.is_none() && self.error {
                ui.scope_builder(
                    UiBuilder::new().max_rect(Rect::from_min_max(
                        inner.left_bottom() - vec2(0., 100.),
                        inner.max,
                    )),
                    |ui| {
                        ScrollArea::vertical()
                            .id_salt("connection-errors")
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for m in self.log.iter().rev().take(3).rev() {
                                    ui.label(RichText::new(m).color(dim).monospace());
                                }
                            });
                    },
                );
            }
        }
    }
    fn medium_selector(ui: &mut Ui, mode: u8, enabled: bool) -> u8 {
        let mut next = mode;
        ui.add_enabled_ui(enabled, |ui| {
            let (r, _) = ui.allocate_exact_size(vec2(204., 36.), Sense::hover());
            let track = if enabled {
                PALE
            } else {
                Color32::from_rgb(236, 240, 246)
            };
            ui.painter().rect_filled(r, 8, track);
            let width = r.width() / 3.;
            let first = Rect::from_min_size(r.min, vec2(width, r.height()));
            for (index, title, rect) in [
                (0, "蓝牙", first),
                (1, "无线", first.translate(vec2(width, 0.))),
                (2, "公网", first.translate(vec2(width * 2., 0.))),
            ] {
                let response = ui
                    .interact(
                        rect,
                        ui.make_persistent_id(("medium", index)),
                        Sense::click(),
                    )
                    .on_disabled_hover_text("请等待当前操作完成，并断开连接或停止服务")
                    .on_hover_cursor(if enabled {
                        CursorIcon::PointingHand
                    } else {
                        CursorIcon::NotAllowed
                    });
                if response.clicked() {
                    next = index;
                }
                let selected = mode == index;
                if selected || (enabled && (response.hovered() || response.has_focus())) {
                    let fill = if selected {
                        if enabled {
                            BLUE
                        } else {
                            Color32::from_rgb(148, 169, 214)
                        }
                    } else {
                        WHITE
                    };
                    ui.painter().rect_filled(rect.shrink(3.), 6, fill);
                }
                let fg = if selected {
                    WHITE
                } else if enabled {
                    INK
                } else {
                    Color32::from_rgb(140, 152, 170)
                };
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    title,
                    FontId::proportional(15.),
                    fg,
                );
            }
        });
        next
    }
    fn can_switch_mode(&self) -> bool {
        // Keep ownership of the adapter task until it returns, including
        // time spent in the OS authorization prompt.
        self.idle()
            && self.scan.is_none()
            && !(cfg!(target_os = "linux")
                && self.usb_scan.is_some()
                && self.refresh_mode == Refresh::Manual)
    }
    fn mode_switch(&mut self, ui: &mut Ui) {
        let current = self.medium();
        let next = Self::medium_selector(ui, current, self.can_switch_mode());
        if next == current {
            return;
        }
        if self.public_cfg.active != (next == 2) {
            let mut settings = self.public_cfg.clone();
            settings.active = next == 2;
            if !self.save_public(settings) {
                return;
            }
        }
        self.public_board.release();
        self.cfg.wireless = next != 0;
        self.init_mode(ui.ctx());
        self.save_config();
    }
    fn parameters(&mut self, ctx: &Context) {
        let Some(s) = &mut self.settings else { return };
        let mut open = true;
        let mut apply = false;
        let mut cancel = false;
        Window::new("连接参数")
            .open(&mut open)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.set_width(410.);
                ui.add_space(8.);
                Grid::new("options")
                    .num_columns(2)
                    .spacing(vec2(22., 12.))
                    .show(ui, |ui| {
                        if !s.wireless {
                            ui.label("蓝牙通道");
                            ui.add(Slider::new(&mut s.channel,1..=30));
                            ui.end_row();
                        }
                        for (name, v, range, unit) in [
                            ("发送分块", &mut s.chunk, 1..=8, " KiB"),
                            ("发送超时", &mut s.timeout, 3..=120, " 秒"),
                            (if s.wireless { "连接超时" } else { "配对超时" }, &mut s.connect, 5..=90, " 秒"),
                            ("终端字号", &mut s.font, 12..=22, " pt"),
                        ] {
                            ui.label(name);
                            ui.add(Slider::new(v, range).suffix(unit));
                            ui.end_row();
                        }
                        ui.label("SOCKS5 端口");
                        ui.add(DragValue::new(&mut s.proxy_port).range(1..=65535));
                        ui.end_row();
                    });
                ui.add_space(8.);
                label(ui, if s.wireless { "两块板需成对烧录。AP 和 Station 均可作为终端服务端。" } else { "两端通道须一致，固定码为六位数字，断开后自动续听。代理支持远端 DNS 并优先保障终端响应。" });
                ui.add_space(8.);
                ui.horizontal(|ui| {
                    if button(ui, "恢复默认", 110., false) {
                        let d = Config::default();
                        if !s.wireless { s.channel = d.channel; }
                        s.chunk = d.chunk;
                        s.timeout = d.timeout;
                        s.connect = d.connect;
                        s.font = d.font;
                        s.proxy_port = d.proxy_port;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        apply = button(ui, "保存参数", 110., true);
                        cancel = button(ui, "取消", 77., false);
                    });
                });
            });
        if apply {
            // Only apply fields owned by the dialog. USB scans and mode changes
            // may have changed the selected board while the dialog was open.
            self.cfg.chunk = s.chunk;
            self.cfg.timeout = s.timeout;
            self.cfg.connect = s.connect;
            self.cfg.font = s.font;
            self.cfg.proxy_port = s.proxy_port;
            if !s.wireless {
                self.cfg.channel = s.channel;
            }
            self.settings = None;
            self.save_config();
            if self.save_error.is_none() {
                self.note("参数已保存，下次连接生效", false)
            }
        } else if cancel || !open || ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.settings = None
        }
    }
}
impl eframe::App for App {
    fn update(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        // Do not start discovery or auto-save until the user resolves a load failure.
        if let Some((file, err)) = &self.load_error {
            let mut retry = false;
            let mut reset = false;
            CentralPanel::default().show(ctx, |ui| {
                ui.heading(if *file == SettingsFile::Public {
                    "无法加载公网设置 public.json"
                } else {
                    "无法加载设置"
                });
                ui.label(err.to_string());
                ui.label("请检查设置文件后重试，或关闭窗口保留文件。");
                retry = ui.button("重新读取").clicked();
                if err.kind() == io::ErrorKind::InvalidData {
                    ui.label(if *file == SettingsFile::Public {
                        "重置公网设置将清除私钥、额外授权公钥、注册名称和自定义中继地址。"
                    } else {
                        "重置将清除设备选择和保存的配对码。"
                    });
                    reset = ui.button("重置并继续").clicked();
                }
            });
            if retry || reset {
                if reset {
                    let result = match file {
                        SettingsFile::Public => crate::public::Settings::reset(),
                        SettingsFile::Main => Config::default().save(),
                    };
                    if let Err(error) = result {
                        self.load_error = Some((*file, error));
                        return;
                    }
                }
                *self = Self::startup(ctx, Config::load());
                if self.load_error.is_none() {
                    self.listen(ctx)
                }
                ctx.request_repaint();
            }
            return;
        }
        // Persist a unique auto-selection just like an explicit selection,
        // even when the user intends to connect through MCP.
        let selecting = self.selected_target().is_empty();
        self.poll(ctx);
        self.poll_share(ctx);
        if selecting && !self.selected_target().is_empty() {
            self.save_config();
        }
        CentralPanel::default()
            .frame(Frame::NONE.fill(Color32::from_rgb(242, 245, 250)))
            .show(ctx, |ui| {
                if self.settings.is_some()
                    || self.transfer.picking()
                    || self.blocked()
                    || self.maintaining.is_some()
                    || self.confirm_board.is_some()
                {
                    ui.disable();
                }
                let all = ui.max_rect();
                let p = ui.painter().clone();
                p.rect_filled(
                    Rect::from_min_size(all.min, vec2(all.width(), 68.)),
                    0,
                    WHITE,
                );
                p.hline(all.x_range(), 68., Stroke::new(1_f32, LINE));
                let logo = self.logo.get_or_insert_with(|| {
                    ctx.load_texture(
                        "tautog-logo",
                        ColorImage::from(LOGO.clone()),
                        TextureOptions::LINEAR,
                    )
                });
                p.image(
                    logo.id(),
                    Rect::from_center_size(pos2(42., 34.), vec2(40., 40.)),
                    Rect::from_min_max(Pos2::ZERO, pos2(1., 1.)),
                    WHITE,
                );
                p.text(
                    pos2(72., 34.),
                    Align2::LEFT_CENTER,
                    "无线终端",
                    FontId::proportional(21.),
                    INK,
                );
                p.text(
                    pos2(176., 36.),
                    Align2::LEFT_CENTER,
                    if self.public_cfg.active {
                        "公网 · PTY"
                    } else if self.cfg.wireless {
                        "S2 · PTY"
                    } else {
                        "BT · PTY"
                    },
                    FontId::monospace(13.),
                    SUB,
                );
                let top = Rect::from_min_max(pos2(285., 14.), pos2(all.right() - 24., 54.));
                ui.scope_builder(
                    UiBuilder::new()
                        .max_rect(top)
                        .layout(Layout::right_to_left(Align::Center)),
                    |ui| {
                        self.mode_switch(ui);
                        ui.add_space(6.);
                        let scanning = if self.uses_public_client() {
                            self.host_job.is_some()
                        } else if self.cfg.wireless {
                            self.usb_scan.is_some() && self.refresh_mode != Refresh::Background
                        } else {
                            self.scan.is_some()
                        };
                        if ui
                            .add_enabled(
                                !(scanning
                                    || self.cfg.wireless && self.job.is_some()
                                    || self.public_board.releasing()
                                    || self.wifi_job.is_some()),
                                Button::new(if scanning { "读取中…" } else { "刷新" })
                                    .corner_radius(6),
                            )
                            .clicked()
                        {
                            self.refresh(ctx)
                        }
                        let (text, ready) = if self.public_cfg.active && !self.cfg.server {
                            ("公网 · 本机网络".into(), self.public_cfg.has_key())
                        } else if self.public_cfg.active {
                            match self.board() {
                                Some(board) => (
                                    format!(
                                        "USB · {} · {}",
                                        board.role(),
                                        if board.busy {
                                            "使用中"
                                        } else {
                                            "公网出口"
                                        }
                                    ),
                                    !board.busy,
                                ),
                                None => (self.info.local.clone(), false),
                            }
                        } else if self.cfg.wireless {
                            match self.board() {
                                Some(b) => (
                                    format!(
                                        "USB · {} · {}",
                                        b.role(),
                                        if b.busy {
                                            "使用中"
                                        } else if b.up {
                                            "无线已连接"
                                        } else {
                                            "等待对端"
                                        }
                                    ),
                                    b.up && !b.busy,
                                ),
                                None => (self.info.local.clone(), false),
                            }
                        } else {
                            (self.info.local.clone(), self.info.ready)
                        };
                        ui.label(RichText::new(text).color(SUB).size(14.));
                        let (r, _) = ui.allocate_exact_size(vec2(13., 15.), Sense::hover());
                        p.circle_filled(
                            r.center(),
                            4.,
                            if ready {
                                Color32::from_rgb(16, 176, 135)
                            } else {
                                SUB
                            },
                        );
                    },
                );
                let left = Rect::from_min_max(pos2(22., 88.), pos2(344., all.bottom() - 52.));
                p.rect_filled(left, 13, WHITE);
                p.rect_stroke(left, 13, Stroke::new(1_f32, LINE), StrokeKind::Inside);
                ui.scope_builder(UiBuilder::new().max_rect(left.shrink(19.)), |ui| {
                    // Sibling scopes share a persistent id. The log must never
                    // reuse the sidebar's scroll offset or drag rectangle.
                    ScrollArea::vertical()
                        .id_salt(("sidebar", self.medium(), self.cfg.server))
                        .auto_shrink([false, false])
                        .show(ui, |ui| self.side(ui));
                });
                let term = Rect::from_min_max(pos2(364., 88.), all.max - vec2(22., 52.));
                self.console(ui, term);
                let bottom =
                    Rect::from_min_max(pos2(24., all.bottom() - 48.), all.max - vec2(24., 4.));
                ui.scope_builder(
                    UiBuilder::new()
                        .max_rect(bottom)
                        .layout(Layout::left_to_right(Align::Center)),
                    |ui| {
                        let text = if self.active {
                            "已接入"
                        } else if self.pending_wireless_start {
                            "正在检测"
                        } else if self.supervisor.recovering() {
                            "等待恢复监听"
                        } else if self.job.is_some() {
                            if self.cfg.server {
                                "服务运行中"
                            } else {
                                "连接中"
                            }
                        } else {
                            "未连接"
                        };
                        ui.label(RichText::new(text).strong().color(if self.active {
                            BLUE
                        } else {
                            SUB
                        }));
                        if let Some(err) = &self.output_error {
                            ui.separator();
                            ui.colored_label(Color32::from_rgb(176, 55, 51), "终端输出异常")
                                .on_hover_text(err);
                        }
                        if let Some(err) = &self.save_error
                            && self.status != *err
                        {
                            ui.separator();
                            ui.colored_label(Color32::from_rgb(176, 55, 51), "设置未保存")
                                .on_hover_text(err);
                        }
                        ui.separator();
                        ui.add(
                            Label::new(RichText::new(&self.status).size(13.).color(
                                if self.error {
                                    Color32::from_rgb(176, 55, 51)
                                } else {
                                    SUB
                                },
                            ))
                            .truncate(),
                        )
                        .on_hover_text(&self.status);
                    },
                );
            });
        self.parameters(ctx);
        self.share_windows(ctx);
        self.board_dialog(ctx);
        self.transfer.poll_picker(ctx, frame);
    }
}

fn main_viewport() -> ViewportBuilder {
    ViewportBuilder::default()
        .with_icon(LOGO.clone())
        .with_inner_size([1180., 740.])
        .with_min_inner_size([930., 650.])
}

pub fn run() -> io::Result<()> {
    // Keep ownership outside App: loading/resetting settings can replace App.
    let Some(mut instance) = instance::Instance::acquire()? else {
        return Ok(());
    };
    let options = eframe::NativeOptions {
        #[cfg(target_os = "linux")]
        vsync: false,
        viewport: main_viewport(),
        ..Default::default()
    };
    eframe::run_native(
        "无线终端 · BT · PTY",
        options,
        Box::new(|cc| {
            instance.attach(cc)?;
            Ok(Box::new(App::new(&cc.egui_ctx)))
        }),
    )
    .map_err(|e| io::Error::other(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_icon_and_header_share_the_embedded_logo() {
        let icon = main_viewport().icon.unwrap();
        assert_eq!((icon.width, icon.height), (128, 128));
        let image = ColorImage::from(LOGO.clone());
        assert_eq!(image.size, [128, 128]);
        assert!(image.pixels.iter().any(|p| *p != image.pixels[0]));
        // The Windows resource is generated separately at build time.
        #[cfg(windows)]
        {
            let ico = include_bytes!(concat!(env!("OUT_DIR"), "/tautog.ico"));
            let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
            let entries = &ico[6..6 + 16 * count];
            let frame = entries
                .chunks_exact(16)
                .find(|e| e[..2] == [128, 128])
                .unwrap();
            let length = u32::from_le_bytes(frame[8..12].try_into().unwrap()) as usize;
            let start = u32::from_le_bytes(frame[12..16].try_into().unwrap()) as usize;
            let resource = image::load_from_memory(&ico[start..start + length]).unwrap();
            assert_eq!(resource.into_rgba8().as_raw(), &icon.rgba);
        }
    }

    #[test]
    fn invalid_pin_edits_never_change_the_selected_code() {
        let mut code = "001234".to_owned();
        for bad in ["1234567", "123x456", "１２３４５６", "012345\n"] {
            assert!(!accept_code_edit(&mut code, bad.into()));
            assert_eq!(code, "001234");
        }
        for valid in ["", "01", "012345"] {
            assert!(accept_code_edit(&mut code, valid.into()));
            assert_eq!(code, valid);
        }
    }
    #[test]
    fn action_and_client_diagnostics_survive_while_connected() {
        let mut app = fake_client();
        let events = inject(&mut app, true);
        let ctx = Context::default();
        app.poll(&ctx);
        let status = app.status.clone();
        let (tx, rx) = mpsc::channel();
        app.begin_scan(Purpose::Action, rx);
        tx.send((device::Info::default(), Err("permission refused".into())))
            .unwrap();
        events.send(Msg::Log(123, "USB summary".into())).unwrap();
        events
            .send(Msg::OutputError("pipe failure".into()))
            .unwrap();
        app.poll(&ctx);
        assert_eq!(app.status, status);
        assert_eq!(app.adapter_result, Some(Err("permission refused".into())));
        assert!(
            app.log
                .iter()
                .any(|s| s == "1970-01-01 08:00:00.123  USB summary")
        );
        assert_eq!(app.output_error.as_deref(), Some("pipe failure"));
        drop(events);
        app.poll(&ctx);
        assert!(app.output_error.is_some());
    }
    #[test]
    fn failed_list_does_not_clear_or_autoselect_cached_peers() {
        let mut app = fake_client();
        app.cfg.mac.clear();
        app.info.adapter = Some(1);
        app.info.local = "before rename".into();
        app.info
            .peers
            .push(("11:22:33:44:55:66".into(), "old".into()));
        app.finish_scan(
            app.discovery(),
            Some((
                device::Info {
                    ready: true,
                    adapter: Some(1),
                    local: "after rename".into(),
                    peers_error: Some("peer query failed".into()),
                    ..Default::default()
                },
                Ok(String::new()),
            )),
        );
        assert_eq!(app.info.peers.len(), 1);
        assert!(app.cfg.mac.is_empty() && app.error && app.status.contains("peer query failed"));
        app.finish_scan(
            app.discovery(),
            Some((
                device::Info {
                    adapter: Some(2),
                    local: "after rename".into(),
                    peers_error: Some("different adapter".into()),
                    ..Default::default()
                },
                Ok(String::new()),
            )),
        );
        assert!(app.info.peers.is_empty() && app.error && app.cfg.mac.is_empty());
        app.finish_scan(
            app.discovery(),
            Some((
                device::Info {
                    ready: true,
                    ..Default::default()
                },
                Ok(String::new()),
            )),
        );
        assert!(app.info.peers.is_empty() && !app.error);
    }

    #[test]
    fn adapter_action_blocks_mode_change_until_completion() {
        let mut app = App::from_config(Config::default());
        let ctx = Context::default();
        let (tx, rx) = mpsc::channel();
        app.begin_scan(app.discovery(), rx);
        assert!(!app.can_switch_mode());
        tx.send((device::Info::default(), Ok(String::new())))
            .unwrap();
        app.poll(&ctx);
        assert!(app.can_switch_mode());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn manual_usb_authorization_keeps_ownership_until_result() {
        let mut app = App::from_config(Config::default());
        app.cfg.wireless = true;
        let (tx, rx) = mpsc::channel();
        app.usb_scan = Some(rx);
        app.refresh_mode = Refresh::Background;
        assert!(app.can_switch_mode());
        app.refresh_mode = Refresh::Manual;
        assert!(!app.can_switch_mode());
        tx.send(Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "需要 USB 授权",
        )))
        .unwrap();
        app.poll_usb(&Context::default());
        assert!(app.can_switch_mode());
        assert_eq!(app.info.local, "USB 权限不足");
    }

    #[test]
    fn unreadable_settings_block_discovery_and_session_startup() {
        let app = App::startup(&Context::default(), Err(io::ErrorKind::InvalidData.into()));
        assert!(app.load_error.is_some());
        assert!(app.scan.is_none() && app.usb_scan.is_none() && app.job.is_none());
    }
    fn fake_client() -> App {
        let mut app = App::from_config(Config::default());
        app.cfg.server = false;
        app.cfg.mac = "11:22:33:44:55:66".into();
        app
    }
    fn inject(app: &mut App, active: bool) -> mpsc::SyncSender<Msg> {
        let id = app.supervisor.start(app.cfg.server);
        let (job, tx) = Session::finished_worker(id, app.cfg.server);
        app.job = Some(job);
        tx.send(Msg::State(crate::lifecycle::Event {
            id,
            phase: if active {
                Phase::Active
            } else {
                Phase::Closing
            },
            end: if active {
                None
            } else {
                Some(End::Authentication)
            },
            proxy: None,
            message: if active { "connected" } else { "rejected" }.into(),
        }))
        .unwrap();
        tx
    }
    #[test]
    fn browser_requires_this_clients_active_approved_proxy() {
        let mut app = fake_client();
        app.cfg.proxy_enabled = true;
        app.cfg.proxy_port = 22080;
        assert_eq!(app.browser_port(), None);
        let tx = inject(&mut app, true);
        let ctx = Context::default();
        app.poll(&ctx);
        assert_eq!(app.browser_port(), None);
        for allowed in [false, true] {
            tx.send(Msg::State(crate::lifecycle::Event {
                id: app.supervisor.id,
                phase: Phase::Active,
                end: None,
                proxy: Some(allowed),
                message: "connected".into(),
            }))
            .unwrap();
            app.poll(&ctx);
            assert_eq!(app.browser_port(), allowed.then_some(22080));
        }
        app.cfg.server = true;
        assert_eq!(app.browser_port(), None);
        app.cfg.server = false;
        app.cfg.proxy_enabled = false;
        assert_eq!(app.browser_port(), None);
        app.cfg.proxy_enabled = true;
        app.start_stop(&ctx);
        assert_eq!(app.browser_port(), None);
    }

    #[test]
    fn lost_discovery_worker_reports_separately_after_session_start() {
        let mut app = fake_client();
        let ctx = Context::default();
        let (tx, rx) = mpsc::channel();
        app.begin_scan(app.discovery(), rx);
        let _events = inject(&mut app, true);
        app.poll(&ctx);
        let status = app.status.clone();
        drop(tx);
        app.poll(&ctx);
        assert!(app.active && app.status == status);
        assert!(matches!(app.adapter_result, Some(Err(ref error)) if error.contains("检测线程")));
        assert!(app.log.iter().any(|line| line.contains("检测线程")));
    }
    #[test]
    fn late_bluetooth_scan_updates_list_without_hiding_auth_failure() {
        let ctx = Context::default();
        for late in [false, true] {
            let mut app = fake_client();
            let (tx, rx) = mpsc::channel();
            app.begin_scan(app.discovery(), rx);
            drop(inject(&mut app, false));
            if late {
                app.poll(&ctx);
            }
            let info = device::Info {
                ready: true,
                peers: vec![(app.cfg.mac.clone(), "Test".into())],
                ..Default::default()
            };
            tx.send((info, Ok(String::new()))).unwrap();
            app.poll(&ctx);
            assert!(app.idle() && app.info.ready && app.supervisor.phase == Phase::Failed);
            assert!(app.error && app.status == "rejected");
        }
    }
    #[test]
    fn scan_started_while_busy_never_replaces_final_status() {
        let mut app = fake_client();
        let ctx = Context::default();
        let events = inject(&mut app, false);
        let (tx, rx) = mpsc::channel();
        app.begin_scan(app.discovery(), rx);
        drop(events);
        app.poll(&ctx);
        tx.send((
            device::Info {
                ready: true,
                ..Default::default()
            },
            Ok(String::new()),
        ))
        .unwrap();
        app.poll(&ctx);
        assert!(app.info.ready && app.error && app.status == "rejected");
    }
    #[test]
    fn prompt_before_active_preserves_first_keystroke() {
        let mut app = fake_client();
        let ctx = Context::default();
        let id = app.supervisor.start(false);
        let (session, events) = Session::finished_worker(id, false);
        app.job = Some(session);
        app.focus = true;
        app.vt
            .feed(b"prompt", &app.job.as_ref().unwrap().tx)
            .unwrap();
        app.poll(&ctx);
        console_frame(&mut app, &ctx, vec![]);
        assert!(app.focus && !app.screen_visible());
        events
            .send(Msg::State(crate::lifecycle::Event {
                id,
                phase: Phase::Active,
                end: None,
                proxy: None,
                message: "connected".into(),
            }))
            .unwrap();
        app.poll(&ctx);
        assert!(app.screen_visible());
        console_frame(&mut app, &ctx, vec![Event::Text("x".into())]);
        assert_eq!(app.job.as_ref().unwrap().tx.snapshot(), b"x");
    }
    #[test]
    fn failed_save_remains_visible_after_connect() {
        let mut app = fake_client();
        app.remember = true;
        app.code = "000000".into();
        let _events = inject(&mut app, true);
        app.poll_with(&Context::default(), |cfg| {
            assert_eq!(cfg.saved_code(), Some("000000"));
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert!(app.active && app.error && app.status.contains("设置保存失败"));
        app.note("other", false);
        assert!(app.save_error.is_some());
        app.record_save(Ok(()));
        assert!(app.save_error.is_none());
        assert_eq!(app.status, "other");
        app.record_save(Err(io::ErrorKind::PermissionDenied.into()));
        app.record_save(Ok(()));
        assert!(!app.error && app.status == "设置已保存");
    }
    #[test]
    fn partial_scan_cancels_pending_without_claiming_removal() {
        let mut app = fake_client();
        app.cfg.wireless = true;
        app.cfg.board = "AABBCCDDEEFF".into();
        app.pending_wireless_start = true;
        let (tx, rx) = mpsc::channel();
        app.usb_scan = Some(rx);
        tx.send(Ok(wireless::Scan {
            partial_error: Some("timeout".into()),
            boards: vec![wireless::tests::test_board()],
            diagnostics: vec![],
        }))
        .unwrap();
        app.poll_usb(&Context::default());
        assert!(
            app.idle()
                && app.error
                && app.status.contains("timeout")
                && !app.status.contains("移除")
        );
        assert_eq!(app.cfg.board, "AABBCCDDEEFF");
    }

    fn console_frame(app: &mut App, ctx: &Context, events: Vec<Event>) {
        let _ = ctx.run(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1100., 700.))),
                events,
                ..Default::default()
            },
            |ctx| {
                CentralPanel::default().show(ctx, |ui| {
                    app.console(ui, Rect::from_min_size(pos2(10., 10.), vec2(1000., 600.)))
                });
            },
        );
    }
    #[test]
    fn disconnected_history_can_scroll_across_blank_pages() {
        let mut app = fake_client();
        let events = inject(&mut app, true);
        let ctx = Context::default();
        app.poll(&ctx);
        let text = format!("first{}last", "\r\n".repeat(100));
        app.vt
            .feed(text.as_bytes(), &app.job.as_ref().unwrap().tx)
            .unwrap();
        drop(events);
        app.poll(&ctx);
        assert!(!app.active && app.screen_visible());
        let pos = pos2(250., 200.);
        console_frame(&mut app, &ctx, vec![Event::PointerMoved(pos)]);
        for amount in [320., 800.] {
            console_frame(
                &mut app,
                &ctx,
                vec![
                    Event::PointerMoved(pos),
                    Event::MouseWheel {
                        unit: MouseWheelUnit::Point,
                        delta: vec2(0., amount),
                        modifiers: Modifiers::NONE,
                    },
                ],
            );
            if amount == 320. {
                assert!(app.vt.contents().is_empty());
                assert!(app.screen_visible());
            }
        }
        assert!(app.vt.contents().contains("first"));
    }
    #[test]
    fn closing_console_ignores_keys_and_preserves_status() {
        let mut app = fake_client();
        let _events = inject(&mut app, true);
        let ctx = Context::default();
        app.poll(&ctx);
        app.vt
            .feed(b"prompt", &app.job.as_ref().unwrap().tx)
            .unwrap();
        app.focus = true;
        console_frame(&mut app, &ctx, vec![]);
        console_frame(&mut app, &ctx, vec![Event::Text("x".into())]);
        assert_eq!(app.job.as_ref().unwrap().tx.snapshot(), b"x");
        app.start_stop(&ctx);
        let status = app.status.clone();
        console_frame(&mut app, &ctx, vec![Event::Text("y".into())]);
        assert_eq!(app.status, status);
        assert!(!app.error);
    }
    #[test]
    fn cursor_and_toolbar_interrupt_survive_input_pressure() {
        let mut app = fake_client();
        let _events = inject(&mut app, true);
        let ctx = Context::default();
        let input = app.job.as_ref().unwrap().tx.clone();
        for _ in 0..128 {
            input.keys(&[b'x'; 1024]).unwrap();
        }
        app.vt.feed(b"\x1b[6n", &input).unwrap();
        app.poll(&ctx);
        assert!(input.snapshot().ends_with(b"\x1b[1;1R"));
        let pos = pos2(934., 35.);
        console_frame(&mut app, &ctx, vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            console_frame(
                &mut app,
                &ctx,
                vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ],
            );
        }
        assert!(input.snapshot().ends_with(b"\x1b[1;1R\x03"));
    }

    #[test]
    fn session_click_cannot_cross_an_exit_or_a_target_change() {
        let mut app = App::from_config(Config::default());
        app.cfg.server = false;
        let ctx = Context::default();
        let frame = |app: &App, down: Option<bool>| {
            let pos = pos2(30., 25.);
            let mut events = vec![Event::PointerMoved(pos)];
            if let Some(pressed) = down {
                events.push(Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                });
            }
            let mut click = false;
            let _ = ctx.run(
                RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    CentralPanel::default().show(ctx, |ui| {
                        click = app.session_button(ui, 200.);
                    });
                },
            );
            click
        };
        app.pending_wireless_start = true;
        frame(&app, None);
        frame(&app, Some(true));
        app.pending_wireless_start = false;
        assert!(!frame(&app, Some(false)));
        frame(&app, None);
        frame(&app, Some(true));
        app.cfg.mac = "11:22:33:44:55:66".into();
        assert!(!frame(&app, Some(false)));
        frame(&app, None);
        frame(&app, Some(true));
        assert!(frame(&app, Some(false)));

        app.cfg.wireless = true;
        app.cfg.server = true;
        app.pending_wireless_start = true;
        frame(&app, None);
        frame(&app, Some(true));
        app.pending_wireless_start = false;
        app.wait_board();
        assert!(frame(&app, Some(false)));
        app.start_stop(&ctx);
        assert!(app.idle());
    }

    #[test]
    fn device_click_keeps_identity_when_scan_reorders_rows() {
        let ctx = Context::default();
        let mut selected = String::from("A");
        let mut pos = Pos2::ZERO;
        let mut frame = |devices: &[&str], down: Option<bool>| {
            let mut events = vec![Event::PointerMoved(pos)];
            if let Some(pressed) = down {
                events.push(Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                });
            }
            let _ = ctx.run(
                RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    CentralPanel::default().show(ctx, |ui| {
                        for (i, id) in devices.iter().enumerate() {
                            let row = device_option(ui, &mut selected, id, format!("Device {id}"));
                            if i == 1 {
                                pos = row.rect.center();
                            }
                        }
                    });
                },
            );
            selected.clone()
        };
        frame(&["A", "B", "C"], None);
        frame(&["A", "B", "C"], Some(true));
        assert_eq!(frame(&["B", "C"], Some(false)), "A");
        frame(&["B", "C"], Some(true));
        assert_eq!(frame(&["B", "C"], Some(false)), "C");
    }

    #[test]
    fn selection_survives_partial_and_single_board_scans() {
        let mut app = App::from_config(Config::default());
        app.cfg.wireless = true;
        let ctx = Context::default();
        let mut a = wireless::tests::test_board();
        let mut b = a.clone();
        a.up = false;
        b.serial = "AABBCCDDEEFF".into();
        let scan = |app: &mut App, boards: Vec<Board>, partial_error: Option<String>| {
            let (tx, rx) = mpsc::channel();
            app.usb_scan = Some(rx);
            tx.send(Ok(wireless::Scan {
                boards,
                partial_error,
                diagnostics: vec![],
            }))
            .unwrap();
            app.poll_usb(&ctx);
        };
        scan(&mut app, vec![b.clone()], Some("timeout".into()));
        assert!(app.cfg.board.is_empty() && app.error);
        scan(&mut app, vec![a.clone(), b.clone()], None);
        app.select_board(a.serial.clone());
        scan(&mut app, vec![b.clone()], Some("busy".into()));
        assert!(app.board().is_none() && app.error);
        let lines = app.log.len();
        scan(&mut app, vec![b.clone()], Some("busy".into()));
        assert_eq!(app.log.len(), lines);
        scan(&mut app, vec![b.clone()], None);
        scan(&mut app, vec![a.clone(), b.clone()], None);
        assert_eq!(app.cfg.board, a.serial);
        assert!(!app.info.ready && app.status.contains("等待另一块"));
        app.select_board(b.serial.clone());
        assert!(app.info.ready && app.status.contains("已就绪"));
        scan(&mut app, vec![b.clone()], Some("other device busy".into()));
        assert!(app.info.ready && !app.usb_scan_failed && !app.error);
        assert_eq!(app.info.local, "USB 已连接");
        scan(&mut app, vec![a, b], None);
        assert!(app.info.ready && app.status.contains("已就绪"));
    }

    #[test]
    fn bluetooth_worker_loss_releases_refresh() {
        let mut app = App::from_config(Config::default());
        app.begin_scan(app.discovery(), mpsc::channel().1);
        app.poll(&Context::default());
        assert!(app.scan.is_none() && app.error && app.status.contains("蓝牙检测线程"));
    }

    #[test]
    fn pending_start_stays_on_selected_board() {
        let mut app = App::from_config(Config::default());
        app.cfg.wireless = true;
        app.cfg.server = true;
        app.cfg.board = "AABBCCDDEEFF".into();
        app.pending_wireless_start = true;
        let (tx, rx) = mpsc::channel();
        app.usb_scan = Some(rx);
        tx.send(Ok(wireless::Scan {
            partial_error: None,
            boards: vec![wireless::tests::test_board()],
            diagnostics: vec![],
        }))
        .unwrap();
        app.poll_usb(&Context::default());
        assert!(app.idle() && app.error);
        assert_eq!(app.cfg.board, "AABBCCDDEEFF");
        assert!(app.status.contains("取消启动"));
    }

    #[test]
    fn pending_start_explains_busy_board_without_retrying() {
        for server in [false, true] {
            let mut app = App::from_config(Config::default());
            let mut board = wireless::tests::test_board();
            app.cfg.wireless = true;
            app.cfg.server = server;
            app.cfg.board = board.serial.clone();
            app.pending_wireless_start = true;
            let ctx = Context::default();
            for (busy, up) in [(true, true), (false, false), (false, true)] {
                board.busy = busy;
                board.up = up;
                let (tx, rx) = mpsc::channel();
                app.usb_scan = Some(rx);
                tx.send(Ok(wireless::Scan {
                    partial_error: None,
                    boards: vec![board.clone()],
                    diagnostics: vec![],
                }))
                .unwrap();
                app.poll_usb(&ctx);
                assert!(app.idle());
                assert_eq!(app.error, busy);
                assert_eq!(app.info.ready, up && !busy);
                if busy {
                    assert!(app.status.contains("正在使用") && app.status.contains("取消启动"));
                    assert_eq!(app.log.iter().filter(|m| m.contains("正在使用")).count(), 1);
                } else if !up {
                    assert!(app.status.contains("等待另一块"));
                } else {
                    assert!(app.status.contains("已就绪"));
                }
            }
        }
    }

    #[test]
    fn unplug_after_offline_client_start_clears_stale_error() {
        let mut app = App::from_config(Config::default());
        let mut board = wireless::tests::test_board();
        board.up = false;
        app.cfg.wireless = true;
        app.cfg.server = false;
        app.cfg.board = board.serial.clone();
        app.pending_wireless_start = true;
        for boards in [vec![board], vec![]] {
            let present = !boards.is_empty();
            let (tx, rx) = mpsc::channel();
            app.usb_scan = Some(rx);
            tx.send(Ok(wireless::Scan {
                partial_error: None,
                boards,
                diagnostics: vec![],
            }))
            .unwrap();
            app.poll_usb(&Context::default());
            assert!(app.idle() && !app.info.ready);
            assert_eq!(app.error, present);
            if !present {
                assert!(app.status.contains("等待原板卡"));
            }
        }
    }

    #[test]
    fn transient_probe_failure_does_not_disarm_server() {
        let mut app = App::from_config(Config::default());
        app.cfg.wireless = true;
        app.cfg.server = true;
        app.cfg.board = "001122334455".into();
        let ctx = Context::default();
        app.wait_board();
        app.supervisor.retry = Some(Instant::now() + Duration::from_secs(60));
        for kind in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::InvalidData,
            io::ErrorKind::PermissionDenied,
        ] {
            let (tx, rx) = mpsc::channel();
            app.usb_scan = Some(rx);
            tx.send(Err(kind.into())).unwrap();
            app.poll_usb(&ctx);
            assert!(app.supervisor.recovering() && app.supervisor.retry.is_some());
        }
        let (tx, rx) = mpsc::channel();
        app.usb_scan = Some(rx);
        tx.send(Ok(wireless::Scan {
            partial_error: None,
            boards: vec![wireless::tests::test_board()],
            diagnostics: vec![],
        }))
        .unwrap();
        app.poll_usb(&ctx);
        assert!(app.info.ready && app.supervisor.recovering());
        app.start_stop(&ctx);
        assert!(app.idle() && app.supervisor.retry.is_none());
    }
    #[test]
    fn scan_failure_cancels_pending_start_and_can_recover() {
        let mut app = App::from_config(Config::default());
        app.cfg.wireless = true;
        app.pending_wireless_start = true;
        let ctx = Context::default();
        let (tx, rx) = mpsc::channel();
        app.usb_scan = Some(rx);
        drop(tx);
        app.poll_usb(&ctx);
        assert!(app.idle() && app.error && app.usb_scan.is_none());
        assert!(app.status.contains("线程已退出") && app.status.contains("已取消启动"));
        let (tx, rx) = mpsc::channel();
        app.usb_scan = Some(rx);
        tx.send(Ok(wireless::Scan {
            partial_error: None,
            boards: vec![],
            diagnostics: vec![],
        }))
        .unwrap();
        app.poll_usb(&ctx);
        assert!(!app.error && app.status.contains("接入"));
    }

    #[test]
    fn background_scan_preserves_cancellation_until_the_cause_changes() {
        let ctx = Context::default();
        for partial in [false, true] {
            let mut app = App::from_config(Config::default());
            app.cfg.wireless = true;
            app.cfg.board = "AABBCCDDEEFF".into();
            app.pending_wireless_start = true;
            let scan = |app: &mut App, cause: &str| {
                let (tx, rx) = mpsc::channel();
                app.usb_scan = Some(rx);
                let result = if partial {
                    Ok(wireless::Scan {
                        partial_error: Some(cause.to_owned()),
                        boards: vec![wireless::tests::test_board()],
                        diagnostics: vec![],
                    })
                } else {
                    Err(io::Error::other(cause.to_owned()))
                };
                tx.send(result).unwrap();
                app.poll_usb(&ctx);
            };
            for _ in 0..3 {
                scan(&mut app, "timeout");
                assert!(app.idle() && app.error && app.status.contains("已取消启动"));
                assert_eq!(app.log.len(), 1);
            }
            scan(&mut app, "busy");
            assert!(app.status.contains("busy") && !app.status.contains("已取消启动"));
            assert_eq!(app.log.len(), 2);
            app.pending_wireless_start = true;
            scan(&mut app, "busy");
            assert!(app.status.contains("已取消启动"));
            app.refresh_mode = Refresh::Manual;
            scan(&mut app, "busy");
            assert!(app.status.contains("busy") && !app.status.contains("已取消启动"));
        }
    }

    #[test]
    fn maintenance_blocks_new_connections_and_discovery_until_done() {
        let mut app = App::from_config(Config::default());
        app.cfg.wireless = true;
        let ctx = Context::default();
        app.confirm_board = Some((wireless::tests::test_board(), Maintenance::Bootloader));
        assert!(!app.idle());
        app.scan_usb(&ctx, true);
        assert!(app.usb_scan.is_none());
        app.confirm_board = None;
        let (tx, rx) = mpsc::channel();
        app.maintaining = Some(rx);
        app.poll_usb(&ctx);
        assert!(!app.idle() && app.usb_scan.is_none());
        tx.send(Err(io::Error::other("已移除"))).unwrap();
        app.poll_usb(&ctx);
        assert!(app.idle() && app.error && app.status.contains("已移除"));
    }

    #[test]
    fn manual_refresh_finishes_when_no_board_has_changed() {
        let mut app = App::from_config(Config::default());
        app.cfg.wireless = true;
        app.info.local = "未检测到板卡".to_owned();
        app.refresh_mode = Refresh::Manual;
        app.note("正在检测 S2 无线板卡", false);
        let (tx, rx) = mpsc::channel();
        app.usb_scan = Some(rx);
        tx.send(Ok(wireless::Scan {
            partial_error: None,
            boards: vec![],
            diagnostics: vec![],
        }))
        .unwrap();
        app.poll_usb(&Context::default());
        assert!(app.usb_scan.is_none() && app.status.contains("接入"));
    }

    #[test]
    fn manual_refresh_waits_for_background_scan_and_keeps_selected_summary() {
        let mut app = App::from_config(Config::default());
        app.cfg.wireless = true;
        let ctx = Context::default();
        let (tx, rx) = mpsc::channel();
        app.usb_scan = Some(rx);
        app.refresh(&ctx);
        assert!(app.refresh_mode == Refresh::Queued);
        app.discover_usb = |manual| {
            assert!(manual);
            let board = wireless::tests::test_board();
            Ok(wireless::Scan {
                partial_error: None,
                diagnostics: vec![
                    (board.serial.clone(), "selected".into()),
                    ("other".into(), "other".into()),
                ],
                boards: vec![board],
            })
        };
        tx.send(Err(io::Error::other("discarded background result")))
            .unwrap();
        app.poll_usb(&ctx);
        assert!(app.refresh_mode == Refresh::Manual && app.usb_scan.is_some());
        let start = Instant::now();
        while app.usb_scan.is_some() {
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::yield_now();
            app.poll_usb(&ctx);
        }
        assert_eq!(app.status, "selected");
        app.cfg.board = "AABBCCDDEEFF".into();
        app.refresh_mode = Refresh::Manual;
        let (tx, rx) = mpsc::channel();
        app.usb_scan = Some(rx);
        tx.send(Ok(wireless::Scan {
            partial_error: None,
            diagnostics: vec![(app.boards[0].serial.clone(), "other".into())],
            boards: app.boards.clone(),
        }))
        .unwrap();
        app.poll_usb(&ctx);
        assert!(app.status.contains(&app.cfg.board));
        assert!(app.log.back().unwrap().contains("other"));
    }

    #[test]
    fn switch_both_ways_and_lock_while_busy() {
        let ctx = Context::default();
        let mut mode = 0u8;
        let mut frame = |x: f32, pressed: Option<bool>, enabled: bool| {
            let pos = pos2(x, 34.);
            let mut events = vec![Event::PointerMoved(pos)];
            if let Some(pressed) = pressed {
                events.push(Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                });
            }
            let _ = ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(930., 650.))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    CentralPanel::default().show(ctx, |ui| {
                        ui.scope_builder(
                            UiBuilder::new()
                                .max_rect(Rect::from_min_max(pos2(285., 14.), pos2(906., 54.)))
                                .layout(Layout::right_to_left(Align::Center)),
                            |ui| {
                                mode = App::medium_selector(ui, mode, enabled);
                            },
                        );
                    });
                },
            );
            mode
        };
        for (x, enabled, expected) in [
            (872., true, 2),
            (804., false, 2),
            (804., true, 1),
            (736., true, 0),
        ] {
            frame(x, None, enabled);
            frame(x, Some(true), enabled);
            assert_eq!(frame(x, Some(false), enabled), expected);
        }
    }
}
