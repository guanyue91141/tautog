//! Only the foreground desktop can grant a lease on a specific live PTY.
use super::*;
use broker::Lease;
use broker::{AgentId, Message, Request};
use std::collections::HashSet;
use std::sync::Arc;

struct Approval {
    dialog: Id,
    req: Request,
    id: u64,
    target: String,
    medium: u8,
    existing: bool,
    approved: bool,
}
// A lease ends with one IPC socket. Consent ends with its PTY or revocation.
struct Grants {
    id: u64,
    medium: u8,
    target: String,
    agents: HashSet<AgentId>,
}
#[derive(Default)]
pub(super) struct Sharing {
    grants: Option<Grants>,
    prompt: Option<Approval>,
    live: Option<(u64, Arc<Lease>)>,
    pub(super) draft: String,
    pub(super) supplied_pin: bool,
    browser: history::Browser,
    issue: String,
    broker: Option<broker::Broker>,
}
impl App {
    pub(super) fn listen(&mut self, ctx: &Context) {
        match broker::Broker::listen(ctx.clone()) {
            Ok(host) => self.sharing.broker = Some(host),
            Err(e) => self.sharing.issue = format!("MCP 不可用 · {e}"),
        }
    }
    pub(super) fn blocked(&self) -> bool {
        self.sharing.browser.open || self.sharing.prompt.as_ref().is_some_and(|a| !a.approved)
    }
    fn detach(&mut self) {
        if let Some((id, live)) = self.sharing.live.take() {
            live.revoke();
            if let Some(job) = &self.job
                && job.id == id
            {
                let mut c = job.tx.1.lock().unwrap();
                c.revoke();
                c.journal().record("系统", "共享", "Agent 已离开");
            }
        }
    }
    fn grants_current(&self, grants: &Grants) -> bool {
        self.active
            && !self.cfg.server
            && self.job.as_ref().is_some_and(|job| job.id == grants.id)
            && self.supervisor.id == grants.id
            && self.supervisor.phase != Phase::Closing
            && self.medium() == grants.medium
            && self.selected_target() == grants.target
    }
    fn revoke_sharing(&mut self) {
        self.sharing.grants = None;
        if let Some(a) = self.sharing.prompt.take() {
            a.req.reject("共享授权已撤销");
        }
        self.detach();
    }
    fn receive(&mut self, req: Request, ctx: &Context) {
        if !req.valid() {
            return;
        }
        if let Message::Join { pin, .. } = &req.message
            && !pin.is_empty()
            && (self.job.is_some() || self.medium() != 0)
        {
            req.reject("仅新建蓝牙连接可传配对码，请省略 pin");
            return;
        }
        if matches!(req.message, Message::Join { .. })
            && self.uses_public_client()
            && self.job.is_none()
            && !self.public_client_ready()
        {
            req.reject("请先在公网客户端导入私钥、刷新并选择已授权主机");
            return;
        }
        match req.message {
            Message::Join { agent, .. }
                if !self.cfg.server
                    && self.sharing.live.is_none()
                    && self.sharing.prompt.is_none()
                    && (self.idle() || self.job.is_some()) =>
            {
                let approved = self
                    .sharing
                    .grants
                    .as_ref()
                    .is_some_and(|g| self.grants_current(g) && g.agents.contains(&agent));
                self.sharing.prompt = Some(Approval {
                    dialog: Id::new(("agent-approval", rand::random::<u128>())),
                    req,
                    id: self.supervisor.id,
                    target: self.selected_target().into(),
                    medium: self.medium(),
                    existing: self.job.is_some(),
                    approved,
                });
                if !approved {
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                }
                ctx.request_repaint();
            }
            Message::Run { .. }
                if self.active
                    && self.sharing.live.as_ref().is_some_and(|(id, live)| {
                        self.job.as_ref().is_some_and(|job| job.id == *id)
                            && Arc::ptr_eq(live, &req.live)
                    }) =>
            {
                self.job.as_ref().unwrap().tx.1.lock().unwrap().agent(req)
            }
            _ => req.reject("请先在客户端模式下授权共享当前会话"),
        }
    }
    fn advance(&mut self, ctx: &Context, mut a: Approval) {
        if !a.req.valid() {
            return;
        }
        if !a.approved && a.target.is_empty() {
            a.target = self.selected_target().into()
        }
        if self.cfg.server
            || self.medium() != a.medium
            || a.id != self.supervisor.id
            || a.target != self.selected_target()
            || self.job.is_some() != a.existing
            || self.supervisor.phase == Phase::Closing
        {
            a.req.reject("设备或会话已改变，请重新申请");
            return;
        }
        if a.approved {
            if !a.existing {
                if a.medium == 1 && self.usb_scan.is_some() {
                    self.sharing.prompt = Some(a);
                    return;
                }
                if !self.idle()
                    || a.target.is_empty()
                    || (a.medium == 1 && !self.info.ready)
                    || (a.medium == 2 && !self.public_client_ready())
                {
                    a.req.reject("所选设备未就绪");
                    return;
                }
                let Message::Join { pin, .. } = &a.req.message else {
                    unreachable!()
                };
                self.launch_with_pin(ctx, (!pin.is_empty() && a.medium == 0).then_some(pin));
                if self.job.is_none() {
                    a.req.reject(&self.status);
                    return;
                }
                a.id = self.supervisor.id;
                a.existing = true;
            }
            if self.active
                && let Some(job) = &self.job
            {
                let mut c = job.tx.1.lock().unwrap();
                if c.configured && !c.supported() {
                    a.req.reject("Agent 共享需要 Linux Bash 服务端");
                    return;
                }

                if c.ready() && job.id == a.id && a.req.valid() {
                    let Message::Join { agent, .. } = a.req.message else {
                        unreachable!()
                    };
                    let grants = self.sharing.grants.get_or_insert_with(|| Grants {
                        id: job.id,
                        medium: a.medium,
                        target: a.target.clone(),
                        agents: HashSet::new(),
                    });
                    grants.agents.insert(agent);
                    c.shared = true;
                    c.journal().record("系统", "共享", "Agent 已加入");
                    self.sharing.live = Some((job.id, a.req.live.clone()));
                    a.req.reply(Ok(serde_json::json!({"connected":true})));
                    return;
                }
            }
        }
        self.sharing.prompt = Some(a);
    }
    pub(super) fn poll_share(&mut self, ctx: &Context) {
        if self
            .sharing
            .grants
            .as_ref()
            .is_some_and(|g| !self.grants_current(g))
        {
            self.revoke_sharing();
        }
        if self.sharing.live.as_ref().is_some_and(|(id, v)| {
            !v.valid() || !self.active || self.job.as_ref().is_none_or(|job| job.id != *id)
        }) {
            self.detach()
        }
        if let Some(a) = self.sharing.prompt.take() {
            self.advance(ctx, a)
        }
        if let Some(b) = &self.sharing.broker
            && let Ok(req) = b.inbox.try_recv()
        {
            self.receive(req, ctx)
        }
        if self.active
            && !self.cfg.server
            && let Some(job) = &self.job
        {
            job.tx.1.lock().unwrap().pump(&job.tx);
        }
    }
    pub(super) fn share_windows(&mut self, ctx: &Context) {
        self.sharing.browser.draw(ctx);
        let Some(a) = &mut self.sharing.prompt else {
            return;
        };
        if a.approved {
            return;
        }
        if self.settings.is_some() || self.sharing.browser.open {
            Window::new("Agent 等待授权")
                .anchor(Align2::CENTER_TOP, vec2(0., 8.))
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.label("请先关闭历史或设置窗口，再处理授权。");
                });
            return;
        }
        let mut deny = false;
        Window::new("允许本机 Agent 使用此终端？").id(a.dialog)
            .anchor(Align2::CENTER_CENTER,Vec2::ZERO).collapsible(false).resizable(false)
            .show(ctx,|ui|{
                ui.set_max_width(410.);
                ui.label(format!("{} · {}",match a.medium {2=>"公网",1=>"S2",_=>"蓝牙"},a.target));
                ui.label(if a.existing{"加入当前会话"}else{"连接所选设备并共享会话"});
                ui.label("Agent 可用远端账户执行命令并读取命令期间的输出。双方共用 Bash、工作目录及环境。同一 Agent 在本会话内再次加入时自动同意，断开终端或撤销后失效。");
                ui.horizontal(|ui|{
                    deny=ui.button("拒绝").clicked();
                    if ui.add_enabled(!a.target.is_empty(),Button::new("允许本会话共享")).clicked(){a.approved=true;}
                });
            });
        if deny {
            self.sharing
                .prompt
                .take()
                .unwrap()
                .req
                .reject("桌面用户拒绝共享");
        }
    }
    pub(super) fn share_bar(&mut self, ui: &mut Ui, inner: &mut Rect) {
        let server = self.cfg.server;
        let input = self.job.as_ref().map(|j| j.tx.clone());
        let mut guard = input.as_ref().map(|i| i.1.lock().unwrap());
        let draft = !server && self.active && guard.as_ref().is_some_and(|c| c.supported());
        let mut area = *inner;
        area.min.y = area.max.y - if draft { 68. } else { 30. };
        inner.max.y = area.min.y - 5.;
        let mut remove = false;
        let s = &mut self.sharing;
        ui.scope_builder(UiBuilder::new().max_rect(area), |ui| {
            *ui.visuals_mut() = Visuals::dark();
            ui.horizontal(|ui| {
                if ui.button("历史").clicked() {
                    s.browser.show()
                }
                if let Some(c) = guard.as_mut() {
                    let j = c.journal();
                    if let Some(warning) = j.warning.lock().unwrap().clone() {
                        ui.colored_label(Color32::LIGHT_RED, "清理失败")
                            .on_hover_text(warning);
                    }
                    if let Some(error) = j.error() {
                        ui.colored_label(Color32::LIGHT_RED, "记录失败")
                            .on_hover_text(error);
                    } else if ui
                        .button(if j.paused {
                            "恢复记录"
                        } else {
                            "暂停记录"
                        })
                        .on_hover_text(if server {
                            "记录连接和系统诊断，暂停期间不补录"
                        } else {
                            "记录可见命令、屏幕文本及系统诊断，暂停期间不补录"
                        })
                        .clicked()
                    {
                        j.toggle()
                    }
                }
                if server {
                    ui.label("服务端仅记录系统事件");
                    return;
                }
                if let Some(grants) = &s.grants {
                    remove = ui
                        .button(format!("撤销授权 ({})", grants.agents.len()))
                        .on_hover_text("移除当前 Agent 并清除本会话全部 Agent 授权")
                        .clicked();
                }
                if s.live.is_some() {
                    ui.label("Agent 已加入");
                } else if s.prompt.as_ref().is_some_and(|a| a.approved) {
                    if ui.button("等待 Bash · 取消").clicked() {
                        s.prompt.take().unwrap().req.reject("已取消等待")
                    }
                } else if !s.issue.is_empty() {
                    ui.colored_label(Color32::LIGHT_RED, "MCP 异常")
                        .on_hover_text(&s.issue);
                } else {
                    ui.label("Agent 未连接");
                }
                if let Some(c) = guard.as_mut() {
                    if draft
                        && c.manual()
                        && ui
                            .add_enabled(c.can_hand_back(), Button::new("清行并交还"))
                            .on_hover_text("清除当前半行，等待 Bash 确认后继续排队命令")
                            .on_disabled_hover_text(
                                "等待 Bash 提示符或清行确认，未响应可按 Ctrl+C 取消",
                            )
                            .clicked()
                    {
                        self.vt.clear_selection();
                        c.hand_back(input.as_ref().unwrap());
                    }
                    if c.pending() > 0 && ui.button(format!("取消排队 ({})", c.pending())).clicked()
                    {
                        c.cancel_queue()
                    }
                    let hint = if c.running_agent() {
                        if c.shared {
                            "Agent 执行中"
                        } else {
                            "已退出共享 · 等待前台结束"
                        }
                    } else {
                        &c.notice
                    };
                    ui.add(Label::new(hint).truncate()).on_hover_text(hint);
                }
            });
            if draft && let Some(c) = guard.as_mut() {
                ui.horizontal(|ui| {
                    let edit = ui.add_sized(
                        [ui.available_width() - 70., 30.],
                        TextEdit::singleline(&mut s.draft)
                            .text_color(INK)
                            .background_color(WHITE)
                            .hint_text("人工命令 · Enter 提交，交互输入请点终端"),
                    );
                    if ui.button(if c.ready() { "提交" } else { "排队" }).clicked()
                        || (edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)))
                    {
                        if c.human(&s.draft) {
                            self.vt.clear_selection();
                            s.draft.clear();
                            ui.ctx().request_repaint()
                        }
                        edit.request_focus();
                    }
                });
            }
        });
        drop(guard);
        if remove {
            self.revoke_sharing()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn join() -> (Request, mpsc::Receiver<broker::Response>) {
        let (answer, rx) = mpsc::sync_channel(1);
        (
            Request {
                message: Message::Join {
                    pin: String::new(),
                    agent: [1; 32],
                },
                live: Lease::new(),
                answer,
                deadline: Instant::now() + Duration::from_secs(5),
            },
            rx,
        )
    }
    #[test]
    fn public_approval_uses_host_and_medium_without_a_board() {
        let ctx = Context::default();
        let mut app = App::from_config(Config::default());
        app.cfg.server = false;
        app.cfg.wireless = true;
        app.public_cfg.active = true;
        app.public_cfg.set_key(&"03".repeat(32)).unwrap();
        let (missing, response) = join();
        app.receive(missing, &ctx);
        assert!(response.recv().unwrap().is_err() && !app.blocked());
        app.host_name = "lab".into();
        assert!(app.cfg.board.is_empty() && !app.info.ready && app.public_client_ready());
        let (req, rx) = join();
        app.receive(req, &ctx);
        let prompt = app.sharing.prompt.as_mut().unwrap();
        assert_eq!(prompt.medium, 2);
        assert_eq!(prompt.target, "lab");
        prompt.approved = true;
        app.host_name = "other".into();
        app.poll_share(&ctx);
        assert!(rx.recv().unwrap().is_err());
        assert!(app.job.is_none());

        let (job, _) = Session::finished_worker(app.supervisor.start(false), false);
        job.tx
            .1
            .lock()
            .unwrap()
            .configure(0xabcdabcdabcdabcdabcdabcdabcdabcd);
        job.tx
            .1
            .lock()
            .unwrap()
            .feed(b"\x1b]777;abcdabcdabcdabcdabcdabcdabcdabcd;ready;0\x07");
        app.job = Some(job);
        app.active = true;
        let (req, rx) = join();
        app.receive(req, &ctx);
        app.sharing.prompt.as_mut().unwrap().approved = true;
        app.poll_share(&ctx);
        assert!(rx.recv().unwrap().is_ok());
        app.cfg.board = "other".into();
        assert!(app.grants_current(app.sharing.grants.as_ref().unwrap()));
        app.public_cfg.active = false;
        app.poll_share(&ctx);
        assert!(app.sharing.grants.is_none() && app.sharing.live.is_none());
    }

    #[test]
    fn reject_pin_on_already_connected_client() {
        let mut app = App::from_config(Config::default());
        app.cfg.server = false;
        app.job = Some(Session::finished_worker(app.supervisor.start(false), false).0);
        let (mut req, rx) = join();
        req.message = Message::Join {
            pin: "012345".into(),
            agent: [1; 32],
        };
        app.receive(req, &Context::default());
        assert!(rx.recv().unwrap().is_err());
        assert!(app.sharing.prompt.is_none());
    }
    #[test]
    fn explicit_approval_pins_session_and_preserves_draft() {
        let ctx = Context::default();
        let mut app = App::from_config(Config::default());
        app.cfg.mac = "01:23:45:67:89:AB".into();
        app.cfg.server = false;
        app.active = true;
        let (job, _) = Session::finished_worker(app.supervisor.start(false), false);
        let tx = job.tx.clone();
        tx.1.lock()
            .unwrap()
            .configure(0xabcdabcdabcdabcdabcdabcdabcdabcd);
        tx.1.lock()
            .unwrap()
            .feed(b"\x1b]777;abcdabcdabcdabcdabcdabcdabcdabcd;ready;0\x07");
        app.job = Some(job);
        app.sharing.draft = "half".into();
        let (req, rx) = join();
        app.receive(req, &ctx);
        app.poll_share(&ctx);
        assert!(app.sharing.live.is_none() && rx.try_recv().is_err());
        let first = app.sharing.prompt.as_ref().unwrap().dialog;
        app.sharing.prompt.as_ref().unwrap().req.live.revoke();
        app.poll_share(&ctx);
        assert!(rx.recv().is_err());
        let (req, rx) = join();
        app.receive(req, &ctx);
        assert_ne!(first, app.sharing.prompt.as_ref().unwrap().dialog);
        app.sharing.prompt.as_mut().unwrap().approved = true;
        app.poll_share(&ctx);
        assert!(rx.recv().unwrap().is_ok());
        tx.keys(b"more").unwrap();
        assert!(tx.snapshot().is_empty());
        app.detach();
        assert!(app.active && app.job.is_some());
        assert_eq!(app.sharing.draft, "half");
        // An unrelated adapter still has to ask, even for the same device.
        let (mut req, other) = join();
        req.message = Message::Join {
            pin: String::new(),
            agent: [2; 32],
        };
        app.receive(req, &ctx);
        app.poll_share(&ctx);
        assert!(app.blocked() && other.try_recv().is_err());
        app.sharing.prompt.take().unwrap().req.reject("拒绝");
        let (req, rx) = join();
        app.receive(req, &ctx);
        assert!(!app.blocked());
        app.poll_share(&ctx);
        assert!(rx.try_recv().unwrap().is_ok());
        app.sharing.live.as_ref().unwrap().1.revoke();
        app.poll_share(&ctx);
        assert!(app.sharing.live.is_none());
        app.revoke_sharing();
        let (req, _) = join();
        app.receive(req, &ctx);
        assert!(app.blocked());
        app.sharing.prompt.as_mut().unwrap().approved = true;
        app.poll_share(&ctx);
        app.cfg.mac = "00:11:22:33:44:55".into();
        app.poll_share(&ctx);
        assert!(app.sharing.grants.is_none() && app.sharing.live.is_none());
        let (req, rx) = join();
        app.receive(req, &ctx);
        app.sharing.prompt.as_mut().unwrap().approved = true;
        app.supervisor.start(false);
        app.poll_share(&ctx);
        assert!(rx.recv().unwrap().is_err());
    }
}
