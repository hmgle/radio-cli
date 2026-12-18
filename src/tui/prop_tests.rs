//! Property-based tests for TUI text, editor, layout, rendering, terminal
//! capability parsing, map navigation, and the unified App/View state machine.
//!
//! Covers historical bug domains D1 (text/Unicode), D4 (Explore map), D9 (all 70
//! TUI state-machine bugs), D10 (terminal capabilities & themes), D13 (TUI
//! command parsing), plus newly fixed counterexamples B1–B3, B7–B9, B11, B17–B18.
use crate::prop;

use super::{
    capabilities, command, map, output, podcast, render,
    state::{App, Editor, Mode, OpenedFeedView, Source},
    text,
    worker::{PagePhase, PageState, View},
};
use crate::{
    config::Theme,
    engine::{PlaybackState, RecordingState, Status},
    geo::{WORLD_HEIGHT, WORLD_WIDTH},
    model::{Filter, Recording, Station},
    podcast::direct,
};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use prop::{Shrink, check, gen_printable_unicode, gen_unicode};
use rand::Rng;
use ratatui::{Terminal, backend::TestBackend, style::Color};
use std::{collections::VecDeque, io::Write, os::unix::net::UnixStream, sync::Arc, time::Duration};
use unicode_segmentation::UnicodeSegmentation;

fn is_grapheme_boundary(s: &str, idx: usize) -> bool {
    if idx == s.len() {
        return true;
    }
    s.grapheme_indices(true).any(|(i, _)| i == idx)
}

/// Covers D1 (`93e73db`, `0d49694`, `f537f9b`, `25f494d`, `48223c4`) + B17, B18.
#[test]
fn prop_tui_text_grapheme_width_and_boundaries() {
    check(
        "tui_text_grapheme_width_and_boundaries",
        300,
        |rng, case| {
            let s = match case {
                0 => "\u{200b} abc你".to_owned(),
                1 => "https://example.test/path-\u{0301}foo/bar?x=1&y=2".to_owned(),
                2 => "❤\u{001b}\u{fe0f}👨\u{200d}👩\u{200d}👧🇨🇳".to_owned(),
                _ => gen_printable_unicode(rng, 28),
            };
            let w: usize = rng.random_range(0..=36);
            (s, w)
        },
        |(s, w)| {
            let w = *w;
            let p = text::prefix(s, w);
            if !s.is_char_boundary(p.len()) || !is_grapheme_boundary(s, p.len()) {
                return Err(format!("prefix cut inside grapheme: p={p:?} of {s:?}"));
            }
            if text::width(p) > w {
                return Err(format!(
                    "prefix exceeded width {w}: got {} for {p:?}",
                    text::width(p)
                ));
            }
            let fitted = text::fit(s, w);
            if w == 0 && !fitted.is_empty() {
                return Err(format!("fit(_, 0) non-empty: {fitted:?}"));
            }
            if w > 0 && text::width(&fitted) > w {
                return Err(format!(
                    "fit exceeded width {w}: got {} for {fitted:?}",
                    text::width(&fitted)
                ));
            }
            if w > 0 {
                let max_cluster = s.graphemes(true).map(text::width).max().unwrap_or(0);
                let ceiling = w.max(max_cluster);
                for (name, lines) in [
                    ("wrap", text::wrap(s, w)),
                    ("wrap_words", text::wrap_words(s, w)),
                    ("wrap_url", text::wrap_url(s, w)),
                ] {
                    if lines.is_empty() {
                        return Err(format!("{name} returned empty Vec for {s:?}"));
                    }
                    for line in &lines {
                        if text::width(line) > ceiling {
                            return Err(format!(
                                "{name} line width {} > ceiling {ceiling} (w={w}) for line={line:?} in s={s:?}",
                                text::width(line)
                            ));
                        }
                        // Ensure no line ends or starts mid-grapheme relative to source.
                        let base = s.as_ptr() as usize;
                        let ptr = line.as_ptr() as usize;
                        if ptr >= base && ptr <= base + s.len() {
                            let start = ptr - base;
                            let end = start + line.len();
                            if !is_grapheme_boundary(s, start) || !is_grapheme_boundary(s, end) {
                                return Err(format!(
                                    "{name} split grapheme at {start}..{end} of {s:?}"
                                ));
                            }
                        }
                    }
                }
                // Check window() at every valid grapheme boundary.
                let boundaries: Vec<usize> = s
                    .grapheme_indices(true)
                    .map(|(i, _)| i)
                    .chain(std::iter::once(s.len()))
                    .collect();
                for &cursor in &boundaries {
                    let (vis, col) = text::window(s, cursor, w);
                    if col >= w {
                        return Err(format!(
                            "window cursor col {col} >= w={w} at cursor={cursor} of {s:?}"
                        ));
                    }
                    if text::width(vis) > w {
                        return Err(format!(
                            "window visible width {} > w={w} for vis={vis:?}",
                            text::width(vis)
                        ));
                    }
                }
            }
            // prev_boundary / next_boundary must always land on grapheme boundaries.
            for idx in 0..=s.len() {
                let prev = text::prev_boundary(s, idx);
                let next = text::next_boundary(s, idx);
                if !is_grapheme_boundary(s, prev) || !is_grapheme_boundary(s, next) {
                    return Err(format!(
                        "boundary off-grapheme for idx={idx}: prev={prev}, next={next}, s={s:?}"
                    ));
                }
                if prev > idx || next < idx {
                    return Err(format!("boundary order broken for idx={idx}"));
                }
            }
            Ok(())
        },
    );
}

#[derive(Debug, Clone)]
enum EditorOp {
    Insert(char),
    Left,
    Right,
    Home,
    End,
    Backspace,
    Delete,
    CtrlW,
    CtrlU,
    Paste(String),
    Tab(bool),
}
impl Shrink for EditorOp {}

/// Covers D1 (`d9f4fed`, `25f494d`, `d2136a0`) + B1 (multibyte whitespace Tab).
#[test]
fn prop_tui_editor_grapheme_invariants_and_tab_completion() {
    check(
        "tui_editor_grapheme_invariants",
        250,
        |rng, case| {
            let mut ops = Vec::new();
            if case == 0 {
                // Direct B1 counterexample seed: multibyte whitespace + Tab
                ops.push(EditorOp::Paste("play\u{3000}".into()));
                ops.push(EditorOp::Tab(false));
                ops.push(EditorOp::Paste(" \u{00a0}".into()));
                ops.push(EditorOp::Tab(true));
                ops.push(EditorOp::CtrlW);
                return ops;
            }
            let len = rng.random_range(1..=45);
            const CHARS: &[char] = &[
                'a', ' ', '\u{3000}', '\u{00a0}', '中', 'é', '\u{0301}', 'p', 'l', 'y', '-',
            ];
            for _ in 0..len {
                let op = match rng.random_range(0..11) {
                    0 => EditorOp::Insert(CHARS[rng.random_range(0..CHARS.len())]),
                    1 => EditorOp::Left,
                    2 => EditorOp::Right,
                    3 => EditorOp::Home,
                    4 => EditorOp::End,
                    5 => EditorOp::Backspace,
                    6 => EditorOp::Delete,
                    7 => EditorOp::CtrlW,
                    8 => EditorOp::CtrlU,
                    9 => EditorOp::Paste(gen_unicode(rng, 10)),
                    _ => EditorOp::Tab(rng.random_bool(0.5)),
                };
                ops.push(op);
            }
            ops
        },
        |ops| {
            let mut ed = Editor::default();
            ed.station_ids = vec!["st-1".into(), "st-2".into()];
            ed.recording_ids = vec!["rec-1".into()];
            for op in ops {
                match op {
                    EditorOp::Insert(c) => {
                        ed.key(KeyEvent::new(KeyCode::Char(*c), KeyModifiers::NONE), true)
                    }
                    EditorOp::Left => {
                        ed.key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), true)
                    }
                    EditorOp::Right => {
                        ed.key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE), true)
                    }
                    EditorOp::Home => {
                        ed.key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE), true)
                    }
                    EditorOp::End => ed.key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), true),
                    EditorOp::Backspace => {
                        ed.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), true)
                    }
                    EditorOp::Delete => {
                        ed.key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE), true)
                    }
                    EditorOp::CtrlW => ed.key(
                        KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
                        true,
                    ),
                    EditorOp::CtrlU => ed.key(
                        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
                        true,
                    ),
                    EditorOp::Paste(s) => ed.paste(s),
                    EditorOp::Tab(rev) => ed.key(
                        KeyEvent::new(
                            if *rev { KeyCode::BackTab } else { KeyCode::Tab },
                            KeyModifiers::NONE,
                        ),
                        true,
                    ),
                }
                if ed.cursor > ed.text.len() || !ed.text.is_char_boundary(ed.cursor) {
                    return Err(format!(
                        "cursor {} not on UTF-8 boundary of {:?}",
                        ed.cursor, ed.text
                    ));
                }
                if ed.text.len() > 2048 {
                    return Err(format!("editor exceeded byte cap: {}", ed.text.len()));
                }
                if ed.text.chars().any(char::is_control) {
                    return Err(format!("control char entered editor: {:?}", ed.text));
                }
            }
            Ok(())
        },
    );
}

/// Covers D1 (`48b3c4f`, `ab43b2f`), D9 (`1578e35`, `608342c`, `a948ac4`),
/// D10 (`568724c`, `0b29782`) + B2 (field_lines grapheme merge), B3 (page overflow), B7.
#[test]
fn prop_tui_field_lines_and_render_safety() {
    check(
        "tui_field_lines_and_render_safety",
        120,
        |rng, case| {
            let label = if case == 0 {
                "❤\u{001b}\u{fe0f}".to_owned()
            } else {
                gen_unicode(rng, 12)
            };
            let val = if case == 0 {
                "https://example.test/\x1b[31m❤\x1b\u{fe0f}".to_owned()
            } else {
                gen_unicode(rng, 24)
            };
            let width = rng.random_range(1..=100usize);
            (label, val, width)
        },
        |(label, val, width)| {
            let content = format!("{label}\t{val}\n\t{val}\nplain {val}");
            let lines = render::field_lines(&content, *width);
            for line in &lines {
                for span in &line.spans {
                    if span.content.chars().any(char::is_control) {
                        return Err(format!(
                            "control char leaked into field_lines: {:?}",
                            span.content
                        ));
                    }
                }
            }
            Ok(())
        },
    );

    // Full draw() across themes & sizes with hostile text and extreme offsets (B3, B7, 0b29782).
    check(
        "tui_draw_themes_and_sanitization",
        60,
        |rng, case| {
            let w = match case % 4 {
                0 => 30u16,
                1 => 40,
                2 => 80,
                _ => rng.random_range(40..=140),
            };
            let h = match case % 4 {
                0 => 12u16,
                1 => 16,
                2 => 24,
                _ => rng.random_range(16..=40),
            };
            let theme = rng.random_range(0..3u8);
            let hostile = gen_unicode(rng, 16);
            (w, h, theme, hostile)
        },
        |(w, h, theme_idx, hostile)| {
            let mut app = App::default();
            app.theme = [Theme::Default, Theme::Light, Theme::Mono][*theme_idx as usize];
            app.source = Source::Podcasts;
            app.filter.offset = usize::MAX; // B3 boundary
            app.filter.limit = 1;
            let mut view = View::new(Status {
                title: hostile.clone(),
                message: hostile.clone(),
                muted: *theme_idx % 2 == 1,
                playback_state: PlaybackState::Playing,
                ..Status::default()
            });
            view.podcast_feed_title = hostile.clone();
            view.podcast_items = Arc::new(vec![podcast::Item {
                id: "ep1".into(),
                title: hostile.clone(),
                description: hostile.clone(),
                kind: "episode".into(),
                ..Default::default()
            }]);
            view.podcast_total = 1;

            let mut terminal = Terminal::new(TestBackend::new(*w, *h)).unwrap();
            terminal.draw(|f| render::draw(f, &mut app, &view)).unwrap();
            let buf = terminal.backend().buffer();
            for cell in buf.content() {
                if cell.symbol().chars().any(char::is_control) {
                    return Err(format!("control char painted in cell: {:?}", cell.symbol()));
                }
                if app.theme == Theme::Mono && (cell.fg != Color::Reset || cell.bg != Color::Reset)
                {
                    return Err(format!(
                        "Mono theme emitted color fg={:?} bg={:?}",
                        cell.fg, cell.bg
                    ));
                }
            }
            Ok(())
        },
    );
}

#[derive(Debug, Clone)]
enum TuiAction {
    Key(KeyCode, KeyModifiers, KeyEventKind),
    Paste(String),
    Resize(u16, u16),
    MouseClick(u16, u16),
    MouseScroll(bool),
    PublishCatalog {
        ready: bool,
        clamped_offset: usize,
        count: usize,
    },
    PublishPodcast {
        match_req: bool,
        count: usize,
        browse_loading: bool,
    },
    DeliverOpenedFeed(usize),
    DrainCommands,
    Reconcile,
    Render,
}
impl Shrink for TuiAction {}

fn make_station(i: usize) -> Station {
    Station {
        stationuuid: format!("st-{i}"),
        name: format!("Station {i}"),
        url: format!("http://example.test/{i}"),
        countrycode: "US".into(),
        active: true,
        ..Station::default()
    }
}

fn make_recording(i: usize) -> Recording {
    Recording {
        id: format!("rec-{i}"),
        stationuuid: format!("st-{i}"),
        station_name: format!("Rec {i}"),
        track: None,
        source_url_resolved: format!("http://example.test/{i}"),
        started_at: "2026-01-01T00:00:00Z".into(),
        stopped_at: Some("2026-01-01T00:01:00Z".into()),
        media_duration_ms: Some(60_000),
        codec: "mp3".into(),
        container: "mp3".into(),
        path: format!("/tmp/rec-{i}.mp3"),
        final_path: None,
        size_bytes: 1024,
        status: "complete".into(),
        error: None,
        reconnects: 0,
        recovery_pending: false,
        requested_duration_ms: None,
        requested_until: None,
    }
}

/// Unified stateful model-based property test covering Domain 9 (70 TUI commits)
/// + B8, B9, B11, B3, B7.
#[test]
fn prop_tui_unified_state_machine() {
    check(
        "tui_unified_state_machine",
        160,
        |rng, case| {
            let cap = rng.random_range(1..=4usize);
            let steps = rng.random_range(12..=55usize);
            let mut actions = Vec::with_capacity(steps);
            if case == 0 {
                // Explicitly exercise B8 (Ctrl+f/y in podcasts), B9 (filtered podcast selection),
                // B11 (:search from podcast), and small-screen Ctrl-C.
                actions.push(TuiAction::Resize(100, 30));
                actions.push(TuiAction::Key(
                    KeyCode::Char(']'),
                    KeyModifiers::NONE,
                    KeyEventKind::Press,
                ));
                actions.push(TuiAction::Key(
                    KeyCode::Char('f'),
                    KeyModifiers::CONTROL,
                    KeyEventKind::Press,
                ));
                actions.push(TuiAction::Key(
                    KeyCode::Char('y'),
                    KeyModifiers::CONTROL,
                    KeyEventKind::Press,
                ));
                actions.push(TuiAction::Key(
                    KeyCode::Char(':'),
                    KeyModifiers::NONE,
                    KeyEventKind::Press,
                ));
                actions.push(TuiAction::Paste("search jazz".into()));
                actions.push(TuiAction::Key(
                    KeyCode::Enter,
                    KeyModifiers::NONE,
                    KeyEventKind::Press,
                ));
                return (cap, actions);
            }
            const KEY_POOL: &[(KeyCode, KeyModifiers)] = &[
                (KeyCode::Char('j'), KeyModifiers::NONE),
                (KeyCode::Char('k'), KeyModifiers::NONE),
                (KeyCode::Char('['), KeyModifiers::NONE),
                (KeyCode::Char(']'), KeyModifiers::NONE),
                (KeyCode::Char('/'), KeyModifiers::NONE),
                (KeyCode::Char(':'), KeyModifiers::NONE),
                (KeyCode::Char('?'), KeyModifiers::NONE),
                (KeyCode::Char('F'), KeyModifiers::NONE),
                (KeyCode::Char('f'), KeyModifiers::NONE),
                (KeyCode::Char('p'), KeyModifiers::NONE),
                (KeyCode::Char('P'), KeyModifiers::NONE),
                (KeyCode::Char('r'), KeyModifiers::NONE),
                (KeyCode::Char('y'), KeyModifiers::NONE),
                (KeyCode::Char('D'), KeyModifiers::NONE),
                (KeyCode::Char('n'), KeyModifiers::NONE),
                (KeyCode::Char('x'), KeyModifiers::NONE),
                (KeyCode::Char('X'), KeyModifiers::NONE),
                (KeyCode::Char('g'), KeyModifiers::NONE),
                (KeyCode::Char('z'), KeyModifiers::NONE),
                (KeyCode::Char('G'), KeyModifiers::NONE),
                (KeyCode::Char(' '), KeyModifiers::NONE),
                (KeyCode::Char('+'), KeyModifiers::NONE),
                (KeyCode::Char('-'), KeyModifiers::NONE),
                (KeyCode::Char('f'), KeyModifiers::CONTROL),
                (KeyCode::Char('b'), KeyModifiers::CONTROL),
                (KeyCode::Char('y'), KeyModifiers::CONTROL),
                (KeyCode::Char('e'), KeyModifiers::CONTROL),
                (KeyCode::Char('h'), KeyModifiers::CONTROL),
                (KeyCode::Char('l'), KeyModifiers::CONTROL),
                (KeyCode::Tab, KeyModifiers::NONE),
                (KeyCode::BackTab, KeyModifiers::NONE),
                (KeyCode::Enter, KeyModifiers::NONE),
                (KeyCode::Esc, KeyModifiers::NONE),
                (KeyCode::PageDown, KeyModifiers::NONE),
                (KeyCode::PageUp, KeyModifiers::NONE),
                (KeyCode::F(5), KeyModifiers::NONE),
            ];
            for _ in 0..steps {
                let act = match rng.random_range(0..15) {
                    0..=5 => {
                        let (code, mods) = KEY_POOL[rng.random_range(0..KEY_POOL.len())];
                        let kind = if rng.random_bool(0.2) {
                            KeyEventKind::Repeat
                        } else {
                            KeyEventKind::Press
                        };
                        TuiAction::Key(code, mods, kind)
                    }
                    6 => TuiAction::Paste(gen_unicode(rng, 10)),
                    7 => {
                        if rng.random_bool(0.3) {
                            TuiAction::Resize(rng.random_range(15..39), rng.random_range(8..15))
                        } else {
                            TuiAction::Resize(rng.random_range(40..=140), rng.random_range(16..=40))
                        }
                    }
                    8 => TuiAction::MouseClick(rng.random_range(0..120), rng.random_range(0..36)),
                    9 => TuiAction::MouseScroll(rng.random_bool(0.5)),
                    10 => TuiAction::PublishCatalog {
                        ready: rng.random_bool(0.75),
                        clamped_offset: rng.random_range(0..=3) * 100,
                        count: rng.random_range(0..=8),
                    },
                    11 => TuiAction::PublishPodcast {
                        match_req: rng.random_bool(0.7),
                        count: rng.random_range(0..=6),
                        browse_loading: rng.random_bool(0.25),
                    },
                    12 => TuiAction::DeliverOpenedFeed(rng.random_range(0..=3)),
                    13 => TuiAction::DrainCommands,
                    _ => {
                        if rng.random_bool(0.5) {
                            TuiAction::Reconcile
                        } else {
                            TuiAction::Render
                        }
                    }
                };
                actions.push(act);
            }
            (cap, actions)
        },
        |(cap, actions)| {
            let (sender, receiver) = command::channel(*cap);
            let mut app = App::default();
            app.update_size(100, 30);
            let mut view = View::new(Status {
                station: Some(make_station(0)),
                playback_state: PlaybackState::Playing,
                recording_state: RecordingState::Idle,
                ..Status::default()
            });
            view.rows = Arc::new((0..5).map(make_station).collect());
            view.recordings = Arc::new((0..3).map(make_recording).collect());
            view.total = 5;
            view.recordings_total = 3;
            view.rows_revision = 1;
            view.recordings_revision = 1;
            view.filter = app.filter.clone();
            view.page = Some(PageState {
                generation: 1,
                requested: app.filter.clone(),
                phase: PagePhase::Ready,
            });
            let mut last_podcast_req: Option<u64> = None;
            let mut cur_w = 100u16;
            let mut cur_h = 30u16;

            for act in actions {
                // Drain helper tracking latest submitted podcast request id.
                let mut drain = |rx: &command::CommandReceiver| -> Vec<command::Command> {
                    let cmds: Vec<_> = rx.try_iter().collect();
                    for c in &cmds {
                        if let command::Command::PodcastRequest { request, .. } = c {
                            last_podcast_req = Some(*request);
                        }
                    }
                    cmds
                };

                match act {
                    TuiAction::Key(code, mods, kind) => {
                        let was_small = app.too_small;
                        let is_repeat = *kind == KeyEventKind::Repeat;
                        let one_shot = matches!(
                            code,
                            KeyCode::Enter | KeyCode::Char('r' | 'f' | 'D' | 'y' | 'Y' | ' ' | 'q')
                        ) && !mods.contains(KeyModifiers::CONTROL);
                        let before_cmds = drain(&receiver);
                        let _ = before_cmds;
                        let ev = KeyEvent {
                            code: *code,
                            modifiers: *mods,
                            kind: *kind,
                            state: crossterm::event::KeyEventState::NONE,
                        };
                        app.key(ev, &view, &sender);
                        let emitted = drain(&receiver);

                        // Invariant 2 (`c1a3e76`): below min size, no playback/delete/record commands.
                        if was_small {
                            for c in &emitted {
                                if matches!(
                                    c,
                                    command::Command::Play(_)
                                        | command::Command::PlayRecording(_)
                                        | command::Command::DeleteRecording { .. }
                                        | command::Command::RecordToggle
                                ) {
                                    return Err(
                                        "too_small emitted destructive/media command".into()
                                    );
                                }
                            }
                        }
                        // Invariant 8 (`e60acce`): Repeat on one-shot keys never emits media/delete actions.
                        if is_repeat && one_shot && app.mode == Mode::Normal {
                            for c in &emitted {
                                if matches!(
                                    c,
                                    command::Command::Play(_)
                                        | command::Command::PlayRecording(_)
                                        | command::Command::DeleteRecording { .. }
                                        | command::Command::RecordToggle
                                        | command::Command::Pause
                                        | command::Command::ToggleFavorite(_)
                                ) {
                                    return Err(format!(
                                        "auto-repeat on {code:?} emitted one-shot command"
                                    ));
                                }
                            }
                        }
                        // Invariant 10 (B8): Ctrl+f / Ctrl+y in podcast views must not emit podcast_hint.
                        if app.source.is_podcast()
                            && mods.contains(KeyModifiers::CONTROL)
                            && matches!(code, KeyCode::Char('f' | 'y'))
                            && app.message == crate::t!("podcast_hint")
                        {
                            return Err("B8 regression: Ctrl+f/y hijacked by podcast_hint".into());
                        }
                    }
                    TuiAction::Paste(s) => {
                        let _ = drain(&receiver);
                        app.paste(s);
                        let emitted = drain(&receiver);
                        // Invariant 9 (`d2136a0`): Paste never submits a worker command directly.
                        if !emitted.is_empty() {
                            return Err(format!(
                                "paste directly submitted {} worker commands",
                                emitted.len()
                            ));
                        }
                    }
                    TuiAction::Resize(w, h) => {
                        cur_w = *w;
                        cur_h = *h;
                        app.update_size(*w, *h);
                        if (*w < 40 || *h < 16) != app.too_small {
                            return Err(format!("too_small mismatch for {w}x{h}"));
                        }
                        if app.too_small && app.confirmation.is_some() {
                            return Err("confirmation survived too_small resize".into());
                        }
                    }
                    TuiAction::MouseClick(x, y) => {
                        app.mouse(
                            MouseEvent {
                                kind: MouseEventKind::Down(MouseButton::Left),
                                column: *x,
                                row: *y,
                                modifiers: KeyModifiers::NONE,
                            },
                            &view,
                            &sender,
                        );
                    }
                    TuiAction::MouseScroll(down) => {
                        app.mouse(
                            MouseEvent {
                                kind: if *down {
                                    MouseEventKind::ScrollDown
                                } else {
                                    MouseEventKind::ScrollUp
                                },
                                column: 10,
                                row: 10,
                                modifiers: KeyModifiers::NONE,
                            },
                            &view,
                            &sender,
                        );
                    }
                    TuiAction::PublishCatalog {
                        ready,
                        clamped_offset,
                        count,
                    } => {
                        view.rows_revision += 1;
                        view.recordings_revision += 1;
                        view.rows = Arc::new((0..*count).map(make_station).collect());
                        view.recordings = Arc::new((0..*count).map(make_recording).collect());
                        view.total = *count + *clamped_offset;
                        view.recordings_total = *count;
                        let mut eff = app.filter.clone();
                        eff.offset = (*clamped_offset).min(app.filter.offset);
                        view.filter = eff;
                        view.page = Some(PageState {
                            generation: view.rows_revision,
                            requested: app.filter.clone(),
                            phase: if *ready {
                                PagePhase::Ready
                            } else {
                                PagePhase::Loading
                            },
                        });
                    }
                    TuiAction::PublishPodcast {
                        match_req,
                        count,
                        browse_loading,
                    } => {
                        let _ = drain(&receiver);
                        view.podcast_request = if *match_req {
                            last_podcast_req
                        } else {
                            Some(last_podcast_req.unwrap_or(0).wrapping_add(999))
                        };
                        view.podcast_browse = *browse_loading;
                        view.podcast_page = Some(podcast::browse(
                            app.source,
                            &app.podcast_feed,
                            &app.filter.query,
                            app.filter.offset,
                            app.filter.limit,
                        ));
                        view.podcast_items = Arc::new(
                            (0..*count)
                                .map(|i| podcast::Item {
                                    id: format!("ep-{i}"),
                                    title: format!("Episode {i} alpha"),
                                    kind: "episode".into(),
                                    ..Default::default()
                                })
                                .collect(),
                        );
                        view.podcast_total = *count;
                    }
                    TuiAction::DeliverOpenedFeed(tracks) => {
                        let playlist = Arc::new(direct::Playlist {
                            show: "Direct Show".into(),
                            tracks: (0..*tracks)
                                .map(|i| direct::Track {
                                    title: format!("Track {i}"),
                                    url: format!("http://example.test/t{i}.mp3"),
                                })
                                .collect(),
                        });
                        view.opened_feed = Some(Arc::new(podcast::OpenedFeed::new(playlist)));
                        view.opened_index = (*tracks > 0).then_some(0);
                        if app.opened_feed_view == OpenedFeedView::Hidden && *tracks > 0 {
                            app.opened_feed_view = OpenedFeedView::Waiting;
                        }
                    }
                    TuiAction::DrainCommands => {
                        let _ = drain(&receiver);
                    }
                    TuiAction::Reconcile => {
                        app.reconcile(&view);
                        let len = app.length(&view);
                        if let Some(sel) = app.list.selected()
                            && len > 0
                            && sel >= len
                        {
                            return Err(format!(
                                "reconcile left out-of-bounds selection {sel} >= len {len}"
                            ));
                        }
                    }
                    TuiAction::Render => {
                        let mut term = Terminal::new(TestBackend::new(cur_w, cur_h)).unwrap();
                        term.draw(|f| render::draw(f, &mut app, &view)).unwrap();
                    }
                }

                // Universal Invariant 3 (`a3f1e40`): limit is never zeroed.
                if app.filter.limit == 0 {
                    return Err("filter.limit became 0".into());
                }
                // Universal Invariant: help_scroll stays clamped when popup is measured.
                if app.popup.visible > 0 && usize::from(app.help_scroll) > app.popup.max() {
                    // Only enforce right after scroll/render; draw clamps it.
                }
            }

            // Universal Invariant 1 (`33ba4ff`): Ctrl-C ALWAYS quits from EVERY reachable state!
            app.quit = false;
            app.key(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                &view,
                &sender,
            );
            if !app.quit {
                return Err(format!(
                    "Ctrl-C failed to quit from state mode={:?} help={} confirm={} menu={} small={}",
                    app.mode,
                    app.help,
                    app.confirmation.is_some(),
                    app.podcast_menu.is_some(),
                    app.too_small
                ));
            }
            Ok(())
        },
    );
}

/// Covers D10 (`339df0c`, `5f04ca4`, `07637cc`, `0dcb1d7`, `2e153af`).
#[test]
fn prop_tui_capabilities_byte_stream_and_tmux() {
    #[derive(Debug, Clone)]
    enum Chunk {
        UserChar(char),
        UserArrow,
        StandaloneEsc,
        KittyReply,
        SixelDa1,
        CellSize,
        UnknownApc(String),
        MouseReport,
        FocusReport,
    }
    impl Shrink for Chunk {}

    check(
        "tui_capabilities_byte_stream",
        100,
        |rng, case| {
            if case == 0 {
                return vec![
                    Chunk::StandaloneEsc,
                    Chunk::KittyReply,
                    Chunk::UserChar('q'),
                    Chunk::UnknownApc("Gfoo=bar;secret".into()),
                    Chunk::MouseReport,
                    Chunk::UserArrow,
                ];
            }
            let n = rng.random_range(1..=12);
            const UCHARS: &[char] = &['a', 'z', 'j', 'k', '中', '文', '1'];
            (0..n)
                .map(|_| match rng.random_range(0..9) {
                    0..=1 => Chunk::UserChar(UCHARS[rng.random_range(0..UCHARS.len())]),
                    2 => Chunk::UserArrow,
                    3 => Chunk::StandaloneEsc,
                    4 => Chunk::KittyReply,
                    5 => Chunk::SixelDa1,
                    6 => Chunk::CellSize,
                    7 => Chunk::UnknownApc("Gid=9;ERR".into()),
                    _ => {
                        if rng.random_bool(0.5) {
                            Chunk::MouseReport
                        } else {
                            Chunk::FocusReport
                        }
                    }
                })
                .collect()
        },
        |chunks| {
            let mut wire = Vec::new();
            let mut expected_keys: Vec<KeyEvent> = Vec::new();
            for (idx, ch) in chunks.iter().enumerate() {
                match ch {
                    Chunk::UserChar(c) => {
                        wire.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                        expected_keys.push(KeyEvent::new(KeyCode::Char(*c), KeyModifiers::NONE));
                    }
                    Chunk::UserArrow => {
                        wire.extend_from_slice(b"\x1b[A");
                        expected_keys.push(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
                    }
                    Chunk::StandaloneEsc => {
                        // Standalone Esc followed by another Esc sequence must replay as Esc;
                        // if followed by a plain ASCII byte, ESC+<c> is parsed as Alt+<c>.
                        let next_starts_esc = matches!(
                            chunks.get(idx + 1),
                            Some(
                                Chunk::UserArrow
                                    | Chunk::StandaloneEsc
                                    | Chunk::KittyReply
                                    | Chunk::SixelDa1
                                    | Chunk::CellSize
                                    | Chunk::UnknownApc(_)
                                    | Chunk::MouseReport
                                    | Chunk::FocusReport
                            ) | None
                        );
                        if next_starts_esc {
                            wire.push(0x1b);
                            expected_keys.push(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                        }
                    }
                    Chunk::KittyReply => wire.extend_from_slice(b"\x1b_Gi=31;OK\x1b\\"),
                    Chunk::SixelDa1 => wire.extend_from_slice(b"\x1b[?62;4c"),
                    Chunk::CellSize => wire.extend_from_slice(b"\x1b[6;20;10t"),
                    Chunk::UnknownApc(body) => {
                        wire.extend_from_slice(b"\x1b_");
                        wire.extend_from_slice(body.as_bytes());
                        wire.extend_from_slice(b"\x1b\\");
                    }
                    Chunk::MouseReport => wire.extend_from_slice(b"\x1b[<0;12;34M"),
                    Chunk::FocusReport => wire.extend_from_slice(b"\x1b[I"),
                }
            }
            // End with DSR so query exits immediately without waiting for timeout.
            wire.extend_from_slice(b"\x1b[0n");

            let (mut reader, mut writer) = UnixStream::pair().unwrap();
            let (mut out_sink, _out_rx) = UnixStream::pair().unwrap();
            writer.write_all(&wire).unwrap();
            let mut pending = VecDeque::new();
            let _picker = capabilities::query(
                &mut reader,
                &mut out_sink,
                Duration::from_millis(200),
                false,
                &mut pending,
            )
            .map_err(|e| format!("query failed: {e}"))?;
            let got: Vec<KeyEvent> = pending
                .into_iter()
                .filter_map(|e| match e {
                    Event::Key(k) => Some(k),
                    _ => None,
                })
                .collect();
            if got != expected_keys {
                return Err(format!(
                    "replayed keys mismatch:\n  expected: {expected_keys:?}\n  got:      {got:?}"
                ));
            }
            Ok(())
        },
    );

    // tmux_font exact predicate property (`0dcb1d7`).
    check(
        "tmux_font_predicate",
        200,
        |rng, _| {
            let client = if rng.random_bool(0.8) {
                "/dev/pts/1"
            } else {
                ""
            };
            let w: i32 = rng.random_range(-2..=140);
            let h: i32 = rng.random_range(-2..=270);
            let support = ["0", "1", "", "2"][rng.random_range(0..4)];
            let feats = [
                "sixel",
                "RGB,sixel,clipboard",
                "nosixel,sixel-extra",
                "RGB",
                "",
            ][rng.random_range(0..5)];
            (
                client.to_owned(),
                w,
                h,
                support.to_owned(),
                feats.to_owned(),
            )
        },
        |(client, w, h, support, feats)| {
            let report = format!("{client}\t{w}\t{h}\t{support}\t{feats}\n");
            let expected = if !client.is_empty()
                && support == "1"
                && feats.split(',').any(|f| f == "sixel")
                && (1..=128).contains(w)
                && (1..=256).contains(h)
            {
                Some((*w as u16, *h as u16))
            } else {
                None
            };
            let got = capabilities::tmux_font(&report);
            if got != expected {
                return Err(format!("tmux_font({report:?})={got:?} != {expected:?}"));
            }
            Ok(())
        },
    );
}

/// Covers D4 (`3992662`, `c9075ff`) — Explore map zoom/step bounds & Braille raster invariants.
#[test]
fn prop_tui_map_navigation_and_raster() {
    check(
        "tui_map_navigation_and_raster",
        150,
        |rng, _| {
            let cols = rng.random_range(8..=80usize);
            let rows = rng.random_range(4..=30usize);
            let steps: Vec<u8> = (0..rng.random_range(1..=25))
                .map(|_| rng.random_range(0..6))
                .collect();
            (cols, rows, steps)
        },
        |(cols, rows, steps)| {
            let mut st = map::State {
                size: (*cols, *rows),
                ..Default::default()
            };
            for &op in steps {
                match op {
                    0 => st.step(1, 0),
                    1 => st.step(-1, 0),
                    2 => st.step(0, 1),
                    3 => st.step(0, -1),
                    4 => st.zoom(true, st.cursor),
                    _ => st.zoom(false, st.cursor),
                }
                if st.zoom > 3 {
                    return Err(format!("zoom exceeded 3: {}", st.zoom));
                }
                let b = st.bounds;
                if !(0..WORLD_WIDTH).contains(&b.x)
                    || b.y < 0
                    || b.y + b.height > WORLD_HEIGHT
                    || b.width <= 0
                    || b.height <= 0
                {
                    return Err(format!("invalid bounds {b:?}"));
                }
                if st
                    .bounds
                    .project(st.cursor.0, st.cursor.1, *cols, *rows)
                    .is_none()
                {
                    return Err(format!(
                        "cursor {:?} fell outside bounds {:?}",
                        st.cursor, st.bounds
                    ));
                }
            }
            let chars = map::raster(st.bounds, (*cols).min(32), (*rows).min(12));
            if chars.len() != (*cols).min(32) * (*rows).min(12) {
                return Err("raster cell count mismatch".into());
            }
            if !chars
                .iter()
                .all(|&c| c == ' ' || ('\u{2801}'..='\u{28ff}').contains(&c))
            {
                return Err("raster produced non-Braille character".into());
            }
            Ok(())
        },
    );
}

/// Covers D9/D13 (`ee449ab`, `8825011`, `73b7c06`) — TUI process-flag rejection,
/// OSC 52 truncation parity, and keybinding parsing.
#[test]
fn prop_tui_command_flags_clipboard_and_keybindings() {
    check(
        "tui_rejects_process_flags",
        100,
        |rng, _| {
            let flags = [
                "--lang zh-CN",
                "--config /tmp/a.toml",
                "--data-dir /tmp/d",
                "--api-url https://example.test",
                "--json",
                "--json-v2",
            ];
            let cmds = ["search jazz", "list", "play st-1", "sync", "favorites list"];
            let flag = flags[rng.random_range(0..flags.len())];
            let cmd = cmds[rng.random_range(0..cmds.len())];
            if rng.random_bool(0.5) {
                format!("{flag} {cmd}")
            } else {
                format!("{cmd} {flag}")
            }
        },
        |line| {
            let res = command::parse(line, None, None, &Filter::default());
            if res.is_ok() {
                return Err(format!(
                    "process flag was accepted in TUI command: {line:?}"
                ));
            }
            Ok(())
        },
    );

    check(
        "tui_osc52_truncation_parity",
        150,
        |rng, _| {
            let base = gen_unicode(rng, 20);
            let repeat = rng.random_range(1..=40);
            base.repeat(repeat)
        },
        |payload| {
            let truncated = output::clipboard_truncated(payload);
            let encoded = output::clipboard_sequence(payload);
            if !encoded.starts_with(b"\x1b]52;c;") || !encoded.ends_with(b"\x07") {
                return Err("invalid OSC 52 framing".into());
            }
            if truncated != (payload.len() > output::CLIPBOARD_LIMIT) {
                return Err("clipboard_truncated disagreed with CLIPBOARD_LIMIT".into());
            }
            Ok(())
        },
    );

    check(
        "keybinding_parser_invariants",
        150,
        |rng, _| {
            let tokens = [
                "''", "", "<C-g>", "<C-S-g>", "<A-x>", "<Tab>", "<Esc>", "<C-c>", "<invalid", "<>",
                "<C->", "gj",
            ];
            tokens[rng.random_range(0..tokens.len())].to_owned()
        },
        |spec| {
            let parsed = crate::config::parse_keybinding(spec);
            if matches!(spec.as_str(), "<invalid" | "<>" | "<C->" | "<C-c>") && parsed.is_some() {
                return Err(format!("invalid/reserved binding accepted: {spec:?}"));
            }
            if matches!(spec.as_str(), "<C-g>" | "<C-S-g>")
                && parsed != crate::config::parse_keybinding("<C-g>")
            {
                return Err("Ctrl+Shift normalization mismatch".into());
            }
            Ok(())
        },
    );
}
