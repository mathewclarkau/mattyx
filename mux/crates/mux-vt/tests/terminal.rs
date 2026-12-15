use std::sync::{Arc, Mutex};

use mux_vt::{
    Callbacks, Cell, ColorSpec, CursorShape, Dirty, Key, KeyAction, KeyEncoder, KeyInput, Mods,
    RenderState, Rgb, Screen, Terminal,
};

fn snapshot_cells(term: &mut Terminal) -> Vec<Vec<Cell>> {
    let mut rs = RenderState::new().unwrap();
    rs.update(term).unwrap();
    let mut rows = Vec::new();
    rs.walk_rows(|_, _, cells| rows.push(cells.to_vec())).unwrap();
    rows
}

#[test]
fn writes_and_renders_text() {
    let mut term = Terminal::new(20, 4, 1000, Callbacks::default()).unwrap();
    term.vt_write(b"hello \x1b[1;32mworld\x1b[0m\r\nline2");

    let mut rs = RenderState::new().unwrap();
    rs.update(&mut term).unwrap();
    assert_ne!(rs.dirty(), Dirty::Clean);
    assert_eq!(rs.size(), (20, 4));

    let lines = rs.text_lines().unwrap();
    assert_eq!(lines[0], "hello world");
    assert_eq!(lines[1], "line2");

    // Styled cell: 'w' of "world" is bold with a colored foreground.
    let mut bold_seen = false;
    rs.walk_rows(|row, _, cells| {
        if row == 0 {
            bold_seen = cells.iter().any(|c| c.text == "w" && c.bold);
        }
    })
    .unwrap();
    assert!(bold_seen);
}

#[test]
fn resize_reflows() {
    let mut term = Terminal::new(10, 4, 1000, Callbacks::default()).unwrap();
    term.vt_write(b"abcdefghij");
    term.resize(5, 4, 8, 16).unwrap();
    assert_eq!(term.cols(), 5);
    let mut rs = RenderState::new().unwrap();
    rs.update(&mut term).unwrap();
    let lines = rs.text_lines().unwrap();
    assert_eq!(lines[0], "abcde");
    assert_eq!(lines[1], "fghij");
}

#[test]
fn title_and_pty_callbacks() {
    let title_changed = Arc::new(Mutex::new(false));
    let pty_out: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));

    let tc = title_changed.clone();
    let po = pty_out.clone();
    let callbacks = Callbacks {
        on_pty_write: Some(Box::new(move |bytes| po.lock().unwrap().extend_from_slice(bytes))),
        on_title_changed: Some(Box::new(move || *tc.lock().unwrap() = true)),
        ..Default::default()
    };
    let mut term = Terminal::new(80, 24, 0, callbacks).unwrap();

    term.vt_write(b"\x1b]2;my title\x07");
    assert!(*title_changed.lock().unwrap());
    assert_eq!(term.title().as_deref(), Some("my title"));

    // DSR cursor position query must produce a pty response.
    term.vt_write(b"\x1b[6n");
    assert!(!pty_out.lock().unwrap().is_empty());
}

#[test]
fn default_colors_answer_osc_queries() {
    let pty_out: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));

    let po = pty_out.clone();
    let callbacks = Callbacks {
        on_pty_write: Some(Box::new(move |bytes| po.lock().unwrap().extend_from_slice(bytes))),
        ..Default::default()
    };
    let mut term = Terminal::new(80, 24, 0, callbacks).unwrap();

    term.vt_write(b"\x1b]11;?\x07");
    assert!(pty_out.lock().unwrap().is_empty());

    term.set_default_colors(None, Some(Rgb { r: 0x13, g: 0x14, b: 0x15 }));
    term.vt_write(b"\x1b]11;?\x07");
    assert_eq!(&*pty_out.lock().unwrap(), b"\x1b]11;rgb:1313/1414/1515\x07");

    pty_out.lock().unwrap().clear();
    term.set_default_colors(Some(Rgb { r: 0x01, g: 0x02, b: 0x03 }), None);
    term.vt_write(b"\x1b]10;?\x07");
    assert_eq!(&*pty_out.lock().unwrap(), b"\x1b]10;rgb:0101/0202/0303\x07");

    pty_out.lock().unwrap().clear();
    term.vt_write(b"\x1b]11;rgb:20/40/60\x07");
    term.vt_write(b"\x1b]11;?\x07");
    assert_eq!(&*pty_out.lock().unwrap(), b"\x1b]11;rgb:2020/4040/6060\x07");
}

#[test]
fn alt_screen_and_modes() {
    let mut term = Terminal::new(80, 24, 0, Callbacks::default()).unwrap();
    assert_eq!(term.active_screen(), Screen::Primary);
    term.vt_write(b"\x1b[?1049h");
    assert_eq!(term.active_screen(), Screen::Alternate);
    assert!(!term.mouse_tracking());
    term.vt_write(b"\x1b[?1000h");
    assert!(term.mouse_tracking());
}

#[test]
fn mouse_wheel_tracking_only_for_consuming_modes() {
    let mut term = Terminal::new(80, 24, 0, Callbacks::default()).unwrap();

    // No mouse mode: wheel events fall through to the host.
    assert!(!term.mouse_wheel_tracking());

    // Mode 1000 (normal/click-only, e.g. Claude Code) and X10 mode 9 do
    // not report wheel motion, so the host must keep alternate-scroll.
    term.vt_write(b"\x1b[?1000h");
    assert!(term.mouse_tracking());
    assert!(!term.mouse_wheel_tracking());
    term.vt_write(b"\x1b[?1000l\x1b[?9h");
    assert!(term.mouse_tracking());
    assert!(!term.mouse_wheel_tracking());

    // Mode 1002 (button-event) consumes the wheel.
    term.vt_write(b"\x1b[?9l\x1b[?1002h");
    assert!(term.mouse_wheel_tracking());
    assert!(term.mouse_tracking());

    // Mode 1003 (any-event) consumes the wheel too.
    term.vt_write(b"\x1b[?1002l\x1b[?1003h");
    assert!(term.mouse_wheel_tracking());

    // Off again: wheel falls through to the host.
    term.vt_write(b"\x1b[?1003l");
    assert!(!term.mouse_wheel_tracking());
}

#[test]
fn plain_text_dump() {
    let mut term = Terminal::new(40, 5, 0, Callbacks::default()).unwrap();
    term.vt_write(b"alpha\r\nbeta");
    let text = term.plain_text().unwrap();
    assert!(text.contains("alpha"), "dump was {text:?}");
    assert!(text.contains("beta"));
}

#[test]
fn selection_text_extracts_range() {
    let mut term = Terminal::new(40, 5, 0, Callbacks::default()).unwrap();
    term.vt_write(b"hello world\r\nsecond line");
    // "world" on row 0, columns 6..=10.
    let text = term.selection_text((6, 0), (10, 0)).unwrap();
    assert_eq!(text.trim_end(), "world");
    // Multi-row selection spans the line break.
    let text = term.selection_text((6, 0), (5, 1)).unwrap();
    assert!(text.contains("world"), "{text:?}");
    assert!(text.contains("second"), "{text:?}");
    // Out-of-bounds endpoint is None, not a panic.
    assert!(term.selection_text((0, 0), (0, 200)).is_none());
}

#[test]
fn selection_text_absolute_preserves_soft_wraps() {
    let mut term = Terminal::new(10, 3, 1000, Callbacks::default()).unwrap();
    term.vt_write(b"abcdefghijklmno");

    let text = term.selection_text_absolute((0, 0), (4, 1)).unwrap();
    assert_eq!(text.trim_end(), "abcdefghijklmno");
}

#[test]
fn selection_text_absolute_spans_scrolled_out_rows() {
    let mut term = Terminal::new(20, 3, 1000, Callbacks::default()).unwrap();
    for i in 0..8 {
        term.vt_write(format!("line{i:02}\r\n").as_bytes());
    }
    let sb = term.scrollbar().unwrap();
    assert!(sb.scrolled_back() || sb.offset > 0, "{sb:?}");

    let text = term.selection_text_absolute((0, 0), (5, 1)).unwrap();
    assert!(text.contains("line00"), "{text:?}");
    assert!(text.contains("line01"), "{text:?}");
}

#[test]
fn scrollbar_tracks_scrollback() {
    let mut term = Terminal::new(20, 4, 1000, Callbacks::default()).unwrap();
    for i in 0..20 {
        term.vt_write(format!("line{i}\r\n").as_bytes());
    }
    let sb = term.scrollbar().unwrap();
    assert_eq!(sb.len, 4);
    assert!(sb.total > sb.len, "{sb:?}");
    assert!(!sb.scrolled_back(), "{sb:?}");
    term.scroll_delta(-5);
    let sb = term.scrollbar().unwrap();
    assert!(sb.scrolled_back(), "{sb:?}");
}

#[test]
fn wide_chars_have_spacer_cells() {
    let mut term = Terminal::new(10, 2, 0, Callbacks::default()).unwrap();
    term.vt_write("世界".as_bytes());
    let mut rs = RenderState::new().unwrap();
    rs.update(&mut term).unwrap();
    rs.walk_rows(|row, _, cells| {
        if row == 0 {
            assert_eq!(cells[0].text, "世");
            assert_eq!(cells[1].text, "");
            assert_eq!(cells[2].text, "界");
        }
    })
    .unwrap();
}

#[test]
fn cell_colors_preserve_palette_specs() {
    let mut term = Terminal::new(10, 2, 0, Callbacks::default()).unwrap();
    term.vt_write(b"\x1b[31mA\x1b[38;5;196mB\x1b[48;5;236m \x1b[38;2;1;2;3mC\x1b[0m");

    let rows = snapshot_cells(&mut term);
    let row = &rows[0];
    assert_eq!(row[0].text, "A");
    assert_eq!(row[0].fg, ColorSpec::Palette(1));
    assert_eq!(row[0].bg, ColorSpec::Default);
    assert_eq!(row[1].text, "B");
    assert_eq!(row[1].fg, ColorSpec::Palette(196));
    assert_eq!(row[1].bg, ColorSpec::Default);
    assert_eq!(row[2].text, " ");
    assert_eq!(row[2].fg, ColorSpec::Palette(196));
    assert_eq!(row[2].bg, ColorSpec::Palette(236));
    assert_eq!(row[3].text, "C");
    assert_eq!(row[3].fg, ColorSpec::Rgb(Rgb { r: 1, g: 2, b: 3 }));
    assert_eq!(row[3].bg, ColorSpec::Palette(236));
    assert_eq!(row[4].fg, ColorSpec::Default);
    assert_eq!(row[4].bg, ColorSpec::Default);
}

#[test]
fn erased_cells_preserve_indexed_and_rgb_background_specs() {
    let mut indexed = Terminal::new(5, 1, 0, Callbacks::default()).unwrap();
    indexed.vt_write(b"\x1b[48;5;100m\x1b[K");
    let rows = snapshot_cells(&mut indexed);
    assert!(rows[0].iter().all(|cell| cell.text.is_empty()));
    assert!(rows[0].iter().all(|cell| cell.bg == ColorSpec::Palette(100)));

    let mut rgb = Terminal::new(5, 1, 0, Callbacks::default()).unwrap();
    rgb.vt_write(b"\x1b[48;2;1;2;3m\x1b[K");
    let rows = snapshot_cells(&mut rgb);
    assert!(rows[0].iter().all(|cell| cell.text.is_empty()));
    assert!(rows[0].iter().all(|cell| cell.bg == ColorSpec::Rgb(Rgb { r: 1, g: 2, b: 3 })));
}

#[test]
fn render_state_reports_palette_overrides() {
    let mut term = Terminal::new(5, 1, 0, Callbacks::default()).unwrap();
    term.vt_write(b"\x1b]4;1;#010203\x07");

    let mut rs = RenderState::new().unwrap();
    rs.update(&mut term).unwrap();
    assert!(rs.palette_overridden(1));
    assert_eq!(rs.palette_color(1), Rgb { r: 1, g: 2, b: 3 });
    assert!(!rs.palette_overridden(2));
}

#[test]
fn max_scrollback_retains_exact_line_count_not_bytes() {
    // Regression test for the upstream libghostty-vt bug where `max_scrollback = 10_000`
    // was treated as 10,000 *bytes* (~250 rows) instead of 10,000 lines.
    let mut term = Terminal::new(80, 4, 10_000, Callbacks::default()).unwrap();
    for i in 0..10_003 {
        term.vt_write(format!("row-{i:05}-padding-to-exceed-old-10kb-byte-cap\r\n").as_bytes());
    }
    assert_eq!(term.scrollback_rows(), 10_000);
    let sb = term.scrollbar().unwrap();
    assert_eq!(sb.total, 10_004);
    let oldest = term.selection_text_absolute((0, 0), (8, 0)).unwrap();
    assert_eq!(oldest, "row-00000");

    // Writing one more newline evicts exactly 1 line (`row-00000` -> `row-00001`).
    term.vt_write(b"row-10003\r\n");
    assert_eq!(term.scrollback_rows(), 10_000);
    let oldest = term.selection_text_absolute((0, 0), (8, 0)).unwrap();
    assert_eq!(oldest, "row-00001");
}

#[test]
fn osc7_tracks_live_working_directory_and_decodes_file_urls() {
    // Regression test for the upstream libghostty-vt `.report_pwd => {}` no-op bug.
    let mut term = Terminal::new(80, 24, 100, Callbacks::default()).unwrap();
    assert_eq!(term.pwd(), None);

    // Streaming split across two `vt_write` chunks + percent-encoded space & UTF-8.
    term.vt_write(b"\x1b]7;file://cachyos/mnt/GAMES_SSD/my%20");
    assert_eq!(term.pwd(), None);
    term.vt_write(b"dir/caf%C3%A9\x1b\\");
    assert_eq!(term.pwd().as_deref(), Some("/mnt/GAMES_SSD/my dir/café"));

    // BEL-terminated update.
    term.vt_write(b"\x1b]7;file://localhost/tmp/work\x07");
    assert_eq!(term.pwd().as_deref(), Some("/tmp/work"));

    // Empty OSC 7 clears pwd.
    term.vt_write(b"\x1b]7;\x07");
    assert_eq!(term.pwd(), None);
}

#[test]
fn resize_to_zero_or_one_column_with_wide_chars_does_not_hang() {
    let mut term = Terminal::new(10, 4, 100, Callbacks::default()).unwrap();
    term.vt_write("世界你好".as_bytes());
    term.resize(0, 0, 8, 16).unwrap();
    assert_eq!(term.cols(), 1);
    assert_eq!(term.rows(), 1);
    let rows = snapshot_cells(&mut term);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].len(), 1);
}

#[test]
fn sync_output_mode_2026_buffers_until_esu_or_replay() {
    let mut term = Terminal::new(20, 3, 100, Callbacks::default()).unwrap();
    term.vt_write(b"before");
    assert_eq!(term.plain_text().unwrap(), "before");

    // Begin synchronized update (`?2026h`): frame mutations stay buffered.
    term.vt_write(b"\x1b[?2026h\r\x1b[Kpartial-frame");
    assert!(term.mode(2026, false));
    assert_eq!(term.plain_text().unwrap(), "before");

    // End synchronized update (`?2026l`): frame applies atomically.
    term.vt_write(b"\r\x1b[Kfinal-frame\x1b[?2026l");
    assert!(!term.mode(2026, false));
    assert_eq!(term.plain_text().unwrap(), "final-frame");
}

#[test]
fn vt_replay_round_trips_scrollback_styles_modes_pwd_and_cursor() {
    let mut src = Terminal::new(12, 4, 200, Callbacks::default()).unwrap();
    src.vt_write(b"\x1b]2;replay title\x07");
    src.vt_write(b"\x1b]7;file://host/home/matt/my%20project\x07");
    src.vt_write(b"\x1b]4;2;rgb:11/22/33\x07");
    for i in 0..8 {
        src.vt_write(format!("hist-{i:02}\r\n").as_bytes());
    }
    // Soft-wrapped line (15 chars on 12 cols) + styled blink/palette/RGB + erased bg suffix.
    src.vt_write(b"0123456789abcde\r\n");
    src.vt_write(b"\x1b[1;5;38;5;196;48;2;4;5;6mX \x1b[0m\x1b[48;5;100m\x1b[K");
    // Enable Kitty keyboard flags (1 | 8 = 9), bracketed paste, SGR mouse, bar cursor, move cursor.
    src.vt_write(b"\x1b[>9u\x1b[?2004h\x1b[?1002h\x1b[?1006h\x1b[6 q\x1b[2;4H");

    let replay = src.vt_replay().unwrap();

    let mut dst = Terminal::new(12, 4, 200, Callbacks::default()).unwrap();
    dst.vt_write(&replay);

    assert_eq!(dst.plain_text().unwrap(), src.plain_text().unwrap());
    assert_eq!(dst.plain_text_unwrapped().unwrap(), src.plain_text_unwrapped().unwrap());
    assert_eq!(dst.scrollback_rows(), src.scrollback_rows());
    assert_eq!(dst.title(), src.title());
    assert_eq!(dst.pwd(), src.pwd());
    assert!(dst.mode(2004, false));
    assert!(dst.mode(1002, false));
    assert!(dst.mode(1006, false));

    let src_cells = snapshot_cells(&mut src);
    let dst_cells = snapshot_cells(&mut dst);
    for (r, (s_row, d_row)) in src_cells.iter().zip(dst_cells.iter()).enumerate() {
        for (c, (sc, dc)) in s_row.iter().zip(d_row.iter()).enumerate() {
            assert_eq!(sc.text, dc.text, "text mismatch at ({r}, {c})");
            assert_eq!(sc.fg, dc.fg, "fg mismatch at ({r}, {c})");
            assert_eq!(sc.bg, dc.bg, "bg mismatch at ({r}, {c})");
            assert_eq!(sc.bold, dc.bold, "bold mismatch at ({r}, {c})");
            assert_eq!(sc.blink, dc.blink, "blink mismatch at ({r}, {c})");
        }
    }

    let mut rs = RenderState::new().unwrap();
    rs.update(&mut dst).unwrap();
    assert!(rs.palette_overridden(2));
    assert_eq!(rs.palette_color(2), Rgb { r: 0x11, g: 0x22, b: 0x33 });
    let cur = rs.cursor().expect("cursor visible");
    assert_eq!((cur.x, cur.y), (3, 1));
    assert_eq!(cur.shape, CursorShape::Bar);
    assert!(!cur.blinking);

    // Kitty keyboard state also survived `vt_replay` (`Shift+Enter` -> `\x1b[13;2u`).
    let mut enc = KeyEncoder::new().unwrap();
    enc.sync_from_terminal(&dst);
    let mut encoded = Vec::new();
    enc.encode(
        &KeyInput { key: Key::Enter, mods: Mods::SHIFT, action: Some(KeyAction::Press), ..Default::default() },
        &mut encoded,
    )
    .unwrap();
    assert_eq!(encoded, b"\x1b[13;2u");
}

fn new_pty_capture_terminal(
    cols: u16,
    rows: u16,
    scrollback: usize,
) -> (Terminal, Arc<Mutex<Vec<u8>>>) {
    let pty_out: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let po = pty_out.clone();
    let callbacks = Callbacks {
        on_pty_write: Some(Box::new(move |bytes| po.lock().unwrap().extend_from_slice(bytes))),
        ..Default::default()
    };
    let term = Terminal::new(cols, rows, scrollback, callbacks).unwrap();
    (term, pty_out)
}

fn take_pty_out(pty_out: &Arc<Mutex<Vec<u8>>>) -> Vec<u8> {
    let mut guard = pty_out.lock().unwrap();
    std::mem::take(&mut *guard)
}

#[test]
fn vt_replay_does_not_mutate_active_sync_mode_2026() {
    let mut src = Terminal::new(20, 3, 100, Callbacks::default()).unwrap();
    src.vt_write(b"before");
    src.vt_write(b"\x1b[?2026h\r\x1b[Kpartial-frame");

    assert!(src.mode(2026, false));
    assert_eq!(src.plain_text().unwrap(), "before");

    let replay = src.vt_replay().unwrap();

    // `vt_replay` must not commit the buffered partial frame or clear `?2026`.
    assert!(src.mode(2026, false));
    assert_eq!(src.plain_text().unwrap(), "before");

    let mut dst = Terminal::new(20, 3, 100, Callbacks::default()).unwrap();
    dst.vt_write(&replay);
    assert!(!dst.mode(2026, false));
    assert_eq!(dst.plain_text().unwrap(), "before");

    src.vt_write(b"\r\x1b[Kfinal-frame\x1b[?2026l");
    assert!(!src.mode(2026, false));
    assert_eq!(src.plain_text().unwrap(), "final-frame");
}

#[test]
fn deccolm_is_gated_by_dec_mode_40() {
    let (mut term, pty_out) = new_pty_capture_terminal(20, 5, 100);

    // Without `?40h`, `?3h` and `?3l` must be complete no-ops preserving text,
    // scroll region, and cursor position.
    term.vt_write(b"keep-me\x1b[2;4r\x1b[3;5H");
    term.vt_write(b"\x1b[?3h\x1b[?3l");

    assert!(!term.mode(40, false));
    assert!(!term.mode(3, false));
    assert_eq!(term.plain_text().unwrap(), "keep-me");

    // Cursor position remained (3, 5) (1-based).
    let _ = take_pty_out(&pty_out);
    term.vt_write(b"\x1b[6n");
    assert_eq!(take_pty_out(&pty_out), b"\x1b[3;5R");

    // Scroll region `[2;4r` remained intact (with DECOM, row 1 maps to screen row 2).
    term.vt_write(b"\x1b[?6h\x1b[1;1H\x1b[?6l\x1b[6n");
    assert_eq!(take_pty_out(&pty_out), b"\x1b[2;1R");

    // DECRPM reports both ?40 and ?3 as reset (`2`).
    term.vt_write(b"\x1b[?40$p\x1b[?3$p");
    assert_eq!(take_pty_out(&pty_out), b"\x1b[?40;2$y\x1b[?3;2$y");

    // Enable mode 40 (`?40h`) and trigger DECCOLM (`?3h`): clears grid, resets
    // scroll region to full height, and homes cursor to `(0, 0)` while keeping
    // logical pane width owned by Mux/Resize.
    term.vt_write(b"\x1b[?40h\x1b[?3h");
    assert!(term.mode(40, false));
    assert!(term.mode(3, false));
    assert_eq!(term.cols(), 20);
    assert_eq!(term.plain_text().unwrap(), "");

    let _ = take_pty_out(&pty_out);
    term.vt_write(b"\x1b[6n");
    assert_eq!(take_pty_out(&pty_out), b"\x1b[1;1R");

    term.vt_write(b"\x1b[?40$p\x1b[?3$p");
    assert_eq!(take_pty_out(&pty_out), b"\x1b[?40;1$y\x1b[?3;1$y");

    // Scroll region was reset to full height (with DECOM, row 1 maps to screen row 1).
    term.vt_write(b"\x1b[?6h\x1b[1;1H\x1b[?6l\x1b[6n");
    assert_eq!(take_pty_out(&pty_out), b"\x1b[1;1R");

    // Post-DECCOLM text and scroll region must survive `vt_replay` (because
    // `vt_replay` emits `?40h` and `?3h` BEFORE Step 5 row painting and Step 7 DECSTBM).
    term.vt_write(b"after-deccolm\x1b[2;3r\x1b[2;4H");
    let replay = term.vt_replay().unwrap();

    let (mut dst, dst_pty) = new_pty_capture_terminal(20, 5, 100);
    dst.vt_write(&replay);
    assert!(dst.mode(40, false));
    assert!(dst.mode(3, false));
    assert_eq!(dst.plain_text().unwrap(), "after-deccolm");

    let _ = take_pty_out(&dst_pty);
    dst.vt_write(b"\x1b[6n");
    assert_eq!(take_pty_out(&dst_pty), b"\x1b[2;4R");

    dst.vt_write(b"\x1b[?6h\x1b[1;1H\x1b[?6l\x1b[6n");
    assert_eq!(take_pty_out(&dst_pty), b"\x1b[2;1R");

    // Unsetting `?3l` while `?40h` is active clears mode 3 while keeping mode 40.
    dst.vt_write(b"\x1b[?3l");
    assert!(dst.mode(40, false));
    assert!(!dst.mode(3, false));
}

#[test]
fn declrmm_reports_not_recognized_and_replay_uses_decstbm_only() {
    let (mut term, pty_out) = new_pty_capture_terminal(20, 6, 100);

    term.vt_write(b"\x1b[?69$p");
    assert_eq!(take_pty_out(&pty_out), b"\x1b[?69;0$y");

    term.vt_write(b"\x1b[?69h");
    assert!(!term.mode(69, false));
    term.vt_write(b"\x1b[?69$p");
    assert_eq!(take_pty_out(&pty_out), b"\x1b[?69;0$y");

    // `CSI s` unconditionally maps to SCOSC (save cursor), not DECSLRM.
    term.vt_write(b"\x1b[4;3H\x1b[s\x1b[1;1H\x1b[u\x1b[6n");
    assert_eq!(take_pty_out(&pty_out), b"\x1b[4;3R");

    // Vertical DECSTBM round-trips through `vt_replay`.
    term.vt_write(b"\x1b[2;4r");
    let replay = term.vt_replay().unwrap();
    let replay_str = String::from_utf8_lossy(&replay);
    assert!(replay_str.contains("\x1b[2;4r"), "missing DECSTBM in replay: {replay_str:?}");
    assert!(!replay_str.contains("?69"), "unexpected ?69 in replay: {replay_str:?}");

    let (mut dst, dst_pty) = new_pty_capture_terminal(20, 6, 100);
    dst.vt_write(&replay);
    dst.vt_write(b"\x1b[?6h\x1b[1;1H\x1b[?6l\x1b[6n");
    assert_eq!(take_pty_out(&dst_pty), b"\x1b[2;1R");
}

#[test]
fn query_response_policy_table() {
    let (mut term, pty_out) = new_pty_capture_terminal(40, 10, 100);

    // 1. DA1 (`CSI c`, `CSI 0 c`, `ESC Z`) -> `\x1b[?6c`
    for seq in [b"\x1b[c".as_slice(), b"\x1b[0c", b"\x1bZ"] {
        term.vt_write(seq);
        assert_eq!(take_pty_out(&pty_out), b"\x1b[?6c");
    }

    // 2. DA2 (`CSI > c`, `CSI > 0 c`) -> `\x1b[>0;<ver>;1c`
    for seq in [b"\x1b[>c".as_slice(), b"\x1b[>0c"] {
        term.vt_write(seq);
        let reply = take_pty_out(&pty_out);
        let reply_str = std::str::from_utf8(&reply).expect("valid utf8 DA2");
        assert!(reply_str.starts_with("\x1b[>0;"), "unexpected DA2 reply: {reply_str:?}");
        assert!(reply_str.ends_with(";1c"), "unexpected DA2 reply: {reply_str:?}");
        let ver_part = &reply_str[5..reply_str.len() - 3];
        assert!(!ver_part.is_empty() && ver_part.bytes().all(|b| b.is_ascii_digit()));
    }

    // 3. DA3 (`CSI = c`, `CSI = 0 c`) -> no reply
    term.vt_write(b"\x1b[=c\x1b[=0c");
    assert!(take_pty_out(&pty_out).is_empty());

    // 4. XTVERSION (`CSI > q`, `CSI > 0 q`) -> no reply
    term.vt_write(b"\x1b[>q\x1b[>0q");
    assert!(take_pty_out(&pty_out).is_empty());

    // 5. Kitty APC graphics (`\x1b_G...\x1b\\`) -> no reply and clean grid
    term.vt_write(b"clean");
    term.vt_write(b"\x1b_Gi=1,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
    assert!(take_pty_out(&pty_out).is_empty());
    assert_eq!(term.plain_text().unwrap(), "clean");

    // 6. OSC 52 store and `?` query -> no reply
    term.vt_write(b"\x1b]52;c;aGVsbG8=\x07");
    assert!(take_pty_out(&pty_out).is_empty());
    term.vt_write(b"\x1b]52;c;?\x07");
    assert!(take_pty_out(&pty_out).is_empty());
}

#[test]
fn osc52_store_invokes_callback_and_query_is_ignored() {
    let copied: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let pty_out: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let cp = copied.clone();
    let po = pty_out.clone();
    let callbacks = Callbacks {
        on_pty_write: Some(Box::new(move |bytes| po.lock().unwrap().extend_from_slice(bytes))),
        on_clipboard_store: Some(Box::new(move |text| cp.lock().unwrap().push(text.to_string()))),
        ..Default::default()
    };
    let mut term = Terminal::new(80, 24, 0, callbacks).unwrap();

    // BEL-terminated OSC 52 store -> callback fires, no PTY reply
    term.vt_write(b"\x1b]52;c;aGVsbG8=\x07");
    // ST-terminated OSC 52 store -> callback fires, no PTY reply
    term.vt_write(b"\x1b]52;c;d29ybGQ=\x1b\\");
    assert_eq!(copied.lock().unwrap().as_slice(), &["hello", "world"]);
    assert!(pty_out.lock().unwrap().is_empty());

    // OSC 52 query (`?`) -> denied (no callback, no PTY reply)
    term.vt_write(b"\x1b]52;c;?\x07");
    assert_eq!(copied.lock().unwrap().len(), 2);
    assert!(pty_out.lock().unwrap().is_empty());
}

#[test]
fn vt_replay_preserves_alt_screen() {
    let mut src = Terminal::new(20, 5, 100, Callbacks::default()).unwrap();
    src.vt_write(b"primary-line");
    src.vt_write(b"\x1b[?1049h\x1b[?1000h\x1b[2;3Halt-line");
    assert_eq!(src.active_screen(), Screen::Alternate);

    let replay = src.vt_replay().unwrap();
    let mut dst = Terminal::new(20, 5, 100, Callbacks::default()).unwrap();
    dst.vt_write(&replay);

    assert_eq!(dst.active_screen(), Screen::Alternate);
    assert_eq!(dst.plain_text().unwrap(), src.plain_text().unwrap());
    assert!(dst.mode(1000, false));

    let mut rs_src = RenderState::new().unwrap();
    rs_src.update(&mut src).unwrap();
    let mut rs_dst = RenderState::new().unwrap();
    rs_dst.update(&mut dst).unwrap();
    let c_src = rs_src.cursor().unwrap();
    let c_dst = rs_dst.cursor().unwrap();
    assert_eq!((c_dst.x, c_dst.y), (c_src.x, c_src.y));

    // Source primary screen remained untouched.
    src.vt_write(b"\x1b[?1049l");
    assert_eq!(src.active_screen(), Screen::Primary);
    assert_eq!(src.plain_text().unwrap(), "primary-line");
}

#[test]
fn vt_replay_preserves_osc8_hyperlinks_on_cells_and_cursor_template() {
    let mut src = Terminal::new(40, 4, 100, Callbacks::default()).unwrap();
    src.vt_write(
        b"\x1b]8;id=link1;https://example.com\x07click\x1b]8;;\x07 plain \x1b]8;id=open1;https://open.example.org\x07",
    );

    let replay = src.vt_replay().unwrap();
    let replay_str = String::from_utf8_lossy(&replay);
    assert!(replay_str.contains("\x1b]8;id=link1;https://example.com\x1b\\"));
    assert!(replay_str.contains("\x1b]8;id=open1;https://open.example.org\x1b\\"));

    let mut dst = Terminal::new(40, 4, 100, Callbacks::default()).unwrap();
    dst.vt_write(&replay);

    // Subsequent writes inherit the open hyperlink on the cursor template.
    src.vt_write(b"tail");
    dst.vt_write(b"tail");
    assert_eq!(dst.plain_text().unwrap(), src.plain_text().unwrap());
    assert_eq!(dst.vt_replay().unwrap(), src.vt_replay().unwrap());
}

#[test]
fn vt_replay_preserves_wide_char_at_wrap_boundary() {
    let mut src = Terminal::new(5, 4, 100, Callbacks::default()).unwrap();
    // Row 0: "abcd" + LEADING_WIDE_CHAR_SPACER at col 4 -> Row 1: "世ef"
    // Row 2: "a" + CUF 3 + LEADING_WIDE_CHAR_SPACER at col 4 -> Row 3: "界gh"
    src.vt_write("abcd世ef\r\na\x1b[3C界gh".as_bytes());

    let replay = src.vt_replay().unwrap();
    let mut dst = Terminal::new(5, 4, 100, Callbacks::default()).unwrap();
    dst.vt_write(&replay);

    assert_eq!(dst.plain_text().unwrap(), src.plain_text().unwrap());
    assert_eq!(dst.plain_text_unwrapped().unwrap(), src.plain_text_unwrapped().unwrap());

    let src_cells = snapshot_cells(&mut src);
    let dst_cells = snapshot_cells(&mut dst);
    for (r, (sr, dr)) in src_cells.iter().zip(dst_cells.iter()).enumerate() {
        for (c, (sc, dc)) in sr.iter().zip(dr.iter()).enumerate() {
            assert_eq!(sc.text, dc.text, "cell text mismatch at ({r}, {c})");
        }
    }
}

#[test]
fn vt_replay_preserves_decstbm_and_decom_cursor_position() {
    let (mut src, src_pty) = new_pty_capture_terminal(20, 6, 100);
    src.vt_write(b"row1\r\nrow2\r\nrow3\r\nrow4\r\nrow5\r\nrow6");
    src.vt_write(b"\x1b[2;4r\x1b[?6h\x1b[2;5H");
    assert!(src.mode(6, false));

    let _ = take_pty_out(&src_pty);
    src.vt_write(b"\x1b[6n");
    let expected_dsr = take_pty_out(&src_pty);
    // With `DECSTBM` `[2;4r` and `DECOM` (`?6h`), relative `(2, 5)` lands at screen `(3, 5)`.
    assert_eq!(expected_dsr, b"\x1b[3;5R");

    let replay = src.vt_replay().unwrap();
    let (mut dst, dst_pty) = new_pty_capture_terminal(20, 6, 100);
    dst.vt_write(&replay);

    assert!(dst.mode(6, false));
    let _ = take_pty_out(&dst_pty);
    dst.vt_write(b"\x1b[6n");
    assert_eq!(take_pty_out(&dst_pty), expected_dsr);

    // Scrolling inside DECSTBM [2;4r leaves row 1 and row 5 intact.
    dst.vt_write(b"\x1b[3;1H\r\n");
    let text = dst.plain_text().unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "row1");
    assert_eq!(lines[4], "row5");
}

#[test]
fn vt_replay_preserves_charsets_and_active_shift() {
    // Exercise G0 (`\x1b(0`), G1 (`\x1b)0` + `\x0e`), and G2 (`\x1b*0` + `\x1bn`) / G3 (`\x1b+0` + `\x1bo`).
    let mut src = Terminal::new(20, 4, 100, Callbacks::default()).unwrap();
    src.vt_write(b"\x1b(0q\x1b)0\x0ex");

    let replay = src.vt_replay().unwrap();
    let mut dst = Terminal::new(20, 4, 100, Callbacks::default()).unwrap();
    dst.vt_write(&replay);
    assert_eq!(dst.plain_text().unwrap(), src.plain_text().unwrap());

    // G1 remains active in `dst`, so writing `q` still renders DEC line-drawing `─`.
    src.vt_write(b"q");
    dst.vt_write(b"q");
    assert_eq!(dst.plain_text().unwrap(), src.plain_text().unwrap());
    assert_eq!(dst.plain_text().unwrap(), "─│─");

    // Also test G2 (`\x1bn`) and G3 (`\x1bo`) active shifts.
    for (setup, ch) in [
        (b"\x1b*0\x1bn".as_slice(), b"q".as_slice()),
        (b"\x1b+0\x1bo".as_slice(), b"x".as_slice()),
    ] {
        let mut s = Terminal::new(10, 2, 10, Callbacks::default()).unwrap();
        s.vt_write(setup);
        let r = s.vt_replay().unwrap();
        let mut d = Terminal::new(10, 2, 10, Callbacks::default()).unwrap();
        d.vt_write(&r);
        s.vt_write(ch);
        d.vt_write(ch);
        assert_eq!(d.plain_text().unwrap(), s.plain_text().unwrap());
    }
}

#[test]
fn vt_replay_preserves_custom_tabstops() {
    let mut src = Terminal::new(30, 4, 100, Callbacks::default()).unwrap();
    src.vt_write(b"\x1b[3g\x1b[1;5H\x1bH\x1b[1;11H\x1bH\x1b[1;1Ha\tb\tc");

    let replay = src.vt_replay().unwrap();
    let mut dst = Terminal::new(30, 4, 100, Callbacks::default()).unwrap();
    dst.vt_write(&replay);

    // Pre-replay visual alignment at custom tabstop columns (0, 4, 10) survived.
    let pre_cells = snapshot_cells(&mut dst);
    assert_eq!(pre_cells[0][0].text, "a");
    assert_eq!(pre_cells[0][4].text, "b");
    assert_eq!(pre_cells[0][10].text, "c");

    // Post-replay `\t` lands on the preserved custom stops (col 4 and col 10).
    src.vt_write(b"\x1b[2;1Hx\ty\tz");
    dst.vt_write(b"\x1b[2;1Hx\ty\tz");
    assert_eq!(dst.selection_text((0, 1), (11, 1)), src.selection_text((0, 1), (11, 1)));
    assert_eq!(dst.selection_text((0, 1), (11, 1)).as_deref(), Some("x\ty\tz"));

    let cells = snapshot_cells(&mut dst);
    assert_eq!(cells[1][0].text, "x");
    assert_eq!(cells[1][4].text, "y");
    assert_eq!(cells[1][10].text, "z");
}

#[test]
fn vt_replay_preserves_osc10_11_12_dynamic_colors() {
    let mut src = Terminal::new(20, 4, 100, Callbacks::default()).unwrap();
    src.vt_write(b"\x1b]10;rgb:11/22/33\x07\x1b]11;rgb:44/55/66\x07\x1b]12;rgb:aa/bb/cc\x07");

    let replay = src.vt_replay().unwrap();
    let (mut dst, dst_pty) = new_pty_capture_terminal(20, 4, 100);
    dst.vt_write(&replay);

    let _ = take_pty_out(&dst_pty);
    dst.vt_write(b"\x1b]10;?\x07\x1b]11;?\x07\x1b]12;?\x07");
    assert_eq!(
        take_pty_out(&dst_pty),
        b"\x1b]10;rgb:1111/2222/3333\x07\x1b]11;rgb:4444/5555/6666\x07\x1b]12;rgb:aaaa/bbbb/cccc\x07"
    );
}

#[test]
fn vt_replay_round_trips_one_column_terminal() {
    let mut src = Terminal::new(1, 4, 100, Callbacks::default()).unwrap();
    src.vt_write(b"a\r\nb\r\n\x1b[31mc\x1b[0m\r\nd\r\ne\r\nf\x1b[3;1H");

    let replay = src.vt_replay().unwrap();
    let mut dst = Terminal::new(1, 4, 100, Callbacks::default()).unwrap();
    dst.vt_write(&replay);

    assert_eq!(dst.cols(), 1);
    assert_eq!(dst.rows(), 4);
    assert_eq!(dst.scrollback_rows(), src.scrollback_rows());
    assert_eq!(dst.plain_text().unwrap(), src.plain_text().unwrap());

    let src_cells = snapshot_cells(&mut src);
    let dst_cells = snapshot_cells(&mut dst);
    for (r, (sr, dr)) in src_cells.iter().zip(dst_cells.iter()).enumerate() {
        assert_eq!(sr.len(), 1);
        assert_eq!(dr.len(), 1);
        assert_eq!(sr[0].text, dr[0].text, "1-col text mismatch at row {r}");
        assert_eq!(sr[0].fg, dr[0].fg, "1-col fg mismatch at row {r}");
    }

    let mut rs_src = RenderState::new().unwrap();
    rs_src.update(&mut src).unwrap();
    let mut rs_dst = RenderState::new().unwrap();
    rs_dst.update(&mut dst).unwrap();
    assert_eq!(rs_dst.cursor().map(|c| (c.x, c.y)), rs_src.cursor().map(|c| (c.x, c.y)));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn measure_10k_scrollback_memory_footprint() {
    fn proc_status_kib(key: &str) -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").expect("/proc/self/status");
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix(key) {
                let num = rest
                    .trim()
                    .trim_end_matches("kB")
                    .trim()
                    .parse::<u64>()
                    .expect("kB integer");
                return num;
            }
        }
        panic!("missing {key} in /proc/self/status");
    }

    fn measure_batch(cols: u16, rows: u16, count: usize, line_len: usize) {
        let payload_tail: String = std::iter::repeat('x').take(line_len).collect();
        let total_lines = 10_000usize + rows as usize - 1;
        let before_rss = proc_status_kib("VmRSS:");
        let mut terms = Vec::with_capacity(count);
        for _ in 0..count {
            let mut term = Terminal::new(cols, rows, 10_000, Callbacks::default()).unwrap();
            for i in 0..total_lines {
                let line = format!("row-{i:05}-{payload_tail}\r\n");
                term.vt_write(line.as_bytes());
            }
            assert_eq!(term.scrollback_rows(), 10_000);
            terms.push(term);
        }
        std::hint::black_box(&terms);
        let after_rss = proc_status_kib("VmRSS:");
        let hwm = proc_status_kib("VmHWM:");
        let delta_kib = after_rss.saturating_sub(before_rss);
        let per_pane_kib = delta_kib as f64 / count as f64;
        let per_pane_mib = per_pane_kib / 1024.0;
        println!(
            "scrollback_mem {cols}x{rows} (10k lines, {count} panes): VmRSS before={before_rss} KiB after={after_rss} KiB delta={delta_kib} KiB ({per_pane_kib:.1} KiB / {per_pane_mib:.2} MiB per pane), VmHWM={hwm} KiB"
        );
        drop(terms);
    }

    if let Ok(mode) = std::env::var("MTYX_MEM_BENCH") {
        match mode.as_str() {
            "80x24" => measure_batch(80, 24, 10, 50),
            "120x40" => measure_batch(120, 40, 10, 80),
            other => panic!("unknown MTYX_MEM_BENCH={other}"),
        }
        return;
    }

    println!(
        "struct_sizes: Terminal={} B, RenderState={} B, Cell={} B",
        std::mem::size_of::<Terminal>(),
        std::mem::size_of::<RenderState>(),
        std::mem::size_of::<Cell>(),
    );
    let exe = std::env::current_exe().expect("current_exe");
    for dims in ["80x24", "120x40"] {
        let out = std::process::Command::new(&exe)
            .args(["--ignored", "--exact", "measure_10k_scrollback_memory_footprint", "--nocapture"])
            .env("MTYX_MEM_BENCH", dims)
            .output()
            .expect("spawn memory measurement child");
        assert!(out.status.success(), "child {dims} failed: {}", String::from_utf8_lossy(&out.stderr));
        print!("{}", String::from_utf8_lossy(&out.stdout));
    }
}
