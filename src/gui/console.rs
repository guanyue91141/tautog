//! One scheduler per PTY. Never archive raw keyboard bytes.
//! Commands in the local draft are distinct from interactive keystrokes.
use super::{
    broker::{Message, Request},
    history::Journal,
    input::Input,
};
use serde_json::json;
use std::collections::VecDeque;

pub fn valid_line(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 4000 && !s.chars().any(char::is_control)
}
enum Job {
    Human(String),
    Agent(Request),
}
impl Job {
    fn valid(&self) -> bool {
        match self {
            Self::Human(_) => true,
            Self::Agent(r) => r.valid(),
        }
    }
    fn text(&self) -> &str {
        match self {
            Self::Human(line) => line,
            Self::Agent(Request {
                message: Message::Run { command, .. },
                ..
            }) => command,
            _ => unreachable!(),
        }
    }
    fn origin(&self) -> &'static str {
        if matches!(self, Self::Human(_)) {
            "人工"
        } else {
            "Agent"
        }
    }
}

#[derive(Default)]
pub struct Console {
    parser: vte::Parser,
    stream: Stream,
    queue: VecDeque<Job>,
    pub notice: String,
    pub shared: bool,
    pub(super) configured: bool,
}
#[derive(Default, PartialEq)]
enum Editor {
    #[default]
    Clean,
    // PS1 alone cannot prove the absence of human typeahead.
    Manual,
    AwaitRelease([u8; 16]),
}
#[derive(Default)]
struct Stream {
    editor: Editor,
    tag: Option<Vec<u8>>,
    ready: bool,
    begun: bool,
    running: Option<Job>,
    output: String,
    overflow: bool,
    text: String,
    journal: Journal,
    continuation: bool,
    concealed: bool,
    masked_width: Option<usize>,
}
impl Console {
    pub fn journal(&mut self) -> &mut Journal {
        &mut self.stream.journal
    }
    pub fn configure(&mut self, token: u128) {
        self.configured = true;
        self.stream.tag = (token != 0).then(|| format!("{token:032x}").into_bytes());
    }
    pub fn supported(&self) -> bool {
        self.stream.tag.is_some()
    }
    pub fn ready(&self) -> bool {
        self.stream.ready && self.stream.editor == Editor::Clean
    }
    pub fn manual(&self) -> bool {
        self.stream.editor != Editor::Clean
    }
    pub fn can_hand_back(&self) -> bool {
        self.stream.editor == Editor::Manual && self.stream.ready
    }
    pub fn hand_back(&mut self, tx: &Input) {
        if self.can_hand_back() {
            let id = format!("{:016x}", rand::random::<u64>());
            match tx.submit(format!("\x18\x1d{id}").as_bytes()) {
                Ok(()) => {
                    self.stream.editor = Editor::AwaitRelease(id.as_bytes().try_into().unwrap());
                    self.notice.clear();
                }
                Err(e) => self.notice = e.message().into(),
            }
        }
    }
    pub fn pending(&self) -> usize {
        self.queue.len()
    }
    pub fn running_agent(&self) -> bool {
        matches!(self.stream.running, Some(Job::Agent(_)))
    }
    #[cfg(test)]
    pub fn feed(&mut self, bytes: &[u8]) {
        self.display(bytes);
    }
    // SGR conceal is not implemented by vt100. Filter before the screen
    // and clipboard; retain the width of concealed cells and all cursor CSI.
    pub fn display(&mut self, mut bytes: &[u8]) -> Vec<u8> {
        let mut screen = Vec::with_capacity(bytes.len());
        while !bytes.is_empty() {
            if self.stream.concealed {
                let b = bytes[0];
                self.stream.masked_width = None;
                self.parser.advance(&mut self.stream, &bytes[..1]);
                if let Some(n) = self.stream.masked_width {
                    screen.extend(std::iter::repeat_n(b' ', n))
                } else if b.is_ascii() {
                    screen.push(b)
                }
                bytes = &bytes[1..];
            } else {
                // Only the final 'm' of SGR can enable concealment.
                let n = bytes
                    .iter()
                    .position(|b| *b == b'm')
                    .map_or(bytes.len(), |p| p + 1);
                self.parser.advance(&mut self.stream, &bytes[..n]);
                screen.extend_from_slice(&bytes[..n]);
                bytes = &bytes[n..];
            }
        }
        self.stream.flush();
        if self.stream.continuation {
            self.cancel_queue();
            self.notice = "命令未完成，请在终端补全或按 Ctrl+C".into();
            self.stream.continuation = false;
        }
        screen
    }
    pub fn human(&mut self, line: &str) -> bool {
        if !valid_line(line) || self.queue.len() >= 16 {
            self.notice = "仅接受 1 至 4000 字节的单行命令，队列最多 16 条".into();
            return false;
        }
        self.queue.push_back(Job::Human(line.to_owned()));
        self.notice.clear();
        true
    }
    pub fn agent(&mut self, r: Request) {
        if !self.shared || !self.supported() || self.queue.len() >= 16 {
            r.reject("当前会话未共享、未就绪或队列已满");
            return;
        }
        self.queue.push_back(Job::Agent(r))
    }
    pub fn revoke(&mut self) {
        self.shared = false;
        self.queue.retain(|item| matches!(item, Job::Human(_)));
        // Keep the running slot occupied until Bash itself signals readiness.
        if let Some(Job::Agent(req)) = &self.stream.running {
            req.live.revoke();
        }
    }
    pub fn cancel_queue(&mut self) {
        for item in self.queue.drain(..) {
            if let Job::Agent(req) = item {
                req.reject("排队命令已取消")
            }
        }
    }
    pub fn interactive(&mut self, interrupt: bool, submitted: bool) {
        // A raw interrupt may be repeated, consumed by an interactive program,
        // or race its exit. It never grants the scheduler the keyboard.
        if interrupt {
            self.cancel_queue();
        }
        if interrupt || submitted {
            self.stream.ready = false;
        }
        self.stream.editor = Editor::Manual;
    }
    pub fn pump(&mut self, tx: &Input) {
        self.queue.retain(Job::valid);
        if !self.ready() {
            return;
        }
        let Some(item) = self.queue.pop_front() else {
            return;
        };
        let mut data = item.text().as_bytes().to_vec();
        data.push(b'\r');
        let sent = match &item {
            Job::Human(_) => tx.submit(&data),
            Job::Agent(r) => match r.live.dispatch(r.deadline, || tx.submit(&data)) {
                Some(result) => result,
                None => return,
            },
        };
        if let Err(err) = sent {
            self.notice = err.message().into();
            if let Job::Agent(req) = item {
                req.reject(&self.notice)
            }
            return;
        }
        let s = &mut self.stream;
        s.journal.record(item.origin(), "命令", item.text());
        s.running = Some(item);
        s.ready = false;
        s.begun = false;
        s.overflow = false;
        s.output.clear();
    }
}
impl Stream {
    fn origin(&self) -> &'static str {
        self.running.as_ref().map_or(
            if self.ready && self.editor == Editor::Clean {
                "系统"
            } else {
                "人工"
            },
            Job::origin,
        )
    }
    fn flush(&mut self) {
        if self.text.is_empty() {
            return;
        }
        self.journal.record(self.origin(), "输出", &self.text);
        if self.begun && matches!(self.running, Some(Job::Agent(_))) {
            if self.output.len() + self.text.len() > 65536 {
                self.overflow = true
            } else if !self.overflow {
                self.output.push_str(&self.text)
            }
        }
        self.text.clear();
    }
    fn finish(&mut self, status: u8) {
        if self.running.is_some() || self.begun {
            self.journal
                .record(self.origin(), "退出码", &status.to_string());
        }
        if let Some(Job::Agent(req)) = self.running.take() {
            if !self.begun {
                req.reject("Shell 未确认命令执行")
            } else if self.overflow {
                req.reject("命令输出超过 64 KiB，请在客户端查看")
            } else {
                req.reply(Ok(json!({"exit_code":status,"output":self.output})))
            }
        }
        self.output.clear();
        self.begun = false;
        self.ready = true;
    }
}
impl vte::Perform for Stream {
    fn print(&mut self, c: char) {
        if self.concealed {
            self.masked_width = Some(unicode_width::UnicodeWidthChar::width(c).unwrap_or(0));
        } else if !c.is_control() {
            self.text.push(c)
        }
    }
    fn execute(&mut self, b: u8) {
        if self.concealed {
            return;
        }
        match b {
            b'\n' | b'\t' => self.text.push(b as char),
            _ => {}
        }
    }
    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        if byte == b'c' && !ignore && intermediates.is_empty() {
            self.concealed = false
        }
    }
    fn csi_dispatch(
        &mut self,
        params: &vte::Params,
        intermediates: &[u8],
        ignore: bool,
        action: char,
    ) {
        if action == 'p' && !ignore && intermediates == b"!" {
            self.concealed = false;
            return;
        }
        if action != 'm' || ignore || !intermediates.is_empty() {
            return;
        }
        let mut codes = params.iter();
        while let Some(part) = codes.next() {
            match part {
                [8] => self.concealed = true,
                [0] | [28] => self.concealed = false,
                [38] | [48] | [58] => {
                    let count = match codes.next() {
                        Some([2]) => 3,
                        Some([5]) => 1,
                        _ => 0,
                    };
                    for _ in 0..count {
                        codes.next();
                    }
                }
                _ => {}
            }
        }
    }
    fn osc_dispatch(&mut self, p: &[&[u8]], _: bool) {
        if p.len() < 3
            || p[0] != b"777"
            || p[1].len() != 32
            || !p[1].iter().all(u8::is_ascii_hexdigit)
        {
            return;
        }
        if self.tag.as_deref() != Some(p[1]) {
            return;
        }
        self.flush();
        match p {
            [_, _, b"ready", status] => {
                if let Some(code) = std::str::from_utf8(status)
                    .ok()
                    .and_then(|x| x.parse::<u8>().ok())
                {
                    self.finish(code)
                }
            }
            [_, _, b"release", id] => {
                if let Editor::AwaitRelease(expected) = self.editor
                    && expected == *id
                    && self.ready
                    && self.running.is_none()
                {
                    self.editor = Editor::Clean;
                }
            }
            [_, _, b"begin"] if self.tag.is_some() => {
                if matches!(self.editor, Editor::AwaitRelease(_)) {
                    self.editor = Editor::Manual;
                }
                self.ready = false;
                self.begun = true;
            }
            [_, _, b"more"] if self.tag.is_some() => {
                self.ready = false;
                self.continuation = true;
                self.begun = false;
                self.overflow = false;
                self.output.clear();
                self.editor = Editor::Manual;
                if let Some(Job::Agent(req)) = self.running.take() {
                    req.reject("Bash 正在等待续行，请人工处理")
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };
    const READY: &[u8] = b"\x1b]777;abcdabcdabcdabcdabcdabcdabcdabcd;ready;0\x07";
    const BEGIN: &[u8] = b"\x1b]777;abcdabcdabcdabcdabcdabcdabcdabcd;begin\x07";
    fn request(command: &str) -> (Request, mpsc::Receiver<super::super::broker::Response>) {
        let (answer, rx) = mpsc::sync_channel(1);
        (
            Request {
                message: Message::Run {
                    command: command.into(),
                    deadline_ms: 1,
                },
                answer,
                live: super::super::broker::Lease::new(),
                deadline: Instant::now() + Duration::from_secs(5),
            },
            rx,
        )
    }
    #[test]
    fn conceal_preserves_columns_and_excludes_clipboard() {
        let mut c = Console::default();
        let mut vt = super::super::terminal::parser();
        for b in "A\x1b[8msecret中\x1b[28mB".as_bytes() {
            vt.process(&c.display(&[*b]))
        }
        assert_eq!(vt.screen().contents(), "A        B");
    }
    #[test]
    fn markers_require_matching_worker_and_reset_conceal() {
        let mut c = Console::default();
        c.feed(READY);
        assert!(!c.ready());
        c.configure(21);
        c.feed(READY);
        assert!(!c.ready());
        c.feed(b"\x1b[8m");
        assert!(c.stream.concealed);
        c.feed(b"\x1b[m");
        assert!(!c.stream.concealed);
        assert!(
            c.display(b"\x1b[8msecret\x1b[!pvisible")
                .ends_with(b"visible")
        );
        assert!(!c.stream.concealed);
        c.feed(b"\x1b[8m\x1bc");
        assert!(!c.stream.concealed);
    }
    #[test]
    fn ordered_and_bounded() {
        let tx = Input::default();
        let mut c = tx.1.lock().unwrap();
        c.configure(0xabcdabcdabcdabcdabcdabcdabcdabcd);
        c.shared = true;
        let (r, rx) = request("pwd");
        c.human("cd /tmp");
        for b in READY {
            c.feed(&[*b])
        }
        c.agent(r);
        c.pump(&tx);
        c.pump(&tx);
        assert_eq!(tx.snapshot(), b"cd /tmp\r");
        c.feed(BEGIN);
        c.feed(READY);
        c.pump(&tx);
        assert_eq!(tx.snapshot(), b"cd /tmp\rpwd\r");
        c.feed(b"pwd\r\n");
        c.feed(BEGIN);
        c.feed(b"\x1b[8mhidden\x1b[28m\x1b[31m/tmp\x1b[0m\r\n");
        c.feed(READY);
        assert_eq!(
            rx.recv().unwrap().unwrap(),
            json!({"exit_code":0,"output":"/tmp\n"})
        );
        for n in [65536, 65537] {
            let (r, rx) = request("large");
            c.agent(r);
            c.pump(&tx);
            c.feed(BEGIN);
            c.feed(&vec![b'x'; n]);
            c.feed(READY);
            assert_eq!(rx.recv().unwrap().is_ok(), n == 65536);
        }
    }
    #[test]
    fn queued_revocation_and_half_line() {
        let tx = Input::default();
        tx.1.lock()
            .unwrap()
            .configure(0xabcdabcdabcdabcdabcdabcdabcdabcd);
        tx.1.lock().unwrap().feed(READY);
        tx.keys(b"draft").unwrap();
        let mut c = tx.1.lock().unwrap();
        assert!(!c.ready());
        c.configure(0xabcdabcdabcdabcdabcdabcdabcdabcd);
        c.shared = true;
        let (r, _rx) = request("true");
        let live = r.live.clone();
        c.agent(r);
        c.pump(&tx);
        assert_eq!(c.pending(), 1);
        live.revoke();
        c.feed(READY);
        c.pump(&tx);
        assert_eq!(tx.snapshot(), b"draft");
        assert!(c.manual());
        assert_eq!(c.pending(), 0);
    }
    #[test]
    fn no_synthetic_input_between_prompt_and_next_command() {
        let tx = Input::default();
        let mut c = tx.1.lock().unwrap();
        c.configure(0xabcdabcdabcdabcdabcdabcdabcdabcd);
        c.shared = true;
        c.feed(READY);
        c.human("sleep 1");
        c.pump(&tx);
        c.feed(BEGIN);
        let (r, _resp) = request("pwd");
        c.agent(r);
        drop(c);
        tx.keys(b"read -rs v\r").unwrap();
        let baseline = tx.snapshot();
        let mut c = tx.1.lock().unwrap();
        for data in [READY, BEGIN, READY] {
            c.feed(data);
            c.pump(&tx);
            assert_eq!(tx.snapshot(), baseline);
        }
        assert_eq!(c.pending(), 1);
        c.hand_back(&tx);
        c.feed(READY);
        c.pump(&tx);
        assert!(!c.can_hand_back());
        assert_eq!(c.pending(), 1);
        c.feed(&release(&tx));
        c.pump(&tx);
        assert!(tx.snapshot().ends_with(b"pwd\r"));
    }
    fn release(tx: &Input) -> Vec<u8> {
        let wire = tx.snapshot();
        let binding = &wire[wire.len() - 18..];
        assert_eq!(&binding[..2], b"\x18\x1d");
        format!(
            "\x1b]777;abcdabcdabcdabcdabcdabcdabcdabcd;release;{}\x07",
            std::str::from_utf8(&binding[2..]).unwrap()
        )
        .into_bytes()
    }
    const INTERRUPTED: &[u8] = b"\x1b]777;abcdabcdabcdabcdabcdabcdabcdabcd;ready;130\x07";
    #[test]
    fn handoff_is_single_flight_at_prompt_only() {
        let tx = Input::default();
        let mut c = tx.1.lock().unwrap();
        c.configure(0xabcdabcdabcdabcdabcdabcdabcdabcd);
        c.feed(READY);
        c.human("sleep 1");
        c.pump(&tx);
        c.feed(BEGIN);
        drop(c);
        tx.keys(b"draft").unwrap();
        let mut c = tx.1.lock().unwrap();
        c.shared = true;
        let (r, reply) = request("pwd");
        c.agent(r);
        c.hand_back(&tx);
        assert_eq!(tx.snapshot(), b"sleep 1\rdraft");
        c.feed(INTERRUPTED);
        assert_eq!(c.stream.origin(), "人工");
        c.feed(b"draft");
        c.hand_back(&tx);
        let sent = tx.snapshot();
        for b in &release(&tx) {
            c.hand_back(&tx);
            c.feed(&[*b]);
            c.pump(&tx);
        }
        assert_eq!(tx.snapshot(), [sent.as_slice(), b"pwd\r"].concat());
        c.feed(BEGIN);
        c.feed(b"/home");
        c.feed(READY);
        assert_eq!(reply.try_recv().unwrap().unwrap()["output"], "/home");
        assert_eq!(c.stream.origin(), "系统");
    }
    #[test]
    fn raw_interrupts_cancel_handoff_and_never_release_queued_commands() {
        let tx = Input::default();
        let mut c = tx.1.lock().unwrap();
        c.configure(0xabcdabcdabcdabcdabcdabcdabcdabcd);
        c.feed(READY);
        drop(c);
        tx.keys(b"half").unwrap();
        let mut c = tx.1.lock().unwrap();
        c.human("discard");
        c.hand_back(&tx);
        let stale = release(&tx);
        drop(c);
        tx.keys(&[3]).unwrap();
        tx.keys(&[3]).unwrap();
        let mut c = tx.1.lock().unwrap();
        assert_eq!(c.pending(), 0);
        assert!(!c.can_hand_back());
        c.human("next");
        c.feed(INTERRUPTED);
        c.hand_back(&tx);
        let sent = tx.snapshot();
        for old in [INTERRUPTED, stale.as_slice(), READY] {
            c.feed(old);
            c.pump(&tx);
            assert!(!c.ready());
            assert_eq!(tx.snapshot(), sent);
        }
        c.feed(&release(&tx));
        c.pump(&tx);
        assert_eq!(tx.snapshot(), [sent.as_slice(), b"next\r"].concat());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn real_bash_shared_directory_and_status() {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};
        use std::io::Read;
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 90,
                ..Default::default()
            })
            .unwrap();
        let mut cmd = CommandBuilder::new("/bin/bash");
        crate::transport::bash_prompts(&mut cmd, 0xabcdabcdabcdabcdabcdabcdabcdabcd);
        cmd.arg("-i");
        cmd.env("TERM", "xterm-256color");
        cmd.env("HISTFILE", "/dev/null");
        let mut child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);
        let mut read = pair.master.try_clone_reader().unwrap();
        let write = pair.master.take_writer().unwrap();
        let tx = Input::default();
        let out = tx.clone();
        std::thread::spawn(move || out.forward(write));
        let (data, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0; 512];
            while let Ok(n @ 1..) = read.read(&mut buf) {
                if data.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut c = tx.1.lock().unwrap();
        c.configure(0xabcdabcdabcdabcdabcdabcdabcdabcd);
        c.shared = true;
        let run = |c: &mut Console| {
            c.pump(&tx);
            while !c.ready() {
                let bytes = rx.recv_timeout(Duration::from_secs(4)).unwrap();
                c.feed(&bytes)
            }
        };
        run(&mut c);
        assert!(c.human("cd /tmp && export SHARED_TEST=123"));
        run(&mut c);
        let (r, ans) = request("printf '中文 %s %s' \"$PWD\" \"$SHARED_TEST\"; (exit 7)");
        c.agent(r);
        run(&mut c);
        assert_eq!(
            ans.recv().unwrap().unwrap(),
            json!({"exit_code":7,"output":"中文 /tmp 123"})
        );
        // Type ahead while a human command is executing. A pending Agent
        // request must not get appended to an unfinished Readline buffer.
        assert!(c.human("sleep 0.2"));
        c.pump(&tx);
        while !c.stream.begun {
            c.feed(&rx.recv_timeout(Duration::from_secs(4)).unwrap())
        }
        let (r, ans) = request("printf ok");
        c.agent(r);
        drop(c);
        tx.keys(b"echo ").unwrap();
        let mut c = tx.1.lock().unwrap();
        while !c.stream.ready {
            c.feed(&rx.recv_timeout(Duration::from_secs(4)).unwrap());
            c.pump(&tx)
        }
        assert_eq!(c.pending(), 1);
        assert!(!c.ready());
        drop(c);
        tx.keys(b"manual\r").unwrap();
        let mut c = tx.1.lock().unwrap();
        while !c.stream.ready {
            c.feed(&rx.recv_timeout(Duration::from_secs(4)).unwrap());
            c.pump(&tx)
        }
        assert_eq!(c.pending(), 1);
        drop(c);
        tx.keys(b"false && ").unwrap();
        let mut c = tx.1.lock().unwrap();
        c.hand_back(&tx);
        loop {
            c.feed(&rx.recv_timeout(Duration::from_secs(4)).unwrap());
            c.pump(&tx);
            if let Ok(answer) = ans.try_recv() {
                assert_eq!(answer.unwrap(), json!({"exit_code":0,"output":"ok"}));
                break;
            }
        }
        // The password stand-in is sent only after Bash has disabled echo.
        assert!(c.human("read -rs -p 'PRIVATE> ' secret; unset secret"));
        c.pump(&tx);
        let mut raw = Vec::new();
        loop {
            let bytes = rx.recv_timeout(Duration::from_secs(4)).unwrap();
            raw.extend_from_slice(&bytes);
            c.feed(&bytes);
            if raw.windows(6).any(|w| w == b";begin")
                && String::from_utf8_lossy(&raw)
                    .rsplit(";begin")
                    .next()
                    .unwrap()
                    .contains("PRIVATE> ")
            {
                break;
            }
        }
        drop(c);
        tx.keys(b"hidden-example\r").unwrap();
        let mut c = tx.1.lock().unwrap();
        raw.clear();
        while !c.stream.ready {
            let bytes = rx.recv_timeout(Duration::from_secs(4)).unwrap();
            raw.extend_from_slice(&bytes);
            c.feed(&bytes);
            c.pump(&tx);
        }
        assert!(!String::from_utf8_lossy(&raw).contains("hidden-example"));
        tx.close();
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
