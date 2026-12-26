use super::input::{Input, InputError};
use eframe::egui::{self, *};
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
        Event::Copy => return Some(vec![3]),
        Event::Cut => return Some(vec![24]),
        Event::Key {
            key,
            pressed: true,
            modifiers: m,
            ..
        } => {
            if m.ctrl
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
pub fn draw(
    ui: &mut Ui,
    rect: Rect,
    vt: &mut Parser<Replies>,
    tx: Option<&Input>,
    size: u8,
    focus: bool,
) -> Result<(), InputError> {
    let response = ui.interact(rect, ui.id().with("vt"), Sense::click());
    if (response.clicked() || focus) && tx.is_some() {
        response.request_focus();
    }
    if response.hovered() {
        let delta = ui.input(|i| i.raw_scroll_delta.y);
        if delta != 0.0 {
            let n = vt
                .screen()
                .scrollback()
                .saturating_add_signed((delta / 8.).round() as isize);
            vt.screen_mut().set_scrollback(n);
        }
    }
    let (rows, cols) = vt.screen().size();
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
    let screen = vt.screen();
    let pos = |r: u16, c: u16| rect.min + vec2(c as f32 * w, r as f32 * h);
    for r in 0..rows {
        for col in 0..cols {
            let Some(cell) = screen.cell(r, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let mut fg = color(cell.fgcolor(), FG);
            let mut bg = color(cell.bgcolor(), BG);
            if cell.inverse() {
                std::mem::swap(&mut fg, &mut bg)
            }
            let origin = pos(r, col);
            let area =
                Rect::from_min_size(origin, vec2(if cell.is_wide() { 2. * w } else { w }, h));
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
    }
    if let Some(tx) = tx
        && response.has_focus()
    {
        let (r, c) = screen.cursor_position();
        let cursor = Rect::from_min_size(pos(r, c.min(cols - 1)), vec2(2., h));
        if !screen.hide_cursor() && screen.scrollback() == 0 {
            painter.rect_filled(cursor, 0, Color32::from_rgb(111, 231, 206));
        }
        ui.output_mut(|o| {
            o.ime = Some(egui::output::IMEOutput {
                rect,
                cursor_rect: cursor,
            })
        });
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
        for event in ui.input(|i| i.events.clone()) {
            if let Some(data) = encode(
                &event,
                screen.application_cursor(),
                screen.bracketed_paste(),
            ) {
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
            vt.screen_mut().set_scrollback(0);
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
    fn conpty_cursor_report() {
        let mut p = parser();
        p.process(b"\x1b[6");
        p.process(b"nhello\x1b[6n");
        assert_eq!(p.callbacks().0, b"\x1b[1;1R\x1b[1;6R");
    }
    #[test]
    fn control_and_ime() {
        assert_eq!(encode(&Event::Copy, false, false), Some(vec![3]));
        assert_eq!(
            encode(&Event::Ime(ImeEvent::Commit("蓝".into())), false, false).unwrap(),
            "蓝".as_bytes()
        );
        let mut p = parser();
        p.process("蓝牙\r\nok".as_bytes());
        assert!(p.screen().contents().contains("蓝牙"));
    }
}
