//! Exercise the whole main panel, including widgets painted after the sidebar.
use super::*;

struct Desktop {
    app: App,
    ctx: Context,
    size: Vec2,
    scale: f32,
    time: f64,
}

impl Desktop {
    fn public_server() -> Self {
        let ctx = Context::default();
        setup(&ctx);
        let board = wireless::tests::test_board();
        let mut app = App::from_config(Config::default());
        app.cfg.server = true;
        app.cfg.wireless = true;
        app.cfg.board = board.serial.clone();
        app.boards.push(board);
        app.next_scan = Instant::now() + Duration::from_secs(600);
        app.public_cfg.active = true;
        app.log.push_back("first".into());
        Self {
            app,
            ctx,
            size: vec2(1180., 740.),
            scale: 1.5,
            time: 0.,
        }
    }

    fn frame(&mut self, events: Vec<Event>) -> FullOutput {
        self.time += 0.05;
        let mut input = RawInput {
            time: Some(self.time),
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
            events,
            ..Default::default()
        };
        input
            .viewports
            .get_mut(&ViewportId::ROOT)
            .unwrap()
            .native_pixels_per_point = Some(self.scale);
        self.ctx.run(input, |ctx| {
            eframe::App::update(&mut self.app, ctx, &mut eframe::Frame::_new_kittest());
        })
    }

    fn settle(&mut self) -> FullOutput {
        // Advance the scroll animation without sleeping.
        for _ in 0..10 {
            self.frame(vec![]);
        }
        self.frame(vec![])
    }

    fn scroll(&mut self, pos: Pos2, delta: f32) {
        self.frame(vec![
            Event::PointerMoved(pos),
            Event::MouseWheel {
                unit: MouseWheelUnit::Point,
                delta: vec2(0., delta),
                modifiers: Modifiers::NONE,
            },
        ]);
    }

    fn type_at(&mut self, pos: Pos2, text: &str) {
        // Round-trip through a physical mouse pixel, including fractional DPI.
        let pos = ((pos.to_vec2() * self.scale).round() / self.scale).to_pos2();
        self.frame(vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            self.frame(vec![Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            }]);
        }
        self.frame(vec![Event::Text(text.into())]);
    }
}

// Pick the visible text on screen, independently of the widget's hit rectangle.
fn painted(frame: &FullOutput, name: &str) -> Pos2 {
    frame
        .shapes
        .iter()
        .find_map(|s| {
            let Shape::Text(t) = &s.shape else {
                return None;
            };
            let rect = Rect::from_min_size(t.pos, t.galley.size()).intersect(s.clip_rect);
            (rect.is_positive() && t.galley.job.text == name).then(|| rect.center())
        })
        .unwrap_or_else(|| panic!("missing visible text: {name}"))
}

#[test]
fn public_fields_receive_clicks_after_resize_and_scale_changes() {
    let mut desk = Desktop::public_server();
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        desk.scale = scale;
        for size in [
            vec2(1180., 740.),
            vec2(2560., 1334.) / scale,
            vec2(930., 650.),
        ] {
            desk.size = size;
            desk.app.wifi_ssid.clear();
            desk.app.extra_hex.clear();
            let frame = desk.settle();
            assert_eq!(frame.pixels_per_point, scale);
            desk.type_at(painted(&frame, "Wi-Fi 名称"), "TestNet");
            assert_eq!(desk.app.wifi_ssid, "TestNet", "{size:?} @ {scale}");
            let frame = desk.settle();
            desk.type_at(painted(&frame, "64 位十六进制公钥"), "af");
            assert_eq!(desk.app.extra_hex, "af", "{size:?} @ {scale}");
            assert_eq!(desk.app.wifi_ssid, "TestNet");
        }
    }
}

#[test]
fn sidebar_and_service_log_scroll_independently() {
    let mut desk = Desktop::public_server();
    let before = desk.settle();
    let hint = painted(&before, "Wi-Fi 名称");
    desk.scroll(hint, -140.);
    let after = desk.settle();
    let moved = painted(&after, "Wi-Fi 名称");
    assert!(moved.y < hint.y - 100.);
    assert_eq!(painted(&before, "first"), painted(&after, "first"));
    desk.app.log.extend((0..80).map(|i| format!("line {i}")));
    let long = desk.settle();
    assert_eq!(painted(&long, "Wi-Fi 名称"), moved);
    let line = painted(&long, "line 74");
    desk.scroll(line, 70.);
    let scrolled = desk.settle();
    assert!(painted(&scrolled, "line 74").y > line.y + 50.);
    assert_eq!(painted(&scrolled, "Wi-Fi 名称"), moved);
    desk.type_at(moved, "AfterScroll");
    assert_eq!(desk.app.wifi_ssid, "AfterScroll");
}

#[test]
fn client_error_log_does_not_block_key_entry() {
    let mut desk = Desktop::public_server();
    desk.app.cfg.server = false;
    desk.app.error = true;
    desk.size = vec2(930., 650.);
    let frame = desk.settle();
    painted(&frame, "first");
    desk.type_at(painted(&frame, "64 位十六进制种子"), "01");
    assert_eq!(desk.app.key_hex, "01");
}
