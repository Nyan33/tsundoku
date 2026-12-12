#![no_std]
#![deny(unsafe_code)]

//! **Fude (筆 — Brush)** — `nano`-style text and config editor for Tsundoku OS.
//!
//! Features:
//! - Line buffer with dirty flag, Undo/Redo stack (`Ctrl+Z`/`Ctrl+Y`), Cut/Paste (`Ctrl+K`/`Ctrl+U`).
//! - Search & repeat search (`Ctrl+W` / `Alt+W`), Go-to-line (`Ctrl+_`), Save (`Ctrl+O`),
//!   Exit with save prompt (`Ctrl+X`), built-in Help (`Ctrl+G`).
//! - Syntax highlighting for `.satsu.toml` and `.yomi` files.
//! - Minimal-diff ANSI rendering via [`tsundoku_tui::ScreenBuffer`].

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use tsundoku_tui::{ScreenBuffer, Style, TuiKey, color};

/// File I/O callback trait allowing `FudeEditor` to save directly to `BunkoFS` or host mocks.
pub trait FudeStorage {
    fn save_file(&mut self, path: &str, data: &[u8]) -> Result<(), i32>;
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum SyntaxKind {
    Plain,
    SatsuToml,
    YomiScript,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum EditorMode {
    Normal,
    Help,
    PromptWrite(String),
    PromptSearch(String),
    PromptGoTo(String),
    PromptExitSave,
}

#[derive(Clone)]
struct Snapshot {
    lines: Vec<String>,
    row: usize,
    col: usize,
}

/// Result returned from [`FudeEditor::handle_key`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FudeEvent {
    Continue,
    Exit,
}

/// Core `nano`-style editor state.
pub struct FudeEditor {
    pub filename: String,
    pub lines: Vec<String>,
    pub row: usize,
    pub col: usize,
    pub scroll_y: usize,
    pub scroll_x: usize,
    pub dirty: bool,
    pub status_msg: String,
    syntax: SyntaxKind,
    mode: EditorMode,
    cut_buf: String,
    last_search: String,
    undo_stack: Vec<Snapshot>,
    redo_stack: Vec<Snapshot>,
    screen: ScreenBuffer,
}

impl FudeEditor {
    pub fn new(filename: &str, content: &str, cols: usize, rows: usize) -> Self {
        let mut lines: Vec<String> = content.split('\n').map(String::from).collect();
        if lines.is_empty() {
            lines.push(String::new());
        }
        // Trim trailing '\r' if any CRLF entered.
        for l in &mut lines {
            if l.ends_with('\r') {
                l.pop();
            }
        }
        let syntax = if filename.ends_with(".toml") {
            SyntaxKind::SatsuToml
        } else if filename.ends_with(".yomi") {
            SyntaxKind::YomiScript
        } else {
            SyntaxKind::Plain
        };

        Self {
            filename: filename.to_string(),
            lines,
            row: 0,
            col: 0,
            scroll_y: 0,
            scroll_x: 0,
            dirty: false,
            status_msg: format!("Opened {} ({} lines)", filename, content.lines().count()),
            syntax,
            mode: EditorMode::Normal,
            cut_buf: String::new(),
            last_search: String::new(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            screen: ScreenBuffer::new(cols.max(40), rows.max(10)),
        }
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    fn push_undo(&mut self) {
        if self.undo_stack.len() >= 32 {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(Snapshot {
            lines: self.lines.clone(),
            row: self.row,
            col: self.col,
        });
        self.redo_stack.clear();
    }

    fn do_undo(&mut self) {
        let Some(prev) = self.undo_stack.pop() else {
            self.status_msg = "Nothing to undo".into();
            return;
        };
        self.redo_stack.push(Snapshot {
            lines: self.lines.clone(),
            row: self.row,
            col: self.col,
        });
        self.lines = prev.lines;
        self.row = prev.row.min(self.lines.len().saturating_sub(1));
        self.col = prev.col.min(self.lines[self.row].len());
        self.dirty = true;
        self.status_msg = "Undone".into();
    }

    fn do_redo(&mut self) {
        let Some(next) = self.redo_stack.pop() else {
            self.status_msg = "Nothing to redo".into();
            return;
        };
        self.undo_stack.push(Snapshot {
            lines: self.lines.clone(),
            row: self.row,
            col: self.col,
        });
        self.lines = next.lines;
        self.row = next.row.min(self.lines.len().saturating_sub(1));
        self.col = next.col.min(self.lines[self.row].len());
        self.dirty = true;
        self.status_msg = "Redone".into();
    }

    fn search_from(&mut self, needle: &str) -> bool {
        if needle.is_empty() {
            return false;
        }
        let n = self.lines.len();
        for offset in 0..=n {
            let r = (self.row + offset) % n;
            let start_col = if offset == 0 {
                (self.col + 1).min(self.lines[r].len())
            } else {
                0
            };
            if let Some(rel) = self.lines[r][start_col..].find(needle) {
                self.row = r;
                self.col = start_col + rel;
                self.status_msg = format!("Found \"{needle}\" at line {}", r + 1);
                return true;
            }
        }
        self.status_msg = format!("\"{needle}\" not found");
        false
    }

    fn save_now(&mut self, storage: &mut dyn FudeStorage, target_path: &str) -> bool {
        let payload = self.text();
        match storage.save_file(target_path, payload.as_bytes()) {
            Ok(()) => {
                self.filename = target_path.to_string();
                self.dirty = false;
                self.status_msg = format!(
                    "Wrote {} ({} lines, {} bytes)",
                    self.filename,
                    self.lines.len(),
                    payload.len()
                );
                true
            }
            Err(e) => {
                self.status_msg = format!("Error writing {}: {e}", target_path);
                false
            }
        }
    }

    /// Processes a single [`TuiKey`], updating editor state and performing saves when requested.
    pub fn handle_key(&mut self, key: TuiKey, storage: &mut dyn FudeStorage) -> FudeEvent {
        match self.mode.clone() {
            EditorMode::Help => {
                self.mode = EditorMode::Normal;
                self.status_msg = "Returned to editor".into();
                return FudeEvent::Continue;
            }
            EditorMode::PromptExitSave => {
                match key {
                    TuiKey::Char(b'y' | b'Y') => {
                        let path = self.filename.clone();
                        if self.save_now(storage, &path) {
                            return FudeEvent::Exit;
                        }
                        self.mode = EditorMode::Normal;
                    }
                    TuiKey::Char(b'n' | b'N') => return FudeEvent::Exit,
                    TuiKey::Char(b'c' | b'C') | TuiKey::Esc | TuiKey::Ctrl(b'c') => {
                        self.mode = EditorMode::Normal;
                        self.status_msg = "Cancelled".into();
                    }
                    _ => {}
                }
                return FudeEvent::Continue;
            }
            EditorMode::PromptWrite(mut buf) => {
                match key {
                    TuiKey::Enter => {
                        let path = if buf.trim().is_empty() {
                            self.filename.clone()
                        } else {
                            buf.trim().to_string()
                        };
                        self.save_now(storage, &path);
                        self.mode = EditorMode::Normal;
                    }
                    TuiKey::Esc | TuiKey::Ctrl(b'c') => {
                        self.mode = EditorMode::Normal;
                        self.status_msg = "Write cancelled".into();
                    }
                    TuiKey::Backspace => {
                        buf.pop();
                        self.mode = EditorMode::PromptWrite(buf);
                    }
                    TuiKey::Char(c) => {
                        buf.push(c as char);
                        self.mode = EditorMode::PromptWrite(buf);
                    }
                    _ => {}
                }
                return FudeEvent::Continue;
            }
            EditorMode::PromptSearch(mut buf) => {
                match key {
                    TuiKey::Enter => {
                        let needle = if buf.is_empty() {
                            self.last_search.clone()
                        } else {
                            buf
                        };
                        self.last_search = needle.clone();
                        self.search_from(&needle);
                        self.mode = EditorMode::Normal;
                    }
                    TuiKey::Esc | TuiKey::Ctrl(b'c') => {
                        self.mode = EditorMode::Normal;
                        self.status_msg = "Search cancelled".into();
                    }
                    TuiKey::Backspace => {
                        buf.pop();
                        self.mode = EditorMode::PromptSearch(buf);
                    }
                    TuiKey::Char(c) => {
                        buf.push(c as char);
                        self.mode = EditorMode::PromptSearch(buf);
                    }
                    _ => {}
                }
                return FudeEvent::Continue;
            }
            EditorMode::PromptGoTo(mut buf) => {
                match key {
                    TuiKey::Enter => {
                        if let Ok(line_no) = buf.trim().parse::<usize>() {
                            let target = line_no.saturating_sub(1).min(self.lines.len() - 1);
                            self.row = target;
                            self.col = self.col.min(self.lines[self.row].len());
                            self.status_msg = format!("Jumped to line {}", self.row + 1);
                        } else {
                            self.status_msg = "Invalid line number".into();
                        }
                        self.mode = EditorMode::Normal;
                    }
                    TuiKey::Esc | TuiKey::Ctrl(b'c') => {
                        self.mode = EditorMode::Normal;
                        self.status_msg = "Cancelled".into();
                    }
                    TuiKey::Backspace => {
                        buf.pop();
                        self.mode = EditorMode::PromptGoTo(buf);
                    }
                    TuiKey::Char(c) if c.is_ascii_digit() => {
                        buf.push(c as char);
                        self.mode = EditorMode::PromptGoTo(buf);
                    }
                    _ => {}
                }
                return FudeEvent::Continue;
            }
            EditorMode::Normal => {}
        }

        // Normal editing mode
        match key {
            TuiKey::Ctrl(b'x') => {
                if self.dirty {
                    self.mode = EditorMode::PromptExitSave;
                } else {
                    return FudeEvent::Exit;
                }
            }
            TuiKey::Ctrl(b'o') => {
                self.mode = EditorMode::PromptWrite(self.filename.clone());
            }
            TuiKey::Ctrl(b's') => {
                let path = self.filename.clone();
                self.save_now(storage, &path);
            }
            TuiKey::Ctrl(b'w') => {
                self.mode = EditorMode::PromptSearch(String::new());
            }
            TuiKey::Alt(b'w') => {
                let needle = self.last_search.clone();
                if needle.is_empty() {
                    self.status_msg = "No previous search".into();
                } else {
                    self.search_from(&needle);
                }
            }
            TuiKey::Ctrl(b'_') | TuiKey::Ctrl(b'-') => {
                self.mode = EditorMode::PromptGoTo(String::new());
            }
            TuiKey::Ctrl(b'g') => {
                self.mode = EditorMode::Help;
            }
            TuiKey::Ctrl(b'z') => self.do_undo(),
            TuiKey::Ctrl(b'y') => self.do_redo(),
            TuiKey::Ctrl(b'k') => {
                self.push_undo();
                self.cut_buf = self.lines[self.row].clone();
                if self.lines.len() > 1 {
                    self.lines.remove(self.row);
                    if self.row >= self.lines.len() {
                        self.row = self.lines.len() - 1;
                    }
                } else {
                    self.lines[0].clear();
                }
                self.col = self.col.min(self.lines[self.row].len());
                self.dirty = true;
                self.status_msg = "Cut line".into();
            }
            TuiKey::Ctrl(b'u') => {
                self.push_undo();
                let line = self.cut_buf.clone();
                self.lines.insert(self.row, line);
                self.row += 1;
                self.col = self.col.min(self.lines[self.row].len());
                self.dirty = true;
                self.status_msg = "Pasted line".into();
            }
            TuiKey::Up => {
                if self.row > 0 {
                    self.row -= 1;
                    self.col = self.col.min(self.lines[self.row].len());
                }
            }
            TuiKey::Down => {
                if self.row + 1 < self.lines.len() {
                    self.row += 1;
                    self.col = self.col.min(self.lines[self.row].len());
                }
            }
            TuiKey::Left => {
                if self.col > 0 {
                    self.col -= 1;
                } else if self.row > 0 {
                    self.row -= 1;
                    self.col = self.lines[self.row].len();
                }
            }
            TuiKey::Right => {
                if self.col < self.lines[self.row].len() {
                    self.col += 1;
                } else if self.row + 1 < self.lines.len() {
                    self.row += 1;
                    self.col = 0;
                }
            }
            TuiKey::Home | TuiKey::Ctrl(b'a') => self.col = 0,
            TuiKey::End | TuiKey::Ctrl(b'e') => self.col = self.lines[self.row].len(),
            TuiKey::PgUp => {
                let page = self.viewport_rows();
                self.row = self.row.saturating_sub(page);
                self.col = self.col.min(self.lines[self.row].len());
            }
            TuiKey::PgDn => {
                let page = self.viewport_rows();
                self.row = (self.row + page).min(self.lines.len() - 1);
                self.col = self.col.min(self.lines[self.row].len());
            }
            TuiKey::Enter => {
                self.push_undo();
                let tail = self.lines[self.row].split_off(self.col);
                self.row += 1;
                self.lines.insert(self.row, tail);
                self.col = 0;
                self.dirty = true;
            }
            TuiKey::Backspace => {
                if self.col > 0 {
                    self.push_undo();
                    self.col -= 1;
                    self.lines[self.row].remove(self.col);
                    self.dirty = true;
                } else if self.row > 0 {
                    self.push_undo();
                    let cur = self.lines.remove(self.row);
                    self.row -= 1;
                    self.col = self.lines[self.row].len();
                    self.lines[self.row].push_str(&cur);
                    self.dirty = true;
                }
            }
            TuiKey::Delete => {
                if self.col < self.lines[self.row].len() {
                    self.push_undo();
                    self.lines[self.row].remove(self.col);
                    self.dirty = true;
                } else if self.row + 1 < self.lines.len() {
                    self.push_undo();
                    let next = self.lines.remove(self.row + 1);
                    self.lines[self.row].push_str(&next);
                    self.dirty = true;
                }
            }
            TuiKey::Tab => {
                self.push_undo();
                self.lines[self.row].insert_str(self.col, "  ");
                self.col += 2;
                self.dirty = true;
            }
            TuiKey::Char(ch) => {
                self.push_undo();
                self.lines[self.row].insert(self.col, ch as char);
                self.col += 1;
                self.dirty = true;
            }
            _ => {}
        }

        FudeEvent::Continue
    }

    fn viewport_rows(&self) -> usize {
        self.screen.rows.saturating_sub(4).max(1)
    }

    fn gutter_width(&self) -> usize {
        5 // " 123 "
    }

    fn ensure_cursor_visible(&mut self) {
        let vp_h = self.viewport_rows();
        if self.row < self.scroll_y {
            self.scroll_y = self.row;
        } else if self.row >= self.scroll_y + vp_h {
            self.scroll_y = self.row - vp_h + 1;
        }

        let vp_w = self.screen.cols.saturating_sub(self.gutter_width()).max(1);
        if self.col < self.scroll_x {
            self.scroll_x = self.col;
        } else if self.col >= self.scroll_x + vp_w {
            self.scroll_x = self.col - vp_w + 1;
        }
    }

    /// Renders the full `nano`-style UI into the internal double buffer and returns minimal ANSI diff.
    pub fn render(&mut self) -> String {
        self.ensure_cursor_visible();
        let cols = self.screen.cols;
        let rows = self.screen.rows;
        let vp_h = self.viewport_rows();
        let gutter = self.gutter_width();

        self.screen.clear();

        // Row 0: Top title bar (reverse video)
        let title_style = Style::reverse();
        self.screen.fill_row(0, b' ', title_style);
        let mod_tag = if self.dirty { " [Modified]" } else { "" };
        let left = format!("  Fude 0.1  |  {}{}", self.filename, mod_tag);
        let right = format!(
            "Ln {}/{}, Col {}  ",
            self.row + 1,
            self.lines.len(),
            self.col + 1
        );
        self.screen.put_str(0, 0, &left, title_style);
        if cols > right.len() {
            self.screen
                .put_str(cols - right.len(), 0, &right, title_style);
        }

        if self.mode == EditorMode::Help {
            let help_lines = [
                "Fude (Tsundoku OS Config & Text Editor) - Quick Help",
                "",
                "  ^O / ^S    Write / Save file to BunkoFS",
                "  ^X         Exit Fude (prompts to save if modified)",
                "  ^W / M-W   Search forward / Repeat last search",
                "  ^K / ^U    Cut current line / Paste line",
                "  ^Z / ^Y    Undo / Redo edit",
                "  ^_         Jump to line number",
                "  Arrows     Move cursor (Home/End/^A/^E, PgUp/PgDn)",
                "",
                "Press any key to return to editor...",
            ];
            for (i, line) in help_lines.iter().enumerate() {
                if 1 + i < rows - 3 {
                    let st = if i == 0 {
                        Style::fg_bold(color::CYAN)
                    } else {
                        Style::DEFAULT
                    };
                    self.screen.put_str(2, 1 + i, line, st);
                }
            }
        } else {
            // Rows 1..1+vp_h: Editor viewport with line numbers + syntax highlighting
            let gutter_style = Style::fg(color::GRAY);
            for vy in 0..vp_h {
                let line_idx = self.scroll_y + vy;
                let screen_y = 1 + vy;
                if line_idx >= self.lines.len() {
                    self.screen.put_str(0, screen_y, "   ~ ", gutter_style);
                    continue;
                }
                let num = format!("{:>4} ", line_idx + 1);
                self.screen.put_str(0, screen_y, &num, gutter_style);

                let line_text = &self.lines[line_idx];
                let styles = highlight_line(line_text, self.syntax);
                let bytes = line_text.as_bytes();
                for vx in 0..(cols.saturating_sub(gutter)) {
                    let ch_idx = self.scroll_x + vx;
                    if ch_idx >= bytes.len() {
                        break;
                    }
                    let st = styles.get(ch_idx).copied().unwrap_or(Style::DEFAULT);
                    self.screen.set(gutter + vx, screen_y, bytes[ch_idx], st);
                }
            }
        }

        // Row rows-3: Status / prompt line
        let status_row = rows - 3;
        let (cursor_x, cursor_y) = match &self.mode {
            EditorMode::PromptWrite(buf) => {
                let p = format!("File Name to Write: {buf}");
                self.screen.fill_row(status_row, b' ', Style::reverse());
                self.screen.put_str(0, status_row, &p, Style::reverse());
                (p.len().min(cols - 1), status_row)
            }
            EditorMode::PromptSearch(buf) => {
                let p = format!("Search: {buf}");
                self.screen.fill_row(status_row, b' ', Style::reverse());
                self.screen.put_str(0, status_row, &p, Style::reverse());
                (p.len().min(cols - 1), status_row)
            }
            EditorMode::PromptGoTo(buf) => {
                let p = format!("Enter line number: {buf}");
                self.screen.fill_row(status_row, b' ', Style::reverse());
                self.screen.put_str(0, status_row, &p, Style::reverse());
                (p.len().min(cols - 1), status_row)
            }
            EditorMode::PromptExitSave => {
                let p = "Save modified buffer? (Y=Yes, N=No, C=Cancel)";
                self.screen.fill_row(status_row, b' ', Style::reverse());
                self.screen.put_str(0, status_row, p, Style::reverse());
                (p.len().min(cols - 1), status_row)
            }
            _ => {
                if !self.status_msg.is_empty() {
                    let msg = format!("[ {} ]", self.status_msg);
                    let start = cols.saturating_sub(msg.len()) / 2;
                    self.screen.put_str(start, status_row, &msg, Style::reverse());
                }
                let cx = gutter + self.col.saturating_sub(self.scroll_x);
                let cy = 1 + self.row.saturating_sub(self.scroll_y);
                (cx.min(cols - 1), cy.min(rows - 4))
            }
        };

        // Rows rows-2 and rows-1: Two-line nano shortcut cheat-sheet
        let r1 = rows - 2;
        let r2 = rows - 1;
        draw_shortcuts(
            &mut self.screen,
            r1,
            &[
                ("^G", "Help"),
                ("^O", "Write"),
                ("^W", "Search"),
                ("^K", "Cut"),
                ("^Z", "Undo"),
                ("^_", "GoTo"),
            ],
        );
        draw_shortcuts(
            &mut self.screen,
            r2,
            &[
                ("^X", "Exit"),
                ("^S", "QuickSave"),
                ("M-W", "Next"),
                ("^U", "Paste"),
                ("^Y", "Redo"),
            ],
        );

        self.screen.render_diff(cursor_x, cursor_y)
    }
}

fn draw_shortcuts(screen: &mut ScreenBuffer, row: usize, items: &[(&str, &str)]) {
    let mut x = 0usize;
    let key_st = Style::reverse();
    let lbl_st = Style::DEFAULT;
    for &(key, lbl) in items {
        if x + key.len() + 1 + lbl.len() >= screen.cols {
            break;
        }
        screen.put_str(x, row, key, key_st);
        x += key.len();
        screen.set(x, row, b' ', lbl_st);
        x += 1;
        screen.put_str(x, row, lbl, lbl_st);
        x += lbl.len().max(9) + 2;
    }
}

fn highlight_line(line: &str, syntax: SyntaxKind) -> Vec<Style> {
    let len = line.len();
    let mut out = vec![Style::DEFAULT; len];
    if syntax == SyntaxKind::Plain || len == 0 {
        return out;
    }

    let bytes = line.as_bytes();
    let trimmed = line.trim_start();

    // Full-line or inline comment (`# ...`) outside quotes
    let mut in_sq = false;
    let mut in_dq = false;
    let mut comment_at = len;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'\'' if !in_dq => {
                in_sq = !in_sq;
                out[i] = Style::fg(color::GREEN);
            }
            b'"' if !in_sq => {
                in_dq = !in_dq;
                out[i] = Style::fg(color::GREEN);
            }
            b'#' if !in_sq && !in_dq => {
                comment_at = i;
                break;
            }
            _ if in_sq || in_dq => out[i] = Style::fg(color::GREEN),
            _ => {}
        }
    }
    for cell in out.iter_mut().take(len).skip(comment_at) {
        *cell = Style::fg(color::GRAY);
    }

    match syntax {
        SyntaxKind::SatsuToml => {
            if trimmed.starts_with('[') && comment_at > 0 {
                for cell in out.iter_mut().take(comment_at) {
                    *cell = Style::fg_bold(color::CYAN);
                }
            } else if let Some(eq) = line[..comment_at].find('=') {
                for cell in out.iter_mut().take(eq) {
                    *cell = Style::fg_bold(color::YELLOW);
                }
            }
        }
        SyntaxKind::YomiScript => {
            const KW: &[&str] = &[
                "if", "then", "else", "fi", "for", "in", "do", "done", "while", "echo", "mkdir",
                "cat", "grep", "ls", "cd", "nodes", "graph", "wire", "tap", "swap",
            ];
            let mut i = 0;
            while i < comment_at {
                if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
                    let start = i;
                    while i < comment_at && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                        i += 1;
                    }
                    let word = &line[start..i];
                    if KW.contains(&word) && out[start] == Style::DEFAULT {
                        let st = if matches!(
                            word,
                            "if" | "then" | "else" | "fi" | "for" | "in" | "do" | "done" | "while"
                        ) {
                            Style::fg_bold(color::MAGENTA)
                        } else {
                            Style::fg(color::CYAN)
                        };
                        for cell in out.iter_mut().take(i).skip(start) {
                            *cell = st;
                        }
                    }
                } else {
                    i += 1;
                }
            }
        }
        SyntaxKind::Plain => {}
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MemStorage {
        saved: Option<(String, String)>,
    }

    impl FudeStorage for MemStorage {
        fn save_file(&mut self, path: &str, data: &[u8]) -> Result<(), i32> {
            self.saved = Some((path.to_string(), String::from_utf8_lossy(data).into_owned()));
            Ok(())
        }
    }

    #[test]
    fn search_edit_undo_save_and_exit_workflow() {
        let mut st = MemStorage { saved: None };
        let mut ed = FudeEditor::new(
            "/home/user/boot.satsu.toml",
            "[profile]\nname = \"old\"\n# marker_here\n",
            80,
            24,
        );

        // Ctrl+W -> search "old" -> Enter
        ed.handle_key(TuiKey::Ctrl(b'w'), &mut st);
        for &b in b"old" {
            ed.handle_key(TuiKey::Char(b), &mut st);
        }
        ed.handle_key(TuiKey::Enter, &mut st);
        assert_eq!(ed.row, 1);
        assert_eq!(ed.col, 8);

        // Delete "old" and type "new"
        for _ in 0..3 {
            ed.handle_key(TuiKey::Delete, &mut st);
        }
        for &b in b"new" {
            ed.handle_key(TuiKey::Char(b), &mut st);
        }
        assert!(ed.dirty);
        assert_eq!(ed.lines[1], "name = \"new\"");

        // Ctrl+O -> Enter (save) -> Ctrl+X (exit)
        ed.handle_key(TuiKey::Ctrl(b'o'), &mut st);
        ed.handle_key(TuiKey::Enter, &mut st);
        assert!(!ed.dirty);
        assert_eq!(ed.handle_key(TuiKey::Ctrl(b'x'), &mut st), FudeEvent::Exit);

        let (path, content) = st.saved.expect("file saved");
        assert_eq!(path, "/home/user/boot.satsu.toml");
        assert!(content.contains("name = \"new\""));
    }
}
