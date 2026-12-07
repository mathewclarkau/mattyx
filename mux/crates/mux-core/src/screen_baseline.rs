//! Issue #212: the `wait-for --new-only` match scope.
//!
//! `wait-for` matches its regex against the pane's full plain-text dump —
//! the viewport PLUS every scrollback row still retained — so on a
//! long-lived pane a pattern left behind by a previous turn false-fires the
//! instant the verb starts. `--new-only` restricts the match to output
//! produced AFTER the call began: the daemon snapshots the dump before its
//! first poll and, on every poll, matches only the part of the current dump
//! that is new. [`ScreenBaseline`] is that snapshot.
//!
//! How "new" is decided. The plain formatter emits one line per screen row
//! and only omits the blank rows at the very bottom of the screen, so dump
//! line `i` is screen row `i` ([`ScreenBaseline::capture`] pads the omitted
//! rows back as empty lines up to the history boundary).
//! [`ScreenBaseline::new_output`] returns the suffix of the current dump
//! starting at the first line that no longer matches the snapshot:
//!
//! * Rows above the viewport at capture time are history and are never
//!   rewritten by ordinary output. When they still line up, the first
//!   differing line is the cursor row (the prompt line the shell echoes a
//!   typed command onto), a row a full-screen app repainted, or the first
//!   appended row — all new output, and everything above it is exactly the
//!   pre-verb screen.
//! * History can only shrink: libghostty-vt caps scrollback by bytes and
//!   prunes it a whole page at a time from the top, which shifts every row
//!   down by that page's row count. A mismatch inside the history region is
//!   re-aligned by looking for the smallest shift whose history rows hash to
//!   the same value as the current dump's prefix (O(1) range hashes keep
//!   that linear in the history depth, and it only runs once a shift is
//!   suspected — never on the common unchanged-history poll).
//! * Anything else that rewrites history (a resize that reflows wrapped
//!   rows, a terminal reset, an alternate-screen switch) fits no shift but
//!   the trivial "everything was pruned" one, which compares the dump line
//!   by line against the snapshot's viewport rows and lands on the first
//!   difference — normally row 0, so the whole dump counts as new: a
//!   rewritten screen IS new output, and that is the pre-#212 behaviour for
//!   that poll.
//!
//! Granularity is one row. A pattern that only ever matched the prompt
//! glyph matches as soon as the prompt line is rewritten (the echoed
//! command is new output too); a pattern on an untouched row above the
//! first changed row never matches.

/// Odd multiplier for the per-line rolling hash. Arithmetic wraps (mod
/// 2^64), so no modulus is needed and an odd base is invertible.
const LINE_BASIS: u64 = 0x100_0000_01b3;

/// Snapshot of a pane's full plain-text dump, taken before `wait-for`'s
/// first poll so later polls can tell new output from the pre-verb screen.
#[derive(Debug)]
pub struct ScreenBaseline {
    /// Hash of dump line `i` (= screen row `i`), padded with the
    /// empty-line hash up to `history_rows`.
    lines: Vec<u64>,
    /// `prefix[i]`: rolling hash of `lines[..i]`, so the hash of the line
    /// range `[l, r)` is `prefix[r] - prefix[l] * basis_pow[r - l]`.
    prefix: Vec<u64>,
    /// `basis_pow[i]`: `LINE_BASIS^i`, wrapping.
    basis_pow: Vec<u64>,
    /// Rows above the viewport when captured — the immutable history.
    history_rows: usize,
}

impl ScreenBaseline {
    /// Snapshot `dump` (the full `Terminal::plain_text` of a PTY surface)
    /// taken while the terminal reported `history_rows` rows of scrollback.
    pub fn capture(dump: &str, history_rows: usize) -> Self {
        let mut lines: Vec<u64> = dump_lines(dump).map(line_hash).collect();
        // The dump omits the blank rows at the bottom of the screen; the
        // ones above the history boundary are history too, so pad them
        // back (a blank row formats as an empty line once something is
        // printed below it).
        lines.resize(lines.len().max(history_rows), line_hash(""));
        let mut prefix = Vec::with_capacity(lines.len() + 1);
        prefix.push(0);
        let mut rolling = 0u64;
        for &hash in &lines {
            rolling = rolling.wrapping_mul(LINE_BASIS).wrapping_add(hash);
            prefix.push(rolling);
        }
        let basis_pow = (0..=lines.len())
            .scan(1u64, |power, _| {
                let value = *power;
                *power = power.wrapping_mul(LINE_BASIS);
                Some(value)
            })
            .collect();
        Self { lines, prefix, basis_pow, history_rows }
    }

    /// The part of `dump` produced since the snapshot: the suffix starting
    /// at the first line that differs from the snapshot, or `None` when
    /// nothing new is on screen. `history_rows_now` is the terminal's
    /// current scrollback depth; it only bounds the search for a page
    /// prune.
    pub fn new_output<'a>(&self, dump: &'a str, history_rows_now: usize) -> Option<&'a str> {
        let snapshot_len = self.lines.len();
        let mut current: Vec<u64> = Vec::with_capacity(snapshot_len + 16);
        // Byte offset of each current line's start.
        let mut starts: Vec<usize> = Vec::with_capacity(snapshot_len + 16);
        let mut first_diff = None;
        let mut offset = 0;
        for line in dump_lines(dump) {
            starts.push(offset);
            offset += line.len() + 1;
            let hash = line_hash(line);
            if first_diff.is_none() && self.lines.get(current.len()) != Some(&hash) {
                first_diff = Some(current.len());
            }
            current.push(hash);
        }
        // When every current line matches, new output (if any) starts after
        // the snapshot's last line.
        let mut new_from = first_diff.unwrap_or(snapshot_len.min(current.len()));
        if new_from < self.history_rows {
            // The mismatch is inside what was immutable history, so the
            // history shifted under the wait.
            new_from = self.realign(&current, history_rows_now);
        }
        if new_from >= current.len() {
            return None;
        }
        Some(&dump[starts[new_from]..])
    }

    /// After a history shift, the index of the first current line that is
    /// new or rewritten: for the smallest shift that fits — at least
    /// `history_rows - history_rows_now`, since a prune only ever lowers
    /// the scrollback depth by the rows it removed — the first line at or
    /// past the shifted boundary that differs from its shifted snapshot
    /// counterpart. The full-depth shift has an empty prefix, so it always
    /// fits and degenerates into a plain line-by-line comparison.
    fn realign(&self, current: &[u64], history_rows_now: usize) -> usize {
        let history = self.history_rows;
        let mut prefix = Vec::with_capacity(current.len() + 1);
        prefix.push(0);
        let mut rolling = 0u64;
        for &hash in current {
            rolling = rolling.wrapping_mul(LINE_BASIS).wrapping_add(hash);
            prefix.push(rolling);
        }
        let least_shift = history.saturating_sub(history_rows_now).max(1);
        for shift in least_shift..=history {
            let aligned = history - shift;
            if aligned > current.len() {
                continue;
            }
            let expected = prefix[aligned];
            let actual = self.prefix[history]
                .wrapping_sub(self.prefix[shift].wrapping_mul(self.basis_pow[aligned]));
            if expected != actual {
                continue;
            }
            let limit = (self.lines.len() - shift).min(current.len());
            return current
                .iter()
                .enumerate()
                .take(limit)
                .skip(aligned)
                .find(|(index, &hash)| hash != self.lines[index + shift])
                .map_or(limit, |(index, _)| index);
        }
        0
    }
}

/// The dump's lines. A dump has no trailing newline (the formatter omits
/// the blank rows at the bottom of the screen), so an empty dump has no
/// lines rather than a single empty one.
fn dump_lines(dump: &str) -> impl Iterator<Item = &str> {
    dump.split('\n').take(if dump.is_empty() { 0 } else { usize::MAX })
}

/// FNV-1a over the line's bytes.
fn line_hash(line: &str) -> u64 {
    line.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::ScreenBaseline;
    use ghostty_vt::{Callbacks, Terminal};

    fn dump(term: &mut Terminal) -> (String, usize) {
        let history = term.scrollback_rows();
        (term.plain_text().unwrap(), history)
    }

    fn capture(term: &mut Terminal) -> ScreenBaseline {
        let (text, history) = dump(term);
        ScreenBaseline::capture(&text, history)
    }

    fn new_output(baseline: &ScreenBaseline, term: &mut Terminal) -> Option<String> {
        let (text, history) = dump(term);
        baseline.new_output(&text, history).map(str::to_owned)
    }

    /// mux's default scrollback budget; wide rows make libghostty-vt's
    /// pages hold few rows, so a few hundred lines fill and prune them.
    fn terminal(cols: u16, rows: u16) -> Terminal {
        Terminal::new(cols, rows, 10_000, Callbacks::default()).unwrap()
    }

    #[test]
    fn unchanged_screen_has_no_new_output() {
        let mut term = terminal(40, 5);
        term.vt_write(b"STALE_TOKEN\r\n$ ");
        let baseline = capture(&mut term);
        assert_eq!(new_output(&baseline, &mut term), None);
    }

    #[test]
    fn stale_scrollback_is_excluded_and_fresh_output_matches() {
        let mut term = terminal(40, 5);
        // Scroll the stale token off the viewport, into history.
        term.vt_write(b"STALE_TOKEN\r\na\r\nb\r\nc\r\nd\r\n$ ");
        let (text, history) = dump(&mut term);
        assert_eq!(text, "STALE_TOKEN\na\nb\nc\nd\n$");
        assert_eq!(history, 1, "the stale row must be scrollback");
        let baseline = ScreenBaseline::capture(&text, history);
        // The shell echoes the typed command on the prompt row; the row
        // is rewritten in place, so it is the first line of new output.
        term.vt_write(b"printf 'fresh STALE_TOKEN\\n'\r\n");
        let scope = new_output(&baseline, &mut term).unwrap();
        assert!(scope.starts_with("$ printf"), "scope was {scope:?}");
        assert!(!scope.contains("\nSTALE_TOKEN"), "stale row leaked into {scope:?}");
        term.vt_write(b"fresh STALE_TOKEN\r\n");
        let scope = new_output(&baseline, &mut term).unwrap();
        assert!(scope.contains("fresh STALE_TOKEN"), "scope was {scope:?}");
        // The pre-#212 full dump still starts with the stale scrollback row.
        let (full, _) = dump(&mut term);
        assert!(full.starts_with("STALE_TOKEN"), "{full:?}");
    }

    #[test]
    fn empty_baseline_scopes_to_the_whole_dump() {
        let mut term = terminal(40, 5);
        let baseline = capture(&mut term);
        assert_eq!(baseline.new_output("", 0), None);
        term.vt_write(b"first\r\nsecond");
        assert_eq!(new_output(&baseline, &mut term).as_deref(), Some("first\nsecond"));
    }

    #[test]
    fn blanked_screen_is_not_new_output() {
        // Erasing rows writes no text: nothing new to match.
        let mut term = terminal(40, 5);
        term.vt_write(b"a\r\nb\r\nc");
        let baseline = capture(&mut term);
        term.vt_write(b"\x1b[1;1H\x1b[0J");
        assert_eq!(new_output(&baseline, &mut term), None);
    }

    #[test]
    fn trailing_blank_history_rows_are_padded() {
        // Scroll `x` and two blank rows into history and park the cursor on
        // the viewport's top row: the dump is just "x" (trailing blanks
        // are trimmed) until a prompt lands below them.
        let mut term = terminal(40, 4);
        term.vt_write(b"x\r\n\r\n\r\n\r\n\r\n\r\n\x1b[H");
        let (text, history) = dump(&mut term);
        assert_eq!(text, "x");
        assert_eq!(history, 3);
        let baseline = ScreenBaseline::capture(&text, history);
        term.vt_write(b"$ ");
        assert_eq!(new_output(&baseline, &mut term).as_deref(), Some("$"));
    }

    #[test]
    fn viewport_rewrite_is_new_output_from_the_first_changed_row() {
        // Twelve lines on six rows: seven history rows, then the viewport
        // (h07..h11 and the blank row the cursor sits on).
        let mut term = terminal(40, 6);
        term.vt_write(
            b"h00\r\nh01\r\nh02\r\nh03\r\nh04\r\nh05\r\nh06\r\nh07\r\nh08\r\nh09\r\nh10\r\nh11\r\n",
        );
        let (text, history) = dump(&mut term);
        assert_eq!(text, "h00\nh01\nh02\nh03\nh04\nh05\nh06\nh07\nh08\nh09\nh10\nh11");
        assert_eq!(history, 7);
        let baseline = ScreenBaseline::capture(&text, history);
        // Output lands on the cursor's blank row: the scope is that row.
        term.vt_write(b"CHANGED");
        assert_eq!(new_output(&baseline, &mut term).as_deref(), Some("CHANGED"));
        // A full-screen app repainting a viewport row above widens the
        // scope up to that row — never into the history rows.
        term.vt_write(b"\x1b[3;1HREWRITTEN");
        assert_eq!(
            new_output(&baseline, &mut term).as_deref(),
            Some("REWRITTEN\nh10\nh11\nCHANGED")
        );
    }

    /// Write `lineNNNN` rows until libghostty-vt has pruned a page at
    /// least once (so the next prune is one page away), then park a
    /// prompt; returns the scrollbar total to watch for the next drop.
    fn fill_history(term: &mut Terminal) -> (u64, usize) {
        let (mut total, mut prunes) = (0, 0);
        for i in 0..3000 {
            term.vt_write(format!("line{i:04}\r\n").as_bytes());
            let sb = term.scrollbar().unwrap();
            prunes += usize::from(sb.total < total);
            total = sb.total;
            if prunes > 0 && i > 600 {
                break;
            }
        }
        assert!(prunes > 0, "scrollback never pruned; enlarge the line count");
        term.vt_write(b"$ ");
        (total, prunes)
    }

    #[test]
    fn pruned_history_is_realigned() {
        // libghostty-vt prunes whole pages from the top once the byte
        // budget is full, which shifts every retained row down.
        let mut term = terminal(80, 4);
        let (mut total, mut prunes) = fill_history(&mut term);
        let baseline = capture(&mut term);
        let (before, _) = dump(&mut term);
        // Write until the next prune shifts the history under the wait, then
        // a margin that stays well short of the prune after it.
        let mut written = 0;
        while prunes == 1 && written < 3000 {
            term.vt_write(format!("post{written:04}\r\n").as_bytes());
            let sb = term.scrollbar().unwrap();
            prunes += usize::from(sb.total < total);
            total = sb.total;
            written += 1;
        }
        assert_eq!(prunes, 2, "no prune happened during the wait");
        for _ in 0..100 {
            term.vt_write(format!("post{written:04}\r\n").as_bytes());
            written += 1;
        }
        let last = format!("post{:04}", written - 1);
        let scope = new_output(&baseline, &mut term).unwrap();
        assert!(
            scope.starts_with("$ post0000"),
            "scope must start at the first post-snapshot row: {:?}",
            &scope[..scope.len().min(80)]
        );
        assert!(scope.ends_with(last.as_str()), "scope was {scope:?}");
        for line in before.lines().filter(|line| line.starts_with("line")) {
            assert!(!scope.contains(line), "pre-prune row {line:?} leaked into the scope");
        }
    }

    #[test]
    fn fully_pruned_snapshot_scopes_to_the_whole_dump() {
        // Keep writing until the prunes have consumed every snapshot row:
        // whatever is on screen was all written after the snapshot.
        let mut term = terminal(80, 4);
        fill_history(&mut term);
        let baseline = capture(&mut term);
        for i in 0..3000 {
            term.vt_write(format!("post{i:04}\r\n").as_bytes());
        }
        let (text, history) = dump(&mut term);
        assert!(
            !text.contains("line"),
            "every snapshot row should have been pruned: {:?}",
            &text[..60]
        );
        let scope = baseline.new_output(&text, history).unwrap();
        assert_eq!(scope, text);
        assert!(scope.ends_with("post2999"));
    }

    #[test]
    fn rewritten_history_falls_back_to_the_whole_dump() {
        // Five lines on three rows leave h1/h2 above the viewport.
        let mut term = terminal(40, 3);
        term.vt_write(b"h1\r\nh2\r\nh3\r\nh4\r\nv1");
        let (text, history) = dump(&mut term);
        assert_eq!(text, "h1\nh2\nh3\nh4\nv1");
        assert_eq!(history, 2);
        let baseline = ScreenBaseline::capture(&text, history);
        // Same depth, different history: no prune can explain it.
        let rewritten = "h1\nCHANGED\nh3\nh4\nv1";
        assert_eq!(baseline.new_output(rewritten, history), Some(rewritten));
    }
}
