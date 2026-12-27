//! Non-blocking foreground Answer dialog (`Ctrl-b a`).
//!
//! Replaces the single-line bottom status indicator with a centered modal box
//! displaying the focused pane's prompt/question and selectable answer choices.
//! Purely client-side state over the already-cached `TreeView`, unread
//! notifications, and local VT screen text — holds no daemon locks and never
//! blocks other panes, workspaces, MCP clients, or other sessions.

use mux_core::{AgentState, Rect, SurfaceId};
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};
use ratatui::Frame;

use crate::session::{NotificationItem, TreeView};
use crate::ui::truncate;

/// Visual emphasis for an answer choice badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChoiceTone {
    Positive,
    Neutral,
    Danger,
}

/// One selectable answer option in the foreground Answer box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerChoice {
    /// Optional single-character quick-send key (`1`-`9`, `y`, `n`).
    pub shortcut: Option<char>,
    /// Short key badge rendered in the choice row (e.g. `"1"`, `"y"`, `"⏎"`, `"^C"`).
    pub key_hint: String,
    /// Human-readable option label.
    pub label: String,
    /// Exact raw bytes written to the target PTY when selected.
    pub bytes: Vec<u8>,
    /// Visual tone for the badge.
    pub tone: ChoiceTone,
}

/// Result of parsing a surface's screen and agent metadata for a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPrompt {
    pub question_lines: Vec<String>,
    pub choices: Vec<AnswerChoice>,
    pub initial_cursor: usize,
}

/// Live state for the foreground Answer dialog.
#[derive(Debug, Clone)]
pub struct AnswerState {
    pub surface: SurfaceId,
    pub workspace_name: String,
    pub pane_label: String,
    pub agent_label: Option<String>,
    pub agent_state: Option<AgentState>,
    pub question_lines: Vec<String>,
    pub choices: Vec<AnswerChoice>,
    pub cursor: usize,
    pub scroll: usize,
    /// Last drawn bounding rect (used for click-outside & browser occlusion).
    pub rect: Rect,
    /// Screen row where the first visible choice starts.
    pub choices_y: u16,
    /// Number of visible choice rows in the last render.
    pub choices_h: u16,
}

impl AnswerState {
    pub fn build(
        surface: SurfaceId,
        tree: &TreeView,
        unread: &[NotificationItem],
        screen_text: Option<&str>,
    ) -> Self {
        let mut workspace_name = "session".to_string();
        let mut pane_label = format!("surface:{surface}");
        let mut agent_label = None;
        let mut agent_state = None;
        let mut agent_message: Option<String> = None;

        'outer: for ws in &tree.workspaces {
            for screen in &ws.screens {
                for pane in &screen.panes {
                    for tab in &pane.tabs {
                        if tab.surface == surface {
                            workspace_name = ws.name.clone();
                            pane_label = tab
                                .name
                                .as_deref()
                                .filter(|s| !s.is_empty())
                                .or_else(|| (!tab.title.is_empty()).then_some(tab.title.as_str()))
                                .unwrap_or_else(|| pane.display_name())
                                .to_string();
                            agent_label = tab.agent_name.clone();
                            agent_state = tab.agent_state;
                            agent_message = tab.agent_message.clone();
                            break 'outer;
                        }
                    }
                }
            }
        }

        let latest_notif = unread
            .iter()
            .filter(|n| n.surface == surface && n.unread)
            .max_by_key(|n| n.id);

        let parsed = extract_prompt(
            screen_text.unwrap_or(""),
            agent_message.as_deref(),
            latest_notif,
        );
        let cursor = parsed.initial_cursor.min(parsed.choices.len().saturating_sub(1));

        Self {
            surface,
            workspace_name,
            pane_label,
            agent_label,
            agent_state,
            question_lines: parsed.question_lines,
            choices: parsed.choices,
            cursor,
            scroll: 0,
            rect: Rect::default(),
            choices_y: 0,
            choices_h: 0,
        }
    }

    /// Refresh question/choices from live state without losing the user's
    /// cursor position when the choice list is unchanged.
    pub fn refresh(
        &mut self,
        tree: &TreeView,
        unread: &[NotificationItem],
        screen_text: Option<&str>,
    ) {
        let updated = Self::build(self.surface, tree, unread, screen_text);
        let same_choices = self.choices == updated.choices;
        self.workspace_name = updated.workspace_name;
        self.pane_label = updated.pane_label;
        self.agent_label = updated.agent_label;
        self.agent_state = updated.agent_state;
        self.question_lines = updated.question_lines;
        if !same_choices {
            self.choices = updated.choices;
            self.cursor = updated.cursor;
            self.scroll = 0;
        } else if !self.choices.is_empty() {
            self.cursor = self.cursor.min(self.choices.len() - 1);
        }
    }

    pub fn move_cursor(&mut self, delta: isize) {
        if self.choices.is_empty() {
            self.cursor = 0;
            self.scroll = 0;
            return;
        }
        let len = self.choices.len() as isize;
        let next = (self.cursor as isize + delta).clamp(0, len - 1) as usize;
        self.cursor = next;
        let rows = (self.choices_h as usize).max(1);
        self.clamp_scroll(rows);
    }

    pub fn clamp_scroll(&mut self, visible_rows: usize) {
        if self.choices.is_empty() || visible_rows == 0 {
            self.scroll = 0;
            return;
        }
        if self.cursor < self.scroll {
            self.scroll = self.cursor;
        } else if self.cursor >= self.scroll + visible_rows {
            self.scroll = self.cursor + 1 - visible_rows;
        }
        let max_scroll = self.choices.len().saturating_sub(visible_rows);
        if self.scroll > max_scroll {
            self.scroll = max_scroll;
        }
    }

    pub fn selected(&self) -> Option<&AnswerChoice> {
        self.choices.get(self.cursor)
    }

    pub fn choice_for_shortcut(&self, ch: char) -> Option<&AnswerChoice> {
        let lower = ch.to_ascii_lowercase();
        self.choices.iter().find(|c| c.shortcut.is_some_and(|s| s.to_ascii_lowercase() == lower))
    }

    /// Map a screen coordinate `(x, y)` to a choice index using the geometry
    /// recorded during the most recent `draw`.
    pub fn choice_at(&self, x: u16, y: u16) -> Option<usize> {
        if !self.rect.contains(x, y) || self.choices_h == 0 {
            return None;
        }
        if y < self.choices_y || y >= self.choices_y + self.choices_h {
            return None;
        }
        let idx = self.scroll + (y - self.choices_y) as usize;
        (idx < self.choices.len()).then_some(idx)
    }
}

/// Extract the prompt question lines and selectable choices from screen text,
/// reported agent message, and latest unread notification.
pub fn extract_prompt(
    screen_text: &str,
    agent_message: Option<&str>,
    unread_notif: Option<&NotificationItem>,
) -> ParsedPrompt {
    let raw_lines: Vec<String> = screen_text
        .lines()
        .map(clean_screen_line)
        .filter(|l| !l.is_empty())
        .collect();
    let tail_start = raw_lines.len().saturating_sub(40);
    let tail = &raw_lines[tail_start..];

    let msg_clean = agent_message.map(collapse_whitespace).filter(|s| !s.is_empty());
    let notif_clean = unread_notif.map(notification_snippet).filter(|s| !s.is_empty());

    // 1. Check for a numbered choice menu near the bottom of the screen
    //    (Claude Code, Codex, Gemini CLI, Ink / inquirer prompts).
    if let Some((menu_start, items, highlighted)) = detect_numbered_menu(tail) {
        let mut question = extract_question_above(tail, menu_start, 5);
        prepend_unique(&mut question, msg_clean.as_deref());
        if question.is_empty() {
            prepend_unique(&mut question, notif_clean.as_deref());
        }
        if question.is_empty() {
            question.push("Select an option to send to the pane:".to_string());
        }

        let mut choices: Vec<AnswerChoice> = items
            .into_iter()
            .map(|(num, label)| {
                let digit = char::from(b'0' + num);
                let tone = classify_choice_tone(&label);
                AnswerChoice {
                    shortcut: Some(digit),
                    key_hint: digit.to_string(),
                    label,
                    bytes: vec![b'0' + num],
                    tone,
                }
            })
            .collect();

        choices.push(AnswerChoice {
            shortcut: None,
            key_hint: "⏎".to_string(),
            label: "Send Enter (confirm current selection)".to_string(),
            bytes: b"\r".to_vec(),
            tone: ChoiceTone::Neutral,
        });
        choices.push(AnswerChoice {
            shortcut: None,
            key_hint: "^C".to_string(),
            label: "Interrupt (Ctrl-C)".to_string(),
            bytes: b"\x03".to_vec(),
            tone: ChoiceTone::Danger,
        });

        return ParsedPrompt {
            question_lines: question,
            choices,
            initial_cursor: highlighted.unwrap_or(0),
        };
    }

    // 2. Check for a Yes/No or approval prompt in agent_message, notification,
    //    or bottom screen lines.
    let mut context_lines: Vec<String> = Vec::new();
    if let Some(m) = msg_clean.as_deref() {
        context_lines.push(m.to_string());
    }
    if let Some(n) = notif_clean.as_deref() {
        if !contains_similar(&context_lines, n) {
            context_lines.push(n.to_string());
        }
    }
    let bottom_screen: Vec<&str> = tail
        .iter()
        .rev()
        .filter(|l| !is_decorative_border(l))
        .take(5)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    for line in &bottom_screen {
        if !contains_similar(&context_lines, line) {
            context_lines.push((*line).to_string());
        }
    }

    if let Some(default_no) = detect_yes_no_prompt(&context_lines) {
        let mut question = context_lines;
        if question.len() > 6 {
            let keep_from = question.len() - 6;
            // Keep agent_message headline at index 0 if present.
            if msg_clean.is_some() {
                let first = question[0].clone();
                question = std::iter::once(first)
                    .chain(question.into_iter().skip(keep_from.max(1)))
                    .collect();
            } else {
                question = question.split_off(keep_from);
            }
        }

        let choices = vec![
            AnswerChoice {
                shortcut: Some('y'),
                key_hint: "y".to_string(),
                label: "Yes (send 'y' + Enter)".to_string(),
                bytes: b"y\r".to_vec(),
                tone: ChoiceTone::Positive,
            },
            AnswerChoice {
                shortcut: Some('n'),
                key_hint: "n".to_string(),
                label: "No (send 'n' + Enter)".to_string(),
                bytes: b"n\r".to_vec(),
                tone: ChoiceTone::Danger,
            },
            AnswerChoice {
                shortcut: None,
                key_hint: "⏎".to_string(),
                label: "Enter (accept default)".to_string(),
                bytes: b"\r".to_vec(),
                tone: ChoiceTone::Neutral,
            },
            AnswerChoice {
                shortcut: Some('1'),
                key_hint: "1".to_string(),
                label: "Option 1 (send '1')".to_string(),
                bytes: b"1".to_vec(),
                tone: ChoiceTone::Positive,
            },
            AnswerChoice {
                shortcut: Some('2'),
                key_hint: "2".to_string(),
                label: "Option 2 (send '2')".to_string(),
                bytes: b"2".to_vec(),
                tone: ChoiceTone::Neutral,
            },
            AnswerChoice {
                shortcut: None,
                key_hint: "^C".to_string(),
                label: "Interrupt (Ctrl-C)".to_string(),
                bytes: b"\x03".to_vec(),
                tone: ChoiceTone::Danger,
            },
        ];

        return ParsedPrompt {
            question_lines: question,
            choices,
            initial_cursor: usize::from(default_no),
        };
    }

    // 3. Generic fallback: show recent context + standard answer actions.
    let mut question = context_lines;
    if question.len() > 5 {
        question = question.split_off(question.len() - 5);
    }
    if question.is_empty() {
        question.push("No active prompt detected — choose an input to send:".to_string());
    }

    let choices = vec![
        AnswerChoice {
            shortcut: Some('1'),
            key_hint: "1".to_string(),
            label: "Option 1 (send '1')".to_string(),
            bytes: b"1".to_vec(),
            tone: ChoiceTone::Neutral,
        },
        AnswerChoice {
            shortcut: Some('2'),
            key_hint: "2".to_string(),
            label: "Option 2 (send '2')".to_string(),
            bytes: b"2".to_vec(),
            tone: ChoiceTone::Neutral,
        },
        AnswerChoice {
            shortcut: Some('3'),
            key_hint: "3".to_string(),
            label: "Option 3 (send '3')".to_string(),
            bytes: b"3".to_vec(),
            tone: ChoiceTone::Neutral,
        },
        AnswerChoice {
            shortcut: Some('y'),
            key_hint: "y".to_string(),
            label: "Yes (send 'y' + Enter)".to_string(),
            bytes: b"y\r".to_vec(),
            tone: ChoiceTone::Positive,
        },
        AnswerChoice {
            shortcut: Some('n'),
            key_hint: "n".to_string(),
            label: "No (send 'n' + Enter)".to_string(),
            bytes: b"n\r".to_vec(),
            tone: ChoiceTone::Danger,
        },
        AnswerChoice {
            shortcut: None,
            key_hint: "⏎".to_string(),
            label: "Confirm (send Enter)".to_string(),
            bytes: b"\r".to_vec(),
            tone: ChoiceTone::Neutral,
        },
        AnswerChoice {
            shortcut: None,
            key_hint: "^C".to_string(),
            label: "Interrupt (Ctrl-C)".to_string(),
            bytes: b"\x03".to_vec(),
            tone: ChoiceTone::Danger,
        },
    ];

    ParsedPrompt { question_lines: question, choices, initial_cursor: 0 }
}

/// Detect a contiguous numbered menu (`1. ...`, `2. ...`, ...) near the bottom
/// of the screen tail. Returns `(start_index, Vec<(num, label)>, highlighted_idx)`.
fn detect_numbered_menu(tail: &[String]) -> Option<(usize, Vec<(u8, String)>, Option<usize>)> {
    if tail.is_empty() {
        return None;
    }

    // Scan from the bottom, allowing up to 8 trailing footer/hint/border lines.
    let mut end_idx = None;
    let search_floor = tail.len().saturating_sub(14);
    for idx in (search_floor..tail.len()).rev() {
        if parse_numbered_item(&tail[idx]).is_some() {
            end_idx = Some(idx);
            break;
        }
    }
    let end = end_idx?;

    let mut parsed_rev: Vec<(usize, u8, String, bool)> = Vec::new();
    let mut idx = end;
    loop {
        if let Some((num, label, highlighted)) = parse_numbered_item(&tail[idx]) {
            parsed_rev.push((idx, num, label, highlighted));
        } else {
            break;
        }
        if idx == 0 {
            break;
        }
        idx -= 1;
    }
    parsed_rev.reverse();

    if parsed_rev.len() < 2 || parsed_rev.len() > 9 {
        return None;
    }

    // Verify sequential numbering starting at 1.
    for (pos, (_, num, _, _)) in parsed_rev.iter().enumerate() {
        if *num as usize != pos + 1 {
            return None;
        }
    }

    let start_idx = parsed_rev[0].0;
    let highlighted = parsed_rev.iter().position(|(_, _, _, h)| *h);
    let items = parsed_rev.into_iter().map(|(_, num, label, _)| (num, label)).collect();
    Some((start_idx, items, highlighted))
}

/// Parse a single numbered option line like `❯ 1. Yes, allow once` or `2) No`.
fn parse_numbered_item(line: &str) -> Option<(u8, String, bool)> {
    let mut s = line.trim();
    // Strip optional box-drawing frame sides (`│ ... │`).
    if let Some(rest) = s.strip_prefix('│') {
        s = rest.trim();
    }
    if let Some(rest) = s.strip_suffix('│') {
        s = rest.trim_end();
    }

    let mut highlighted = false;
    for marker in ['❯', '›', '▸', '>', '●', '•', '*'] {
        if let Some(rest) = s.strip_prefix(marker) {
            highlighted = matches!(marker, '❯' | '›' | '▸' | '>' | '●');
            s = rest.trim_start();
            break;
        }
    }

    let mut chars = s.chars();
    let digit = chars.next()?;
    if !('1'..='9').contains(&digit) {
        return None;
    }
    let sep = chars.next()?;
    if sep != '.' && sep != ')' {
        return None;
    }
    let rest = chars.as_str();
    if !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let label = collapse_whitespace(rest);
    if label.is_empty() {
        return None;
    }
    Some((digit as u8 - b'0', label, highlighted))
}

fn extract_question_above(tail: &[String], menu_start: usize, max_lines: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for line in tail[..menu_start].iter().rev() {
        if is_decorative_border(line) {
            if !lines.is_empty() {
                break;
            }
            continue;
        }
        let cleaned = strip_box_sides(line);
        if cleaned.is_empty() {
            continue;
        }
        lines.push(cleaned);
        if lines.len() >= max_lines {
            break;
        }
    }
    lines.reverse();
    lines
}

/// Returns `Some(default_is_no)` when the context looks like a yes/no or
/// approval prompt.
fn detect_yes_no_prompt(lines: &[String]) -> Option<bool> {
    for line in lines.iter().rev() {
        if line.contains("[y/N]") || line.contains("(y/N)") {
            return Some(true);
        }
        if line.contains("[Y/n]")
            || line.contains("(Y/n)")
            || line.contains("[y/n]")
            || line.contains("(y/n)")
            || line.contains("[Y/N]")
            || line.contains("(Y/N)")
            || line.to_ascii_lowercase().contains("(yes/no)")
            || line.to_ascii_lowercase().contains("[yes/no]")
        {
            return Some(false);
        }
    }

    const KEYWORDS: &[&str] = &[
        "approve",
        "allow",
        "proceed",
        "continue",
        "confirm",
        "overwrite",
        "trust",
        "permission",
        "delete",
        "accept",
    ];
    for line in lines.iter().rev() {
        let lower = line.to_ascii_lowercase();
        if lower.contains('?') && KEYWORDS.iter().any(|k| lower.contains(k)) {
            return Some(false);
        }
    }
    None
}

fn classify_choice_tone(label: &str) -> ChoiceTone {
    let lower = label.to_ascii_lowercase();
    if lower.starts_with("no")
        || lower.contains("deny")
        || lower.contains("reject")
        || lower.contains("cancel")
        || lower.contains("abort")
        || lower.contains("decline")
    {
        ChoiceTone::Danger
    } else if lower.starts_with("yes")
        || lower.contains("allow")
        || lower.contains("approve")
        || lower.contains("accept")
        || lower.contains("confirm")
    {
        ChoiceTone::Positive
    } else {
        ChoiceTone::Neutral
    }
}

fn clean_screen_line(line: &str) -> String {
    strip_box_sides(line.trim())
}

fn strip_box_sides(s: &str) -> String {
    let mut out = s.trim();
    if let Some(rest) = out.strip_prefix('│') {
        out = rest.trim();
    }
    if let Some(rest) = out.strip_suffix('│') {
        out = rest.trim_end();
    }
    out.to_string()
}

fn is_decorative_border(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return true;
    }
    trimmed.chars().all(|c| {
        matches!(
            c,
            '─' | '═' | '━' | '-' | '=' | '╭' | '╮' | '╰' | '╯' | '┌' | '┐' | '└' | '┘' | '├'
                | '┤' | '┬' | '┴' | '┼' | '│' | '║' | ' '
        )
    })
}

fn notification_snippet(item: &NotificationItem) -> String {
    let title = collapse_whitespace(&item.title);
    let body = collapse_whitespace(&item.body);
    match (title.is_empty(), body.is_empty()) {
        (false, false) => format!("{title}: {body}"),
        (false, true) => title,
        (true, false) => body,
        (true, true) => String::new(),
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn contains_similar(existing: &[String], candidate: &str) -> bool {
    let cand_lower = candidate.to_ascii_lowercase();
    existing.iter().any(|line| {
        let l = line.to_ascii_lowercase();
        l == cand_lower || l.contains(&cand_lower)
    })
}

fn prepend_unique(lines: &mut Vec<String>, headline: Option<&str>) {
    if let Some(h) = headline {
        if !contains_similar(lines, h) {
            lines.insert(0, h.to_string());
        }
    }
}

/// Word-wrap `lines` into at most `max_rows` visual rows of width `max_width`.
fn wrap_question_lines(lines: &[String], max_width: usize, max_rows: usize) -> Vec<String> {
    if max_width == 0 || max_rows == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for line in lines {
        let mut current = String::new();
        for word in line.split_whitespace() {
            let word_w = word.chars().count();
            let cur_w = current.chars().count();
            if cur_w == 0 {
                if word_w <= max_width {
                    current.push_str(word);
                } else {
                    current.push_str(&truncate(word, max_width));
                }
            } else if cur_w + 1 + word_w <= max_width {
                current.push(' ');
                current.push_str(word);
            } else {
                out.push(std::mem::take(&mut current));
                if out.len() >= max_rows {
                    return out;
                }
                if word_w <= max_width {
                    current.push_str(word);
                } else {
                    current.push_str(&truncate(word, max_width));
                }
            }
        }
        if !current.is_empty() {
            out.push(current);
            if out.len() >= max_rows {
                return out;
            }
        }
    }
    out
}

/// Render the centered non-blocking foreground Answer modal.
pub fn draw(app: &mut crate::app::App, frame: &mut Frame) {
    let area = frame.area();
    let screen = Rect { x: area.x, y: area.y, width: area.width, height: area.height };
    let hover = app.hover;
    let Some(answer) = app.answer.as_mut() else { return };

    let max_w = screen.width.saturating_sub(2);
    let max_h = screen.height.saturating_sub(2);
    if max_w < 30 || max_h < 9 {
        answer.rect = Rect::default();
        answer.choices_h = 0;
        return;
    }

    let width = 76u16.min(max_w).max(38.min(max_w));
    let inner_w = width.saturating_sub(2) as usize;
    let text_w = inner_w.saturating_sub(2);

    // Budget rows:
    //   top border (1) + header (1) + divider (1) + question (1..=6)
    //   + section divider (1) + choices (1..=N) + footer divider (1)
    //   + footer (1) + bottom border (1)
    let fixed_chrome: u16 = 7;
    let avail_body = max_h.saturating_sub(fixed_chrome);
    let max_q_rows = (avail_body / 2).clamp(1, 6) as usize;
    let wrapped_q = wrap_question_lines(&answer.question_lines, text_w, max_q_rows);
    let q_rows = wrapped_q.len().max(1) as u16;
    let max_choice_rows = avail_body.saturating_sub(q_rows).max(1);
    let choice_rows = (answer.choices.len() as u16).clamp(1, max_choice_rows);

    let height = (fixed_chrome + q_rows + choice_rows).min(max_h);
    let x = (screen.width - width) / 2;
    let y = (screen.height - height) / 2;
    answer.rect = Rect { x, y, width, height };

    let header_y = y + 1;
    let top_div_y = y + 2;
    let q_start_y = y + 3;
    let mid_div_y = q_start_y + q_rows;
    let choices_y = mid_div_y + 1;
    let choices_h = height.saturating_sub((choices_y - y) + 3);
    let bot_div_y = choices_y + choices_h;
    let footer_y = bot_div_y + 1;

    answer.choices_y = choices_y;
    answer.choices_h = choices_h;
    answer.clamp_scroll(choices_h as usize);

    let base = Style::default().bg(Color::Indexed(236)).fg(Color::Indexed(252));
    let q_bg = Style::default().bg(Color::Indexed(234)).fg(Color::Indexed(255));
    let dim = base.fg(Color::Indexed(244));
    let div_style = base.fg(Color::Indexed(239));
    let border_color = match answer.agent_state {
        Some(AgentState::Blocked) => Color::Red,
        _ => Color::Cyan,
    };
    let border = base.fg(border_color);
    let title_style = base.fg(Color::Indexed(255)).add_modifier(Modifier::BOLD);
    let selected_style = Style::default()
        .bg(Color::Indexed(242))
        .fg(Color::Indexed(255))
        .add_modifier(Modifier::BOLD);
    let hover_style = Style::default().bg(Color::Indexed(239)).fg(Color::Indexed(255));

    let buf = frame.buffer_mut();
    for dy in 0..height {
        for dx in 0..width {
            set_cell(buf, x + dx, y + dy, " ", base);
        }
    }
    draw_border(buf, x, y, width, height, border);

    // Header: title on left, live state badge on right.
    let agent_tag = answer
        .agent_label
        .as_deref()
        .map(|a| format!(" ({a})"))
        .unwrap_or_default();
    let title = format!("Answer · {} · {}{}", answer.workspace_name, answer.pane_label, agent_tag);
    let (badge_text, badge_style) = match answer.agent_state {
        Some(AgentState::Blocked) => (
            " ● BLOCKED ",
            Style::default().bg(Color::Red).fg(Color::White).add_modifier(Modifier::BOLD),
        ),
        Some(AgentState::Working) => (
            " ● WORKING ",
            Style::default().bg(Color::Yellow).fg(Color::Black).add_modifier(Modifier::BOLD),
        ),
        Some(AgentState::Done) => (
            " ● DONE ",
            Style::default().bg(Color::Blue).fg(Color::White).add_modifier(Modifier::BOLD),
        ),
        _ => (" NON-BLOCKING ", Style::default().bg(Color::Indexed(238)).fg(Color::Cyan)),
    };
    let badge_w = badge_text.chars().count() as u16;
    let title_max = inner_w.saturating_sub(badge_w as usize + 3);
    buf.set_stringn(x + 2, header_y, &truncate(&title, title_max), title_max, title_style);
    if badge_w + 4 < width {
        let bx = x + width - badge_w - 2;
        buf.set_stringn(bx, header_y, badge_text, badge_w as usize, badge_style);
    }

    // Top divider
    draw_divider(buf, x, top_div_y, width, div_style, None);

    // Question panel (slightly darker background for readability)
    for row_idx in 0..q_rows {
        let ry = q_start_y + row_idx;
        for dx in 0..inner_w as u16 {
            set_cell(buf, x + 1 + dx, ry, " ", q_bg);
        }
        if let Some(line) = wrapped_q.get(row_idx as usize) {
            let line_style = if row_idx == 0 {
                q_bg.add_modifier(Modifier::BOLD)
            } else {
                q_bg.fg(Color::Indexed(250))
            };
            buf.set_stringn(x + 2, ry, &truncate(line, text_w), text_w, line_style);
        }
    }

    // Middle divider separating question from selectable choices
    draw_divider(buf, x, mid_div_y, width, div_style, Some(" Select an answer "));

    // Choice rows
    for (vis_idx, (idx, choice)) in
        answer.choices.iter().enumerate().skip(answer.scroll).take(choices_h as usize).enumerate()
    {
        let ry = choices_y + vis_idx as u16;
        let is_selected = idx == answer.cursor;
        let is_hovered =
            !is_selected && hover.is_some_and(|(hx, hy)| hy == ry && answer.rect.contains(hx, hy));
        let row_style = if is_selected {
            selected_style
        } else if is_hovered {
            hover_style
        } else {
            base
        };
        for dx in 0..inner_w as u16 {
            set_cell(buf, x + 1 + dx, ry, " ", row_style);
        }

        let marker = if is_selected { "▸" } else { " " };
        let key_badge = format!("[{}]", choice.key_hint);
        let key_color = match choice.tone {
            ChoiceTone::Positive => Color::Green,
            ChoiceTone::Danger => Color::Red,
            ChoiceTone::Neutral => Color::Cyan,
        };
        let key_style = row_style.fg(key_color).add_modifier(Modifier::BOLD);

        let mut cx = x + 2;
        buf.set_stringn(cx, ry, marker, 1, row_style.fg(Color::Cyan));
        cx += 2;
        let kw = key_badge.chars().count() as u16;
        buf.set_stringn(cx, ry, &key_badge, kw as usize, key_style);
        cx += kw + 2;

        let label_avail = (x + width - 2).saturating_sub(cx) as usize;
        if label_avail > 0 {
            buf.set_stringn(cx, ry, &truncate(&choice.label, label_avail), label_avail, row_style);
        }
    }

    // Bottom divider + footer controls hint
    draw_divider(buf, x, bot_div_y, width, div_style, None);
    let footer = "↑/↓ or j/k select · Enter/click send · 1-9/y/n quick · ^C interrupt · Esc/q close";
    buf.set_stringn(x + 2, footer_y, &truncate(footer, text_w), text_w, dim);
}

fn draw_divider(buf: &mut Buffer, x: u16, y: u16, width: u16, style: Style, label: Option<&str>) {
    if width < 2 {
        return;
    }
    set_cell(buf, x, y, "├", style);
    set_cell(buf, x + width - 1, y, "┤", style);
    for col in x + 1..x + width - 1 {
        set_cell(buf, col, y, "─", style);
    }
    if let Some(lbl) = label {
        let lw = lbl.chars().count() as u16;
        if lw + 4 < width {
            buf.set_stringn(x + 2, y, lbl, lw as usize, style.fg(Color::Indexed(246)));
        }
    }
}

fn draw_border(buf: &mut Buffer, x: u16, y: u16, width: u16, height: u16, style: Style) {
    if width < 2 || height < 2 {
        return;
    }
    set_cell(buf, x, y, "╭", style);
    set_cell(buf, x + width - 1, y, "╮", style);
    set_cell(buf, x, y + height - 1, "╰", style);
    set_cell(buf, x + width - 1, y + height - 1, "╯", style);
    for col in x + 1..x + width - 1 {
        set_cell(buf, col, y, "─", style);
        set_cell(buf, col, y + height - 1, "─", style);
    }
    for row in y + 1..y + height - 1 {
        set_cell(buf, x, row, "│", style);
        set_cell(buf, x + width - 1, row, "│", style);
    }
}

fn set_cell(buf: &mut Buffer, x: u16, y: u16, symbol: &str, style: Style) {
    if let Some(cell) = buf.cell_mut((x, y)) {
        cell.set_symbol(symbol).set_style(style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_claude_style_numbered_menu_and_highlighted_cursor() {
        let screen = "\
╭──────────────────────────────────────╮
│ Bash command                         │
│   rm -rf dist/                       │
│ Do you want to proceed?              │
│ ❯ 1. Yes                             │
│   2. Yes, and don't ask again        │
│   3. No                              │
╰──────────────────────────────────────╯
Esc to cancel";
        let parsed = extract_prompt(screen, Some("Approve rm -rf dist/?"), None);
        assert!(parsed.question_lines.iter().any(|l| l.contains("Approve rm -rf dist/?")));
        assert!(parsed.question_lines.iter().any(|l| l.contains("Do you want to proceed?")));
        assert_eq!(parsed.initial_cursor, 0);
        assert_eq!(parsed.choices[0].shortcut, Some('1'));
        assert_eq!(parsed.choices[0].label, "Yes");
        assert_eq!(parsed.choices[0].bytes, b"1");
        assert_eq!(parsed.choices[0].tone, ChoiceTone::Positive);
        assert_eq!(parsed.choices[1].shortcut, Some('2'));
        assert_eq!(parsed.choices[1].bytes, b"2");
        assert_eq!(parsed.choices[2].shortcut, Some('3'));
        assert_eq!(parsed.choices[2].label, "No");
        assert_eq!(parsed.choices[2].tone, ChoiceTone::Danger);
    }

    #[test]
    fn parses_highlighted_second_option_in_numbered_menu() {
        let screen = "\
Choose deployment target:
  1. Staging
❯ 2. Production
  3. Cancel";
        let parsed = extract_prompt(screen, None, None);
        assert_eq!(parsed.initial_cursor, 1);
        assert_eq!(parsed.choices[1].label, "Production");
        assert_eq!(parsed.choices[2].tone, ChoiceTone::Danger);
    }

    #[test]
    fn parses_yes_no_approval_prompt_and_respects_default_no() {
        let screen = "Delete 42 build artifacts? [y/N]";
        let parsed = extract_prompt(screen, None, None);
        assert_eq!(parsed.initial_cursor, 1, "[y/N] should pre-select No");
        assert_eq!(parsed.choices[0].shortcut, Some('y'));
        assert_eq!(parsed.choices[0].bytes, b"y\r");
        assert_eq!(parsed.choices[1].shortcut, Some('n'));
        assert_eq!(parsed.choices[1].bytes, b"n\r");
    }

    #[test]
    fn parses_agent_message_approval_question_without_screen_menu() {
        let screen = "Waiting for approval: rm -rf dist/?";
        let parsed = extract_prompt(screen, Some("Approve rm -rf dist/?"), None);
        assert_eq!(parsed.initial_cursor, 0);
        assert_eq!(parsed.choices[0].shortcut, Some('y'));
        assert_eq!(parsed.choices[1].shortcut, Some('n'));
        assert!(parsed.question_lines[0].contains("Approve rm -rf dist/?"));
    }

    #[test]
    fn fallback_provides_standard_choices_when_no_prompt_detected() {
        let parsed = extract_prompt("$ ls -la\ntotal 12", None, None);
        assert!(parsed.choices.iter().any(|c| c.shortcut == Some('1')));
        assert!(parsed.choices.iter().any(|c| c.shortcut == Some('y')));
        assert!(parsed.choices.iter().any(|c| c.bytes == b"\r"));
        assert!(parsed.choices.iter().any(|c| c.bytes == b"\x03"));
    }

    #[test]
    fn wraps_long_question_across_multiple_rows() {
        let lines = vec![
            "Approve running a very long command with many flags across multiple directories?".into(),
        ];
        let wrapped = wrap_question_lines(&lines, 30, 5);
        assert!(wrapped.len() >= 3, "expected >=3 wrapped rows, got {wrapped:?}");
        assert!(wrapped.iter().all(|l| l.chars().count() <= 30));
    }

    #[test]
    fn choice_at_maps_clicks_within_recorded_geometry() {
        let mut state = AnswerState {
            surface: 1,
            workspace_name: "agents".into(),
            pane_label: "claude".into(),
            agent_label: Some("claude".into()),
            agent_state: Some(AgentState::Blocked),
            question_lines: vec!["Proceed?".into()],
            choices: extract_prompt("Proceed? [Y/n]", None, None).choices,
            cursor: 0,
            scroll: 0,
            rect: Rect { x: 10, y: 5, width: 60, height: 14 },
            choices_y: 10,
            choices_h: 5,
        };
        assert_eq!(state.choice_at(15, 10), Some(0));
        assert_eq!(state.choice_at(15, 12), Some(2));
        assert_eq!(state.choice_at(5, 10), None);
        assert_eq!(state.choice_at(15, 9), None);
        state.scroll = 1;
        assert_eq!(state.choice_at(15, 10), Some(1));
    }
}
