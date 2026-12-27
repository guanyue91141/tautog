use super::input::{Input, InputError};
use eframe::egui::{self, *};
use std::sync::{Arc, Mutex};
use vt100::{Color, Parser};
pub const BG: Color32 = Color32::from_rgb(16, 25, 40);
const FG: Color32 = Color32::from_rgb(222, 232, 247);
const PALETTE: [u32; 16] = [
    0x232d42, 0xf47981, 0x7bdfb7, 0xf7d58c, 0x79a9ff, 0xd09cf5, 0x67d5eb, 0xdce5f6, 0x8191ab,
    0xff969c, 0x96efbf, 0xffe9a6, 0x99c4ff, 0xe4baff, 0x8ae9ff, 0xffffff,
];
fn color(c: Color, default: Color32) -> Color32 {
    match c {
        Color::Default => default,
        Color::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
        Color::Idx(i @ 0..=15) => {
            let [_, r, g, b] = PALETTE[i as usize].to_be_bytes();
            Color32::from_rgb(r, g, b)
        }
        Color::Idx(i @ 16..=231) => {
            let i = i - 16;
            let f = |n: u8| if n == 0 { 0 } else { 55 + 40 * n };
            Color32::from_rgb(f(i / 36), f(i / 6 % 6), f(i % 6))
        }
        Color::Idx(i) => Color32::from_gray(8 + (i - 232) * 10),
    }
}

fn encode(event: &Event, app: bool, bracket: bool) -> Option<Vec<u8>> {
    let b = match event {
        Event::Text(s) | Event::Ime(ImeEvent::Commit(s)) => return Some(s.as_bytes().to_vec()),
        Event::Paste(s) => {
            let s = s.replace("\r\n", "\n").replace('\n', "\r");
            return Some(if bracket {
                format!("\x1b[200~{}\x1b[201~", s.replace('\x1b', "")).into_bytes()
            } else {
                s.into_bytes()
            });
        }
        Event::Key {
            key,
            pressed: true,
            modifiers: m,
            ..
        } => {
            // AltGr can appear as Ctrl+Alt. Modified letters must not
            // become plain control bytes when no clipboard action matched.
            if m.ctrl
                && !m.alt
                && !m.shift
                && let [b'A'..=b'Z'] = key.name().as_bytes()
            {
                return Some(vec![key.name().as_bytes()[0] - 64]);
            }
            match key {
                Key::Enter => "\r",
                Key::Backspace => "\x7f",
                Key::Tab if m.shift => "\x1b[Z",
                Key::Tab => "\t",
                Key::Escape => "\x1b",
                Key::Delete => "\x1b[3~",
                Key::Home => "\x1b[H",
                Key::End => "\x1b[F",
                Key::PageUp => "\x1b[5~",
                Key::PageDown => "\x1b[6~",
                Key::Insert => "\x1b[2~",
                Key::ArrowUp if app => "\x1bOA",
                Key::ArrowDown if app => "\x1bOB",
                Key::ArrowRight if app => "\x1bOC",
                Key::ArrowLeft if app => "\x1bOD",
                Key::ArrowUp => "\x1b[A",
                Key::ArrowDown => "\x1b[B",
                Key::ArrowRight => "\x1b[C",
                Key::ArrowLeft => "\x1b[D",
                Key::F1 => "\x1bOP",
                Key::F2 => "\x1bOQ",
                Key::F3 => "\x1bOR",
                Key::F4 => "\x1bOS",
                Key::F5 => "\x1b[15~",
                Key::F6 => "\x1b[17~",
                Key::F7 => "\x1b[18~",
                Key::F8 => "\x1b[19~",
                Key::F9 => "\x1b[20~",
                Key::F10 => "\x1b[21~",
                Key::F11 => "\x1b[23~",
                Key::F12 => "\x1b[24~",
                _ => return None,
            }
        }
        _ => return None,
    };
    Some(b.as_bytes().to_vec())
}
pub struct Replies(pub Vec<u8>);
impl vt100::Callbacks for Replies {
    // ConPTY waits for a cursor position report before displaying the prompt.
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        if i1.is_none() && i2.is_none() && params == [&[6u16][..]] && c == 'n' {
            let (row, col) = screen.cursor_position();
            self.0
                .extend_from_slice(format!("\x1b[{};{}R", row + 1, (col + 1).min(80)).as_bytes());
        }
    }
}
pub fn parser() -> Parser<Replies> {
    Parser::new_with_callbacks(24, 80, 3000, Replies(Vec::new()))
}
// Each worker owns one screen. Only visible cells cross into the paint
// pass. The parser and cursor replies continue while the window sleeps.
#[derive(Clone)]
pub struct Screen {
    parser: Arc<Mutex<Parser<Replies>>>,
    selection: Option<Selection>,
}

// Freeze only the visible grid for a drag. The worker keeps parsing live
// output and answering cursor requests, without any clipboard access.
#[derive(Clone)]
struct Grid {
    cols: usize,
    cells: Vec<vt100::Cell>,
    wrapped: Vec<bool>,
}
impl Grid {
    fn visible(screen: &vt100::Screen) -> Self {
        let (rows, cols) = screen.size();
        Self {
            cols: cols.into(),
            cells: (0..rows)
                .flat_map(|r| {
                    (0..cols).map(move |c| screen.cell(r, c).expect("visible cell").clone())
                })
                .collect(),
            wrapped: (0..rows).map(|r| screen.row_wrapped(r)).collect(),
        }
    }
    fn index(&self, point: Vec2, w: f32, h: f32) -> usize {
        let row = ((point.y / h) as usize).min(self.wrapped.len() - 1);
        let col = ((point.x / w) as usize).min(self.cols - 1);
        row * self.cols + col
    }
}
#[derive(Clone)]
struct Selection {
    grid: Grid,
    anchor: usize,
    tip: usize,
}
impl Selection {
    fn range(&self) -> std::ops::RangeInclusive<usize> {
        let mut start = self.anchor.min(self.tip);
        let mut end = self.anchor.max(self.tip);
        if self.grid.cells[start].is_wide_continuation() {
            start = start.saturating_sub(1);
        }
        if self.grid.cells[end].is_wide() {
            end = (end + 1).min(self.grid.cells.len() - 1);
        }
        start..=end
    }
    fn text(&self) -> String {
        let mut text = String::new();
        let mut spaces = 0;
        for i in self.range() {
            let cell = &self.grid.cells[i];
            if cell.has_contents() {
                text.extend(std::iter::repeat_n(' ', spaces));
                spaces = 0;
                text.push_str(cell.contents());
            } else if !cell.is_wide_continuation() {
                spaces += 1;
            }
            if (i + 1).is_multiple_of(self.grid.cols)
                && i < self.anchor.max(self.tip)
                && !self.grid.wrapped[i / self.grid.cols]
            {
                text.push('\n');
                spaces = 0;
            }
        }
        text
    }
}
impl Default for Screen {
    fn default() -> Self {
        Self {
            parser: Arc::new(Mutex::new(parser())),
            selection: None,
        }
    }
}
impl Screen {
    pub fn selected(&self) -> bool {
        self.selection.is_some()
    }
    pub fn clear_selection(&mut self) {
        self.selection = None;
    }
    pub fn copy_to(&mut self, ctx: &Context) {
        let text = self
            .selection
            .take()
            .map_or_else(|| self.contents(), |s| s.text());
        if !text.is_empty() {
            ctx.copy_text(text);
        }
    }
    pub fn contents(&self) -> String {
        self.parser.lock().unwrap().screen().contents()
    }
    pub fn feed(&self, bytes: &[u8], input: &Input) -> Result<(), InputError> {
        let replies = {
            let mut vt = self.parser.lock().unwrap();
            vt.process(bytes);
            std::mem::take(&mut vt.callbacks_mut().0)
        };
        input.reply(&replies)
    }
}

// A clipboard shortcut can produce both a key and a Copy/Cut action.
// Handle it once. A held copy key must never turn into an interrupt.
fn terminal_events(events: &[Event]) -> impl Iterator<Item = &Event> {
    events.iter().enumerate().filter_map(|(i, event)| {
        if matches!(event, Event::Cut)
            || matches!(event, Event::Key{key:Key::C, pressed:true,repeat:true, modifiers,..} if modifiers.ctrl)
            || (matches!(event, Event::Copy)
                && i > 0
                && matches!(&events[i-1], Event::Key {
                    key: Key::C, pressed: true, modifiers, ..
                } if modifiers.ctrl && !modifiers.shift && !modifiers.alt))
        {
            return None;
        }
        Some(event)
    })
}

pub fn draw(
    ui: &mut Ui,
    rect: Rect,
    vt: &mut Screen,
    tx: Option<&Input>,
    size: u8,
    focus: bool,
) -> Result<(), InputError> {
    let response = ui
        .interact(rect, ui.id().with("vt"), Sense::click_and_drag())
        .on_hover_cursor(CursorIcon::Text);
    let dragging = response.dragged_by(PointerButton::Primary);
    let released = response.drag_stopped_by(PointerButton::Primary);
    if response.clicked() || dragging || released || focus {
        response.request_focus();
    }
    let delta = if response.hovered() {
        ui.input(|i| i.raw_scroll_delta.y)
    } else {
        0.
    };
    if response.clicked() || response.drag_started() || delta != 0. {
        vt.clear_selection();
    }
    let (rows, cols, fresh, cursor_pos, show_cursor, app, bracket) = {
        let mut parser = vt.parser.lock().unwrap();
        if delta != 0. {
            let n = parser
                .screen()
                .scrollback()
                .saturating_add_signed((delta / 8.).round() as isize);
            parser.screen_mut().set_scrollback(n);
        }
        let screen = parser.screen();
        let (rows, cols) = screen.size();
        (
            rows,
            cols,
            vt.selection.is_none().then(|| Grid::visible(screen)),
            screen.cursor_position(),
            !screen.hide_cursor() && screen.scrollback() == 0,
            screen.application_cursor(),
            screen.bracketed_paste(),
        )
    };
    let font = FontId::monospace(
        (size as f32)
            .min(rect.width() / cols as f32 / 0.61)
            .min(rect.height() / rows as f32 / 1.24),
    );
    let w = ui
        .fonts(|f| f.glyph_width(&font, 'M'))
        .min(rect.width() / cols as f32);
    let h = (font.size * 1.24).min(rect.height() / rows as f32);
    let painter = ui.painter().with_clip_rect(rect);
    if (dragging || released)
        && let Some(point) = response.interact_pointer_pos()
    {
        if let Some(s) = &mut vt.selection {
            s.tip = s.grid.index(point - rect.min, w, h);
        } else if let Some(origin) = ui.input(|i| i.pointer.press_origin())
            && let Some(grid) = &fresh
        {
            vt.selection = Some(Selection {
                anchor: grid.index(origin - rect.min, w, h),
                tip: grid.index(point - rect.min, w, h),
                grid: grid.clone(),
            });
        }
    }
    let grid = vt
        .selection
        .as_ref()
        .map(|s| &s.grid)
        .or(fresh.as_ref())
        .unwrap();
    let selected = vt.selection.as_ref().map(Selection::range);

    let pos = |r: u16, c: u16| rect.min + vec2(c as f32 * w, r as f32 * h);
    for (i, cell) in grid.cells.iter().enumerate() {
        let (r, col) = ((i / grid.cols) as u16, (i % grid.cols) as u16);
        if cell.is_wide_continuation() {
            continue;
        }
        let mut fg = color(cell.fgcolor(), FG);
        let mut bg = color(cell.bgcolor(), BG);
        if cell.inverse() {
            std::mem::swap(&mut fg, &mut bg)
        }
        if selected.as_ref().is_some_and(|range| range.contains(&i)) {
            bg = Color32::from_rgb(35, 91, 171);
            fg = Color32::WHITE;
        }
        let origin = pos(r, col);
        let area = Rect::from_min_size(origin, vec2(if cell.is_wide() { 2. * w } else { w }, h));
        if bg != BG {
            painter.rect_filled(area, 0, bg);
        }
        if cell.has_contents() {
            painter.text(origin, Align2::LEFT_TOP, cell.contents(), font.clone(), fg);
        }
        if cell.underline() {
            painter.hline(area.x_range(), area.bottom() - 1., Stroke::new(1_f32, fg));
        }
    }
    if response.has_focus() && ui.is_enabled() {
        let events = ui.input(|i| i.events.clone());
        let (r, c) = cursor_pos;
        let cursor = Rect::from_min_size(pos(r, c.min(cols - 1)), vec2(2., h));
        if tx.is_some() && show_cursor && !vt.selected() {
            painter.rect_filled(cursor, 0, Color32::from_rgb(111, 231, 206));
        }
        if tx.is_some() {
            ui.output_mut(|o| {
                o.ime = Some(egui::output::IMEOutput {
                    rect,
                    cursor_rect: cursor,
                })
            });
        }
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                response.id,
                EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            )
        });
        let mut wrote = false;
        let mut failure = None;
        for event in terminal_events(&events) {
            if matches!(event, Event::Copy) {
                vt.copy_to(ui.ctx());
                ui.ctx().request_repaint();
                continue;
            }
            if vt.selected()
                && let Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = event
            {
                if *key == Key::Escape {
                    vt.clear_selection();
                    ui.ctx().request_repaint();
                    continue;
                }
                if *key == Key::C && modifiers.ctrl && !modifiers.alt && !modifiers.shift {
                    vt.copy_to(ui.ctx());
                    ui.ctx().request_repaint();
                    continue;
                }
            }
            let Some(tx) = tx else { continue };
            let data = encode(event, app, bracket);
            if let Some(data) = data {
                vt.clear_selection();
                // Never submit a trailing Enter after a paste was refused.
                // Still allow an explicit interrupt in the same input batch.
                if failure.is_some() && data != [3] {
                    continue;
                }
                match tx.keys(&data) {
                    Ok(()) => wrote = true,
                    Err(e) => failure = Some(e),
                }
            }
        }
        if wrote {
            vt.parser.lock().unwrap().screen_mut().set_scrollback(0);
        }
        if let Some(err) = failure {
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selection_respects_wide_cells_hard_breaks_and_wrapping() {
        let mut vt = parser();
        vt.process("A中文B\r\nxy".as_bytes());
        let mut s = Selection {
            grid: Grid::visible(vt.screen()),
            anchor: 2,
            tip: 3,
        };
        assert_eq!(s.text(), "中文");
        s.anchor = 81;
        s.tip = 4;
        assert_eq!(s.text(), "文B\nxy");
        assert_eq!(s.grid.index(vec2(-20., -1.), 8., 12.), 0);
        assert_eq!(s.grid.index(vec2(800., 900.), 8., 12.), 1919);
        let mut vt = parser();
        vt.process(&[b'x'; 81]);
        s.grid = Grid::visible(vt.screen());
        s.anchor = 80;
        s.tip = 78;
        assert_eq!(s.text(), "xxx");
    }
    #[test]
    fn pointer_drag_and_ctrl_c_copy_the_frozen_selection_then_interrupt() {
        let ctx = Context::default();
        let input = Input::default();
        let mut screen = Screen::default();
        screen.feed(b"hello world", &input).unwrap();
        let frame = |screen: &mut Screen, events| {
            ctx.run(
                RawInput {
                    events,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(900., 600.))),
                    ..Default::default()
                },
                |ctx| {
                    CentralPanel::default().show(ctx, |ui| {
                        draw(
                            ui,
                            Rect::from_min_size(pos2(20., 20.), vec2(800., 520.)),
                            screen,
                            Some(&input),
                            14,
                            false,
                        )
                        .unwrap();
                    });
                },
            )
        };
        frame(&mut screen, vec![]);
        let w = ctx.fonts(|f| f.glyph_width(&FontId::monospace(14.), 'M'));
        let from = pos2(20. + w * 0.4, 25.);
        let to = pos2(20. + w * 4.5, 25.);
        let button = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let drag = |screen: &mut Screen| {
            frame(screen, vec![Event::PointerMoved(from), button(from, true)]);
            frame(screen, vec![Event::PointerMoved(to)]);
            frame(screen, vec![button(to, false)]);
            assert!(screen.selected());
        };
        drag(&mut screen);
        screen.feed(b"\rother", &input).unwrap();
        let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
        let out = frame(&mut screen, chord(Key::C, ctrl));
        assert!(
            out.platform_output
                .commands
                .iter()
                .any(|e| matches!(e,output::OutputCommand::CopyText(s) if s=="hello"))
        );
        assert!(input.snapshot().is_empty() && !screen.selected());
        assert_eq!(screen.contents(), "other world");
        frame(&mut screen, chord(Key::C, ctrl));
        assert!(input.snapshot().is_empty());
        frame(
            &mut screen,
            vec![Event::Key {
                key: Key::C,
                physical_key: Some(Key::C),
                pressed: false,
                repeat: false,
                modifiers: ctrl,
            }],
        );
        drag(&mut screen);
        frame(&mut screen, chord(Key::Escape, Modifiers::NONE));
        assert!(!screen.selected());
        assert!(input.snapshot().is_empty());
        frame(&mut screen, chord(Key::C, ctrl));
        assert_eq!(input.snapshot(), b"\x03");
    }
    #[test]
    fn parser_runs_without_paint_or_poll() {
        let screen = Screen::default();
        let worker = screen.clone();
        let input = Input::default();
        let replies = input.clone();
        std::thread::spawn(move || {
            for _ in 0..256 {
                worker.feed(&[b'x'; 8192], &replies).unwrap();
            }
            worker.feed(b"\x1b[2J\x1b[Hdone\x1b[6n", &replies).unwrap();
        })
        .join()
        .unwrap();
        assert_eq!(screen.contents(), "done");
        assert_eq!(input.snapshot(), b"\x1b[1;5R");
    }
    #[test]
    fn conpty_cursor_report() {
        let mut p = parser();
        p.process(b"\x1b[6");
        p.process(b"nhello\x1b[6n");
        assert_eq!(p.callbacks().0, b"\x1b[1;1R\x1b[1;6R");
    }
    #[test]
    fn clipboard_chord_keeps_text_field_selection() {
        let ctx = Context::default();
        let mut text = "selected".to_string();
        let mut frame = |events| {
            ctx.run(
                RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    CentralPanel::default().show(ctx, |ui| {
                        ui.text_edit_singleline(&mut text).request_focus();
                    });
                },
            )
        };
        let press = |key| Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::CTRL | Modifiers::COMMAND,
        };
        frame(vec![]);
        frame(vec![press(Key::A)]);
        let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
        for key in [Key::C, Key::X] {
            let out = frame(chord(key, ctrl));
            assert!(
                out.platform_output
                    .commands
                    .iter()
                    .any(|c| matches!(c,egui::output::OutputCommand::CopyText(v) if v=="selected"))
            );
        }
        assert_eq!(text, "");
    }
    fn chord(key: Key, modifiers: Modifiers) -> Vec<Event> {
        let mut events = Vec::new();
        if !egui_winit::clipboard_events(&mut events, key, Some(key), modifiers, || {
            Some("a\r\nb".into())
        }) {
            events.push(Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers,
            });
        }
        events
    }
    #[test]
    fn clipboard_actions_are_exact() {
        let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
        let both = ctrl | Modifiers::SHIFT;
        let alt = ctrl | Modifiers::ALT;
        let none = Modifiers::NONE;
        let check = |key, press, bytes: &[u8], copies| {
            for release in [none, ctrl, press] {
                let mut batch = chord(key, press);
                batch.push(Event::Key {
                    key,
                    physical_key: Some(key),
                    pressed: false,
                    repeat: false,
                    modifiers: release,
                });
                let actual = terminal_events(&batch)
                    .filter_map(|e| encode(e, false, false))
                    .flatten()
                    .collect::<Vec<_>>();
                assert_eq!(actual, bytes, "{key:?} {press:?}");
                assert_eq!(
                    terminal_events(&batch)
                        .filter(|e| matches!(e, Event::Copy))
                        .count(),
                    copies
                );
            }
        };
        check(Key::C, ctrl, &[3], 0);
        check(Key::X, ctrl, &[24], 0);
        check(Key::C, both, &[], 1);
        check(Key::X, both, &[], 0);
        check(Key::Copy, none, &[], 1);
        check(Key::Cut, none, &[], 0);
        check(Key::V, ctrl, b"a\rb", 0);
        check(Key::V, both, b"a\rb", 0);
        for key in [Key::C, Key::X, Key::V] {
            check(key, alt, &[], 0);
            check(key, alt | Modifiers::SHIFT, &[], 0);
        }
        if cfg!(windows) {
            check(Key::Insert, ctrl, &[], 1);
            check(Key::Insert, Modifiers::SHIFT, b"a\rb", 0);
            check(Key::Delete, Modifiers::SHIFT, &[], 0);
        }
    }
    #[test]
    fn readonly_screen_copies_without_sending_or_clearing_clipboard() {
        let ctx = Context::default();
        let mut screen = Screen::default();
        let input = Input::default();
        let frame = |screen: &mut Screen| {
            ctx.run(
                RawInput {
                    events: vec![Event::Copy, Event::Text("ignored".into())],
                    ..Default::default()
                },
                |ctx| {
                    CentralPanel::default().show(ctx, |ui| {
                        draw(ui, ui.available_rect_before_wrap(), screen, None, 14, true).unwrap();
                    });
                },
            )
        };
        assert!(
            !frame(&mut screen)
                .platform_output
                .commands
                .iter()
                .any(|e| matches!(e, output::OutputCommand::CopyText(_)))
        );
        screen.feed(b"history", &input).unwrap();
        assert!(
            frame(&mut screen)
                .platform_output
                .commands
                .iter()
                .any(|e| matches!(e,output::OutputCommand::CopyText(s) if s=="history"))
        );
        assert!(input.snapshot().is_empty());
    }
    #[test]
    fn control_and_ime() {
        let none = Modifiers::NONE;
        for (key, num) in [
            (Key::F5, 15),
            (Key::F6, 17),
            (Key::F7, 18),
            (Key::F8, 19),
            (Key::F9, 20),
            (Key::F10, 21),
            (Key::F11, 23),
            (Key::F12, 24),
        ] {
            let press = Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers: none,
            };
            assert_eq!(
                encode(&press, false, false).unwrap(),
                format!("\x1b[{num}~").as_bytes()
            );
        }
        assert_eq!(
            encode(&Event::Ime(ImeEvent::Commit("蓝".into())), false, false).unwrap(),
            "蓝".as_bytes()
        );
        let mut p = parser();
        p.process("蓝牙\r\nok".as_bytes());
        assert!(p.screen().contents().contains("蓝牙"));
    }
}
