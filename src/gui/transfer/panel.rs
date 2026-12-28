use super::{Command, Session, engine::Progress, picker};
use crate::gui::{BLUE, INK, PALE, SUB, format_bytes, format_rate, styled_button};
use eframe::egui::*;
use std::{path::PathBuf, thread};

const BAD: Color32 = Color32::from_rgb(176, 55, 51);
enum Picker {
    Requested,
    Open(async_channel::Receiver<picker::Selection>),
}
pub(crate) struct Panel {
    session: Option<Session>,
    picker: Option<Picker>,
    enabled: bool,
    notice: String,
}
impl Default for Panel {
    fn default() -> Self {
        Self {
            session: None,
            picker: None,
            enabled: true,
            notice: String::new(),
        }
    }
}
impl Panel {
    pub fn connect(&mut self, port: crate::stop_pipe::Port, server: bool, ctx: &Context) {
        self.close();
        self.session = Some(Session::start(port, server, self.enabled, ctx.clone()));
    }
    pub fn close(&mut self) {
        // Dropping the receiver cancels the OS dialog. A late selection can
        // never reach a different session, even after an immediate reconnect.
        self.picker = None;
        self.session = None;
        self.notice.clear();
    }
    pub fn picking(&self) -> bool {
        self.picker.is_some()
    }
    fn submit(&mut self, command: Command) -> bool {
        if let Some(s) = &self.session
            && s.control.try_send(command).is_err()
        {
            self.notice = "传输通道忙，请稍后重试".into();
            return false;
        }
        self.notice.clear();
        true
    }
    pub fn poll_picker(&mut self, ctx: &Context, frame: &eframe::Frame) {
        self.poll_with(|| picker::open(ctx, frame));
    }
    fn poll_with(
        &mut self,
        open: impl FnOnce() -> std::io::Result<async_channel::Receiver<picker::Selection>>,
    ) {
        let result = match self.picker.as_ref() {
            None => return,
            Some(Picker::Requested) => match open() {
                Ok(rx) => {
                    self.picker = Some(Picker::Open(rx));
                    return;
                }
                Err(e) => Err(e),
            },
            Some(Picker::Open(rx)) => match rx.try_recv() {
                Ok(result) => result,
                Err(async_channel::TryRecvError::Empty) => return,
                Err(async_channel::TryRecvError::Closed) => {
                    Err(std::io::Error::other("系统文件选择器意外退出"))
                }
            },
        };
        self.picker = None;
        match result {
            Ok(paths) if !paths.is_empty() => {
                self.submit(Command::Send(paths));
            }
            Ok(_) => (),
            Err(e) => self.notice = format!("无法选择文件 · {e}"),
        }
    }
    pub fn ui(&mut self, ui: &mut Ui) {
        let snapshot = self
            .session
            .as_ref()
            .map(|s| s.status.lock().unwrap().clone())
            .unwrap_or_default();
        let view = &snapshot.view;
        let ready = view.ready && snapshot.failure.is_none();
        if !ready {
            self.picker = None;
        }
        let available = ready && view.send.id.is_none() && !self.picking();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    available,
                    styled_button("发送文件", false).min_size(vec2(108., 32.)),
                )
                .on_hover_text("可多选，按顺序发送。对端自动保存到程序目录。")
                .on_disabled_hover_text(if self.picking() {
                    "请在系统窗口中选择文件"
                } else if ready {
                    "文件正在发送"
                } else {
                    "连接到对端桌面后可用"
                })
                .clicked()
            {
                self.notice.clear();
                self.picker = Some(Picker::Requested);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let mut enabled = self.enabled;
                if ui
                    .checkbox(&mut enabled, "剪贴板同步")
                    .on_hover_text("双向同步新复制的文字和图片，包含复制的密码。任一端可暂停。")
                    .changed()
                    && self.submit(Command::Enable(enabled))
                {
                    self.enabled = enabled;
                    if !enabled && let Some(s) = &self.session {
                        s.mailbox.enable(false);
                    }
                }
            });
        });
        if let Some(err) = snapshot.failure.as_ref() {
            hint(ui, err, BAD);
        } else if !self.enabled {
            hint(ui, "剪贴板同步已暂停", SUB);
        } else if ready && !view.peer_clip {
            hint(ui, "对端已暂停剪贴板同步", SUB);
        } else if ready && !view.clip_notice.is_empty() {
            hint(ui, &view.clip_notice, BAD);
        } else if ready {
            hint(
                ui,
                if view.clip_busy {
                    "正在同步剪贴板…"
                } else {
                    "双向同步中 · 复制的密码也会同步"
                },
                BLUE,
            );
        } else if self.session.is_some() {
            hint(ui, "等待对端桌面连接…", SUB);
        } else {
            hint(ui, "连接后同步文字和图片，包含复制的密码", SUB);
        }
        if !self.notice.is_empty() {
            hint(ui, &self.notice, BAD);
        }
        if !ready {
            return;
        }
        if let Some(id) = progress(ui, "发", &view.send, view.remaining) {
            self.submit(Command::Cancel(id));
        }
        if view.failures > 0 {
            hint(ui, &format!("本批有 {} 个文件发送失败", view.failures), BAD);
        }
        if let Some(id) = progress(ui, "收", &view.receive, 0) {
            self.submit(Command::Cancel(id));
        }
        if let Some(path) = view.saved.as_ref() {
            ui.horizontal(|ui| {
                if ui.link("打开目录").clicked()
                    && let Some(folder) = path.parent()
                {
                    open_folder(folder.to_owned());
                }
                let text = path.display().to_string();
                ui.add(Label::new(RichText::new(&text).size(12.).color(SUB)).truncate())
                    .on_hover_text(&text);
            });
        }
    }
}
fn hint(ui: &mut Ui, text: &str, color: Color32) {
    ui.add(Label::new(RichText::new(text).size(12.).color(color)).truncate())
        .on_hover_text(text);
}
fn progress(ui: &mut Ui, direction: &str, p: &Progress, remaining: usize) -> Option<u64> {
    if p.name.is_empty() {
        return None;
    }
    let mut cancel = None;
    Frame::new()
        .fill(PALE)
        .corner_radius(6)
        .inner_margin(7)
        .show(ui, |ui| {
            let width = ui.available_width();
            ui.horizontal(|ui| {
                ui.set_width(width);
                ui.label(RichText::new(direction).strong().color(BLUE).size(12.));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some(id) = p.id
                        && ui
                            .small_button("取消")
                            .on_hover_text(if remaining > 0 {
                                "取消本批发送"
                            } else {
                                "取消当前文件"
                            })
                            .clicked()
                    {
                        cancel = Some(id);
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(Label::new(RichText::new(&p.name).size(13.).color(INK)).truncate())
                            .on_hover_text(&p.name);
                    });
                });
            });
            if let (Some(_), Some(since)) = (p.id, p.since) {
                let fraction = p.bytes as f64 / p.total.max(1) as f64;
                let speed = (p.bytes as f64 / since.elapsed().as_secs_f64().max(0.1)) as u64;
                ui.add(
                    ProgressBar::new(fraction as f32)
                        .fill(BLUE)
                        .desired_height(5.),
                );
                let queue = if remaining > 0 {
                    format!(" · 余 {remaining} 个")
                } else {
                    String::new()
                };
                hint(
                    ui,
                    &format!(
                        "{:.0}% · {} · {}{queue}",
                        100. * fraction,
                        format_bytes(p.total),
                        format_rate(speed)
                    ),
                    SUB,
                );
            } else {
                hint(ui, &p.message, if p.failed { BAD } else { SUB });
            }
        });
    cancel
}
fn open_folder(path: PathBuf) {
    thread::spawn(move || {
        let app = if cfg!(windows) {
            "explorer.exe"
        } else {
            "xdg-open"
        };
        let _ = std::process::Command::new(app).arg(path).status();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::transfer::{Mailbox, Snapshot};
    use std::sync::{Arc, Mutex, mpsc};

    fn click(panel: &mut Panel, ctx: &Context, pos: Pos2) {
        for pressed in [None, Some(true), Some(false)] {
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
                        if panel.picking() {
                            ui.disable();
                        }
                        let rect = Rect::from_min_size(pos2(41., 100.), vec2(284., 450.));
                        ui.scope_builder(UiBuilder::new().max_rect(rect), |ui| {
                            ScrollArea::vertical()
                                .auto_shrink([false, false])
                                .show(ui, |ui| panel.ui(ui));
                        });
                    });
                },
            );
        }
    }
    #[test]
    fn picker_requires_active_desktop_and_closes_with_session() {
        let mut panel = Panel::default();
        let ctx = Context::default();
        let send = pos2(80., 115.);
        click(&mut panel, &ctx, send);
        assert!(!panel.picking());
        let (control, commands) = mpsc::sync_channel(16);
        let status = Arc::new(Mutex::new(Snapshot::default()));
        panel.session = Some(Session {
            control,
            status: status.clone(),
            mailbox: Mailbox::default(),
            live: Arc::new(true.into()),
        });
        click(&mut panel, &ctx, send);
        assert!(!panel.picking());
        status.lock().unwrap().view.ready = true;
        click(&mut panel, &ctx, pos2(306., 115.));
        assert!(matches!(commands.try_recv(), Ok(Command::Enable(false))));
        assert!(!panel.enabled);
        click(&mut panel, &ctx, send);
        assert!(panel.picking());
        let (tx, rx) = async_channel::bounded(1);
        panel.poll_with(|| Ok(rx));
        panel.poll_with(|| panic!("重复打开文件选择器"));
        panel.close();
        assert!(tx.is_closed());
        assert!(tx.try_send(Ok(vec!["过期选择.txt".into()])).is_err());
        assert!(!panel.picking() && !panel.enabled);
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn picker_forwards_one_batch_and_ignores_cancel_or_failure() {
        let (control, commands) = mpsc::sync_channel(16);
        let mut panel = Panel {
            session: Some(Session {
                control,
                status: Arc::default(),
                mailbox: Mailbox::default(),
                live: Arc::new(true.into()),
            }),
            ..Default::default()
        };
        let files = vec![PathBuf::from("第一份 #1.png"), PathBuf::from("另一份.txt")];
        for result in [
            Ok(Vec::new()),
            Err(std::io::Error::other("不可用")),
            Ok(files.clone()),
        ] {
            let (tx, rx) = async_channel::bounded(1);
            panel.picker = Some(Picker::Requested);
            panel.poll_with(|| Ok(rx));
            let failed = result.is_err();
            let send = result.as_ref().is_ok_and(|p| !p.is_empty());
            tx.try_send(result).unwrap();
            panel.poll_with(|| unreachable!());
            assert!(!panel.picking());
            assert_eq!(!panel.notice.is_empty(), failed);
            if send {
                assert!(matches!(commands.try_recv(), Ok(Command::Send(batch)) if batch == files));
            }
            assert!(commands.try_recv().is_err());
        }
    }
}
