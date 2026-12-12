#![no_std]
#![deny(unsafe_code)]

//! Lightweight `#![no_std]` terminal TUI library (`tsundoku-tui`).
//!
//! Provides a double-buffered character cell grid with minimal diff-based ANSI/VT
//! rendering over `CONSOLE_TEXT_V1` and unified `KeyEventPayload` decoding.

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use tsundoku_abi::{KeyEventPayload, KeyModifiers};

/// Standard ANSI SGR color indices (`0..=15`, plus `DEFAULT = 255`).
pub mod color {
    pub const BLACK: u8 = 0;
    pub const RED: u8 = 1;
    pub const GREEN: u8 = 2;
    pub const YELLOW: u8 = 3;
    pub const BLUE: u8 = 4;
    pub const MAGENTA: u8 = 5;
    pub const CYAN: u8 = 6;
    pub const WHITE: u8 = 7;
    pub const GRAY: u8 = 8;
    pub const BRIGHT_RED: u8 = 9;
    pub const BRIGHT_GREEN: u8 = 10;
    pub const BRIGHT_YELLOW: u8 = 11;
    pub const BRIGHT_BLUE: u8 = 12;
    pub const BRIGHT_MAGENTA: u8 = 13;
    pub const BRIGHT_CYAN: u8 = 14;
    pub const BRIGHT_WHITE: u8 = 15;
    pub const DEFAULT: u8 = 255;
}

/// Visual style for a terminal cell.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Style {
    pub fg: u8,
    pub bg: u8,
    pub bold: bool,
    pub reverse: bool,
}

impl Style {
    pub const DEFAULT: Self = Self {
        fg: color::DEFAULT,
        bg: color::DEFAULT,
        bold: false,
        reverse: false,
    };

    pub const fn fg(fg: u8) -> Self {
        Self {
            fg,
            bg: color::DEFAULT,
            bold: false,
            reverse: false,
        }
    }

    pub const fn fg_bold(fg: u8) -> Self {
        Self {
            fg,
            bg: color::DEFAULT,
            bold: true,
            reverse: false,
        }
    }

    pub const fn reverse() -> Self {
        Self {
            fg: color::DEFAULT,
            bg: color::DEFAULT,
            bold: false,
            reverse: true,
        }
    }
}

/// Single character cell inside [`ScreenBuffer`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: u8,
    pub style: Style,
}

impl Cell {
    pub const BLANK: Self = Self {
        ch: b' ',
        style: Style::DEFAULT,
    };
}

/// Double-buffered terminal cell grid supporting minimal ANSI diff rendering.
pub struct ScreenBuffer {
    pub cols: usize,
    pub rows: usize,
    front: Vec<Cell>,
    back: Vec<Cell>,
    force_full: bool,
}

impl ScreenBuffer {
    pub fn new(cols: usize, rows: usize) -> Self {
        let len = cols * rows;
        Self {
            cols,
            rows,
            front: vec![Cell::BLANK; len],
            back: vec![Cell::BLANK; len],
            force_full: true,
        }
    }

    pub fn invalidate(&mut self) {
        self.force_full = true;
    }

    pub fn clear(&mut self) {
        self.back.fill(Cell::BLANK);
    }

    pub fn set(&mut self, col: usize, row: usize, ch: u8, style: Style) {
        if col < self.cols && row < self.rows {
            let safe_ch = if (0x20..=0x7E).contains(&ch) {
                ch
            } else {
                b' '
            };
            self.back[row * self.cols + col] = Cell { ch: safe_ch, style };
        }
    }

    pub fn fill_row(&mut self, row: usize, ch: u8, style: Style) {
        if row >= self.rows {
            return;
        }
        let start = row * self.cols;
        for c in 0..self.cols {
            self.back[start + c] = Cell { ch, style };
        }
    }

    pub fn put_str(&mut self, col: usize, row: usize, text: &str, style: Style) {
        if row >= self.rows {
            return;
        }
        for (i, &b) in text.as_bytes().iter().enumerate() {
            let x = col + i;
            if x >= self.cols {
                break;
            }
            self.set(x, row, b, style);
        }
    }

    /// Computes minimal ANSI/VT escape sequences to update `front` -> `back` and position cursor.
    pub fn render_diff(&mut self, cursor_col: usize, cursor_row: usize) -> String {
        let mut out = String::new();
        if self.force_full {
            out.push_str("\x1b[0m\x1b[2J");
        }

        let mut cur_style: Option<Style> = None;

        for r in 0..self.rows {
            let mut c = 0usize;
            while c < self.cols {
                let idx = r * self.cols + c;
                if self.force_full {
                    self.front[idx] = Cell::BLANK;
                }
                if self.back[idx] == self.front[idx] {
                    c += 1;
                    continue;
                }
                // Move cursor to 1-indexed `(r+1, c+1)` and emit contiguous changed run.
                out.push_str(&format!("\x1b[{};{}H", r + 1, c + 1));
                while c < self.cols {
                    let i = r * self.cols + c;
                    if self.force_full {
                        self.front[i] = Cell::BLANK;
                    }
                    if self.back[i] == self.front[i] {
                        break;
                    }
                    let cell = self.back[i];
                    if cur_style != Some(cell.style) {
                        push_sgr(&mut out, cell.style);
                        cur_style = Some(cell.style);
                    }
                    out.push(cell.ch as char);
                    self.front[i] = cell;
                    c += 1;
                }
            }
        }

        self.force_full = false;
        out.push_str("\x1b[0m");
        let cr = cursor_row.min(self.rows.saturating_sub(1)) + 1;
        let cc = cursor_col.min(self.cols.saturating_sub(1)) + 1;
        out.push_str(&format!("\x1b[{cr};{cc}H"));
        out
    }
}

fn push_sgr(out: &mut String, s: Style) {
    out.push_str("\x1b[0");
    if s.bold {
        out.push_str(";1");
    }
    if s.reverse {
        out.push_str(";7");
    }
    if s.fg != color::DEFAULT {
        if s.fg < 8 {
            out.push_str(&format!(";{}", 30 + s.fg));
        } else if s.fg < 16 {
            out.push_str(&format!(";{}", 90 + (s.fg - 8)));
        }
    }
    if s.bg != color::DEFAULT {
        if s.bg < 8 {
            out.push_str(&format!(";{}", 40 + s.bg));
        } else if s.bg < 16 {
            out.push_str(&format!(";{}", 100 + (s.bg - 8)));
        }
    }
    out.push('m');
}

/// Normalized high-level TUI key event decoded from [`KeyEventPayload`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TuiKey {
    Char(u8),
    Enter,
    Backspace,
    Delete,
    Tab,
    Esc,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PgUp,
    PgDn,
    Ctrl(u8),
    Alt(u8),
}

/// Decodes a raw `Shiori` [`KeyEventPayload`] into a [`TuiKey`] (ignoring key releases).
pub fn decode_key_event(ev: &KeyEventPayload) -> Option<TuiKey> {
    if ev.pressed == 0 {
        return None;
    }
    let ext = ev.modifiers.contains(KeyModifiers::EXTENDED);
    let ctrl = ev.modifiers.contains(KeyModifiers::CTRL);
    let alt = ev.modifiers.contains(KeyModifiers::ALT);

    if ext {
        return match ev.scancode {
            0x48 => Some(TuiKey::Up),
            0x50 => Some(TuiKey::Down),
            0x4B => Some(TuiKey::Left),
            0x4D => Some(TuiKey::Right),
            0x47 => Some(TuiKey::Home),
            0x4F => Some(TuiKey::End),
            0x49 => Some(TuiKey::PgUp),
            0x51 => Some(TuiKey::PgDn),
            0x53 => Some(TuiKey::Delete),
            _ => None,
        };
    }

    if ctrl {
        let ch = (ev.codepoint as u8).to_ascii_lowercase();
        if ch != 0 {
            return Some(TuiKey::Ctrl(ch));
        }
        return None;
    }

    if alt {
        let ch = (ev.codepoint as u8).to_ascii_lowercase();
        if ch != 0 {
            return Some(TuiKey::Alt(ch));
        }
        return None;
    }

    match ev.codepoint {
        0x0A => Some(TuiKey::Enter),
        0x08 => Some(TuiKey::Backspace),
        0x09 => Some(TuiKey::Tab),
        0x1B => Some(TuiKey::Esc),
        0x20..=0x7E => Some(TuiKey::Char(ev.codepoint as u8)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_buffer_emits_only_minimal_diffs() {
        let mut scr = ScreenBuffer::new(20, 4);
        scr.put_str(0, 0, "hello", Style::DEFAULT);
        let first = scr.render_diff(5, 0);
        assert!(first.contains("\x1b[2J"));
        assert!(first.contains("hello"));

        // Second render with identical content must NOT clear screen or re-emit "hello".
        let second = scr.render_diff(5, 0);
        assert!(!second.contains("\x1b[2J"));
        assert!(!second.contains("hello"));

        // Change a single cell -> diff only updates that cell!
        scr.set(1, 0, b'a', Style::fg(color::GREEN));
        let third = scr.render_diff(2, 0);
        assert!(third.contains("\x1b[1;2H"));
        assert!(third.contains('a'));
        assert!(!third.contains("hello"));
    }
}
