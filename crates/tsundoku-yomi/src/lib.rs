#![no_std]
#![deny(unsafe_code)]

//! **Yomi (読み)** — Tsundoku OS interactive graph shell engine (`#![no_std]` + `alloc`).
//!
//! Combines familiar `bash`-style ergonomics (line editing, history, `Tab` completion,
//! variables, quotes, `$(...)`, pipes, redirections, `if`/`for`/`while` scripting, and
//! filesystem utilities over `BunkoFS`) with native Patchbay commands (`nodes`, `graph`,
//! `wire`, `tap`, `swap`, `profile`).

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Built-in commands used for `help` and `Tab` completion.
pub const BUILTIN_COMMANDS: &[&str] = &[
    "alias", "cat", "cd", "clear", "cp", "date", "df", "dmesg", "du", "echo", "env", "export",
    "false", "fetch", "find", "free", "fude", "graph", "grep", "head", "help", "history", "kill",
    "ls", "lsblk", "lspci", "mkdir", "monitor", "mv", "nano", "neofetch", "nodes", "pause",
    "poweroff", "profile", "ps", "pwd", "qos", "rand", "reboot", "restore", "resume", "rm", "run",
    "source", "stat", "swap", "sync", "sysinfo", "tap", "test", "top", "touch", "trash", "tree",
    "true", "uname", "unset", "unwire", "uptime", "wc", "wire",
];

/// Host environment abstraction implemented by Ring 3 `nodes/yomi` (over `BunkoFS` + `Shisho`
/// + `fb-console`) and by in-memory mocks in host unit tests.
pub trait YomiHost {
    fn fs_stat(&mut self, path: &str) -> Result<(u64, u64, bool), i32>;
    fn fs_read_file(&mut self, path: &str) -> Result<Vec<u8>, i32>;
    fn fs_write_file(&mut self, path: &str, data: &[u8], append: bool) -> Result<(), i32>;
    fn fs_readdir(&mut self, path: &str) -> Result<Vec<(String, bool, u64)>, i32>;
    fn fs_mkdir(&mut self, path: &str) -> Result<(), i32>;
    fn fs_unlink(&mut self, path: &str) -> Result<(), i32>;
    fn fs_rename(&mut self, old_path: &str, new_path: &str) -> Result<(), i32>;
    fn fs_sync(&mut self) -> Result<(), i32>;
    /// Returns `(total_blocks, used_blocks, generation, inode_count, used_inodes, block_size)`.
    fn fs_statfs(&mut self) -> Result<(u64, u64, u64, u32, u32, u32), i32> {
        Err(-6)
    }
    fn shisho_command(&mut self, cmd: &str) -> Result<String, i32>;
    fn open_editor(&mut self, _path: &str) -> Result<(), i32> {
        Err(-6)
    }
    fn write_stdout(&mut self, text: &str);
}

/// Interactive line editor supporting cursor navigation, kill shortcuts, history, and `Tab`.
#[derive(Default)]
pub struct LineEditor {
    pub buf: Vec<u8>,
    pub cursor: usize,
    hist_idx: Option<usize>,
}

/// Action returned by [`LineEditor`] for the terminal frontend to render or execute.
#[derive(Debug, PartialEq, Eq)]
pub enum EditAction {
    Redraw,
    Submit(String),
    ClearScreen,
    None,
}

impl LineEditor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&self) -> &str {
        core::str::from_utf8(&self.buf).unwrap_or("")
    }

    pub fn insert_char(&mut self, ch: u8) -> EditAction {
        if self.buf.len() >= 255 {
            return EditAction::None;
        }
        self.buf.insert(self.cursor, ch);
        self.cursor += 1;
        EditAction::Redraw
    }

    pub fn backspace(&mut self) -> EditAction {
        if self.cursor == 0 {
            return EditAction::None;
        }
        self.cursor -= 1;
        self.buf.remove(self.cursor);
        EditAction::Redraw
    }

    pub fn delete(&mut self) -> EditAction {
        if self.cursor >= self.buf.len() {
            return EditAction::None;
        }
        self.buf.remove(self.cursor);
        EditAction::Redraw
    }

    pub fn move_left(&mut self) -> EditAction {
        if self.cursor > 0 {
            self.cursor -= 1;
            EditAction::Redraw
        } else {
            EditAction::None
        }
    }

    pub fn move_right(&mut self) -> EditAction {
        if self.cursor < self.buf.len() {
            self.cursor += 1;
            EditAction::Redraw
        } else {
            EditAction::None
        }
    }

    pub fn move_home(&mut self) -> EditAction {
        self.cursor = 0;
        EditAction::Redraw
    }

    pub fn move_end(&mut self) -> EditAction {
        self.cursor = self.buf.len();
        EditAction::Redraw
    }

    pub fn kill_to_eol(&mut self) -> EditAction {
        self.buf.truncate(self.cursor);
        EditAction::Redraw
    }

    pub fn kill_to_sol(&mut self) -> EditAction {
        self.buf.drain(0..self.cursor);
        self.cursor = 0;
        EditAction::Redraw
    }

    pub fn kill_prev_word(&mut self) -> EditAction {
        if self.cursor == 0 {
            return EditAction::None;
        }
        let mut start = self.cursor;
        while start > 0 && self.buf[start - 1] == b' ' {
            start -= 1;
        }
        while start > 0 && self.buf[start - 1] != b' ' {
            start -= 1;
        }
        self.buf.drain(start..self.cursor);
        self.cursor = start;
        EditAction::Redraw
    }

    pub fn history_prev(&mut self, history: &[String]) -> EditAction {
        if history.is_empty() {
            return EditAction::None;
        }
        let next = match self.hist_idx {
            None => history.len() - 1,
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.hist_idx = Some(next);
        self.buf = history[next].as_bytes().to_vec();
        self.cursor = self.buf.len();
        EditAction::Redraw
    }

    pub fn history_next(&mut self, history: &[String]) -> EditAction {
        let Some(idx) = self.hist_idx else {
            return EditAction::None;
        };
        if idx + 1 < history.len() {
            let next = idx + 1;
            self.hist_idx = Some(next);
            self.buf = history[next].as_bytes().to_vec();
            self.cursor = self.buf.len();
        } else {
            self.hist_idx = None;
            self.buf.clear();
            self.cursor = 0;
        }
        EditAction::Redraw
    }

    pub fn submit(&mut self) -> EditAction {
        let line = String::from_utf8_lossy(&self.buf).into_owned();
        self.buf.clear();
        self.cursor = 0;
        self.hist_idx = None;
        EditAction::Submit(line)
    }

    /// Completes the token immediately before `cursor` using `candidates`.
    pub fn tab_complete(&mut self, candidates: &[String]) -> EditAction {
        let mut tok_start = self.cursor;
        while tok_start > 0 && self.buf[tok_start - 1] != b' ' {
            tok_start -= 1;
        }
        let prefix = core::str::from_utf8(&self.buf[tok_start..self.cursor]).unwrap_or("");
        let matches: Vec<&String> = candidates
            .iter()
            .filter(|c| c.starts_with(prefix))
            .collect();
        if matches.is_empty() {
            return EditAction::None;
        }
        let chosen = if matches.len() == 1 {
            matches[0].as_str()
        } else {
            longest_common_prefix(&matches)
        };
        if chosen.len() <= prefix.len() {
            return EditAction::None;
        }
        let suffix = &chosen[prefix.len()..];
        for (i, &b) in suffix.as_bytes().iter().enumerate() {
            self.buf.insert(self.cursor + i, b);
        }
        self.cursor += suffix.len();
        if matches.len() == 1 && !chosen.ends_with('/') {
            self.buf.insert(self.cursor, b' ');
            self.cursor += 1;
        }
        EditAction::Redraw
    }
}

fn longest_common_prefix<'a>(items: &[&'a String]) -> &'a str {
    let first = items[0].as_bytes();
    let mut len = first.len();
    for item in &items[1..] {
        let b = item.as_bytes();
        let mut i = 0;
        while i < len && i < b.len() && first[i] == b[i] {
            i += 1;
        }
        len = i;
    }
    core::str::from_utf8(&first[..len]).unwrap_or("")
}

/// Core Yomi shell state and evaluator.
pub struct YomiShell {
    pub cwd: String,
    pub vars: BTreeMap<String, String>,
    pub aliases: BTreeMap<String, String>,
    pub history: Vec<String>,
    pub last_status: i32,
}

impl Default for YomiShell {
    fn default() -> Self {
        Self::new()
    }
}

impl YomiShell {
    pub fn new() -> Self {
        let mut vars = BTreeMap::new();
        vars.insert("OS".into(), "Tsundoku".into());
        vars.insert("SHELL".into(), "yomi".into());
        vars.insert("USER".into(), "user".into());
        vars.insert("HOME".into(), "/".into());

        let mut aliases = BTreeMap::new();
        aliases.insert("ll".into(), "ls -l".into());
        aliases.insert("cls".into(), "clear".into());

        Self {
            cwd: "/".into(),
            vars,
            aliases,
            history: Vec::new(),
            last_status: 0,
        }
    }

    /// Formats the colorful ANSI prompt (`yomi:/path$ `).
    pub fn prompt(&self) -> String {
        format!(
            "\x1b[1;36myomi\x1b[0m:\x1b[1;33m{}\x1b[0m$ ",
            self.cwd
        )
    }

    /// Loads command history from `.yomi_history` on `BunkoFS` if present.
    pub fn load_history(&mut self, host: &mut dyn YomiHost) {
        if let Ok(bytes) = host.fs_read_file("/.yomi_history") {
            let text = String::from_utf8_lossy(&bytes);
            for line in text.lines() {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    self.history.push(trimmed.to_string());
                }
            }
            if self.history.len() > 64 {
                let drop = self.history.len() - 64;
                self.history.drain(0..drop);
            }
        }
    }

    /// Records a non-empty command in memory and appends it to `/.yomi_history`.
    pub fn record_history(&mut self, host: &mut dyn YomiHost, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().is_some_and(|l| l == trimmed) {
            return;
        }
        self.history.push(trimmed.to_string());
        if self.history.len() > 64 {
            self.history.remove(0);
        }
        let mut entry = String::from(trimmed);
        entry.push('\n');
        let _ = host.fs_write_file("/.yomi_history", entry.as_bytes(), true);
    }

    /// Returns completion candidates for the current input line (builtins + cwd files/dirs).
    pub fn completion_candidates(&self, host: &mut dyn YomiHost, input: &str) -> Vec<String> {
        let is_first_word = !input.trim_start().contains(' ');
        let mut out = Vec::new();
        if is_first_word {
            for &cmd in BUILTIN_COMMANDS {
                out.push(cmd.to_string());
            }
        }
        if let Ok(entries) = host.fs_readdir(&self.cwd) {
            for (name, is_dir, _) in entries {
                if is_dir {
                    out.push(format!("{name}/"));
                } else {
                    out.push(name);
                }
            }
        }
        out
    }

    /// Resolves a user path against `self.cwd`, normalizing `.` and `..` cleanly.
    pub fn resolve_path(&self, raw: &str) -> String {
        if raw.is_empty() || raw == "~" {
            return "/".into();
        }
        let combined = if raw.starts_with('/') {
            raw.to_string()
        } else if self.cwd == "/" {
            format!("/{raw}")
        } else {
            format!("{}/{raw}", self.cwd)
        };
        // Preserve explicit `..` escape attempts above root so BunkoFS SubtreeCap can reject them!
        if raw.starts_with("..") && self.cwd == "/" {
            return raw.to_string();
        }
        let mut parts: Vec<&str> = Vec::new();
        for comp in combined.split('/') {
            match comp {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                other => parts.push(other),
            }
        }
        if parts.is_empty() {
            "/".into()
        } else {
            format!("/{}", parts.join("/"))
        }
    }

    /// Executes a multi-line `*.yomi` script supporting `if/then/else/fi`, `for/do/done`, `while/do/done`.
    pub fn eval_script(&mut self, host: &mut dyn YomiHost, script: &str) -> i32 {
        let (status, out) = self.eval_script_captured(host, script);
        if !out.is_empty() {
            host.write_stdout(&out);
        }
        status
    }

    /// Executes a multi-line `*.yomi` script and returns `(exit_status, captured_stdout)`.
    pub fn eval_script_captured(&mut self, host: &mut dyn YomiHost, script: &str) -> (i32, String) {
        let lines: Vec<&str> = script.lines().collect();
        self.exec_block(host, &lines, 0, lines.len())
    }

    fn exec_block(
        &mut self,
        host: &mut dyn YomiHost,
        lines: &[&str],
        start: usize,
        end: usize,
    ) -> (i32, String) {
        let mut i = start;
        let mut status = 0;
        let mut out_all = String::new();

        while i < end {
            let trimmed = strip_inline_comment(lines[i]).trim();
            if trimmed.is_empty() {
                i += 1;
                continue;
            }

            // `if <cond> [; then]` ... `[else ...]` ... `fi`
            if let Some(rest) = trimmed.strip_prefix("if ") {
                let cond_str = rest.trim_end_matches("; then").trim();
                let mut body_start = i + 1;
                if body_start < end && lines[body_start].trim() == "then" {
                    body_start += 1;
                }
                if let Some((else_idx, fi_idx)) = find_matching_if(lines, body_start, end) {
                    let cond_status = self.eval_line_captured(host, cond_str).0;
                    if cond_status == 0 {
                        let then_end = else_idx.unwrap_or(fi_idx);
                        let (st, o) = self.exec_block(host, lines, body_start, then_end);
                        status = st;
                        out_all.push_str(&o);
                    } else if let Some(el) = else_idx {
                        let (st, o) = self.exec_block(host, lines, el + 1, fi_idx);
                        status = st;
                        out_all.push_str(&o);
                    } else {
                        status = 0;
                    }
                    self.last_status = status;
                    i = fi_idx + 1;
                    continue;
                }
            }

            // `for <var> in <items...> [; do]` ... `done`
            if let Some(rest) = trimmed.strip_prefix("for ")
                && let Some((var_part, items_part)) = rest.split_once(" in ")
            {
                let var_name = var_part.trim();
                let items_str = items_part.trim_end_matches("; do").trim();
                let mut body_start = i + 1;
                if body_start < end && lines[body_start].trim() == "do" {
                    body_start += 1;
                }
                if let Some(done_idx) = find_matching_done(lines, body_start, end) {
                    let expanded_items = self.expand_text(host, items_str);
                    for item in expanded_items.split_whitespace() {
                        self.vars.insert(var_name.to_string(), item.to_string());
                        let (st, o) = self.exec_block(host, lines, body_start, done_idx);
                        status = st;
                        out_all.push_str(&o);
                    }
                    self.last_status = status;
                    i = done_idx + 1;
                    continue;
                }
            }

            // `while <cond> [; do]` ... `done`
            if let Some(rest) = trimmed.strip_prefix("while ") {
                let cond_str = rest.trim_end_matches("; do").trim();
                let mut body_start = i + 1;
                if body_start < end && lines[body_start].trim() == "do" {
                    body_start += 1;
                }
                if let Some(done_idx) = find_matching_done(lines, body_start, end) {
                    let mut iters = 0usize;
                    while iters < 256 && self.eval_line_captured(host, cond_str).0 == 0 {
                        let (st, o) = self.exec_block(host, lines, body_start, done_idx);
                        status = st;
                        out_all.push_str(&o);
                        iters += 1;
                    }
                    self.last_status = status;
                    i = done_idx + 1;
                    continue;
                }
            }

            let (st, o) = self.eval_line_captured(host, trimmed);
            status = st;
            out_all.push_str(&o);
            i += 1;
        }
        (status, out_all)
    }

    /// Executes a single command line (supporting `;`, `&&`, `|`, `>`, `>>`, `<`, `$(...)`, vars).
    pub fn eval_line(&mut self, host: &mut dyn YomiHost, raw_line: &str) -> i32 {
        let (status, out) = self.eval_line_captured(host, raw_line);
        if !out.is_empty() {
            host.write_stdout(&out);
        }
        status
    }

    /// Evaluates a single command line and returns `(exit_status, captured_stdout)`.
    pub fn eval_line_captured(&mut self, host: &mut dyn YomiHost, raw_line: &str) -> (i32, String) {
        let clean = strip_inline_comment(raw_line).trim();
        if clean.is_empty() {
            return (0, String::new());
        }

        let mut total_out = String::new();
        let mut status = 0;

        for stmt in split_outside_quotes(clean, ';') {
            let s = stmt.trim();
            if s.is_empty() {
                continue;
            }
            let (st, out) = self.eval_pipeline(host, s);
            total_out.push_str(&out);
            status = st;
            self.last_status = st;
        }

        (status, total_out)
    }

    fn eval_pipeline(&mut self, host: &mut dyn YomiHost, stmt: &str) -> (i32, String) {
        let stages = split_outside_quotes(stmt, '|');
        let mut piped_in = String::new();
        let mut last_status = 0;

        for (idx, stage_raw) in stages.iter().enumerate() {
            let stage = stage_raw.trim();
            if stage.is_empty() {
                continue;
            }
            let expanded_alias = self.apply_alias(stage);
            let tokens = self.tokenize_and_expand(host, &expanded_alias);
            if tokens.is_empty() {
                continue;
            }

            // Pure variable assignment `FOO=bar` (when only 1 token and contains `=`)
            if tokens.len() == 1
                && let Some((k, v)) = tokens[0].split_once('=')
                && is_valid_ident(k)
            {
                self.vars.insert(k.to_string(), v.to_string());
                last_status = 0;
                piped_in.clear();
                continue;
            }

            // Parse redirections (`>`, `>>`, `<`)
            let mut argv: Vec<String> = Vec::new();
            let mut redir_out: Option<(String, bool)> = None;
            let mut redir_in: Option<String> = None;
            let mut t = 0usize;
            while t < tokens.len() {
                match tokens[t].as_str() {
                    ">" if t + 1 < tokens.len() => {
                        redir_out = Some((tokens[t + 1].clone(), false));
                        t += 2;
                    }
                    ">>" if t + 1 < tokens.len() => {
                        redir_out = Some((tokens[t + 1].clone(), true));
                        t += 2;
                    }
                    "<" if t + 1 < tokens.len() => {
                        redir_in = Some(tokens[t + 1].clone());
                        t += 2;
                    }
                    _ => {
                        argv.push(tokens[t].clone());
                        t += 1;
                    }
                }
            }

            if let Some(in_file) = redir_in {
                let resolved = self.resolve_path(&in_file);
                match host.fs_read_file(&resolved) {
                    Ok(bytes) => piped_in = String::from_utf8_lossy(&bytes).into_owned(),
                    Err(e) => {
                        return (
                            1,
                            format!("yomi: {in_file}: read error ({e})\n"),
                        );
                    }
                }
            }

            if argv.is_empty() {
                continue;
            }

            let (st, stage_out) = self.exec_builtin(host, &argv, &piped_in);
            last_status = st;

            if let Some((out_file, append)) = redir_out {
                let resolved = self.resolve_path(&out_file);
                if let Err(e) = host.fs_write_file(&resolved, stage_out.as_bytes(), append) {
                    return (
                        1,
                        format!("yomi: {out_file}: write error ({e})\n"),
                    );
                }
                piped_in.clear();
            } else if idx + 1 < stages.len() {
                piped_in = stage_out;
            } else {
                return (last_status, stage_out);
            }
        }

        (last_status, piped_in)
    }

    fn apply_alias(&self, stage: &str) -> String {
        let mut iter = stage.splitn(2, char::is_whitespace);
        let first = iter.next().unwrap_or("");
        if let Some(expansion) = self.aliases.get(first) {
            if let Some(rest) = iter.next() {
                format!("{expansion} {rest}")
            } else {
                expansion.clone()
            }
        } else {
            stage.to_string()
        }
    }

    fn expand_text(&mut self, host: &mut dyn YomiHost, input: &str) -> String {
        let mut out = String::new();
        let bytes = input.as_bytes();
        let mut i = 0;

        while i < bytes.len() {
            if bytes[i] == b'$' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'?' {
                    out.push_str(&format!("{}", self.last_status));
                    i += 2;
                    continue;
                }
                if i + 1 < bytes.len()
                    && bytes[i + 1] == b'('
                    && let Some(close) = find_matching_paren(input, i + 2)
                {
                    let sub = &input[i + 2..close];
                    let (_, sub_out) = self.eval_line_captured(host, sub);
                    out.push_str(sub_out.trim_end_matches(['\r', '\n']));
                    i = close + 1;
                    continue;
                }
                if i + 1 < bytes.len()
                    && bytes[i + 1] == b'{'
                    && let Some(rel) = input[i + 2..].find('}')
                {
                    let name = &input[i + 2..i + 2 + rel];
                    if let Some(val) = self.vars.get(name) {
                        out.push_str(val);
                    }
                    i = i + 2 + rel + 1;
                    continue;
                }
                let start = i + 1;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                if end > start {
                    let name = &input[start..end];
                    if let Some(val) = self.vars.get(name) {
                        out.push_str(val);
                    }
                    i = end;
                    continue;
                }
            }
            out.push(bytes[i] as char);
            i += 1;
        }
        out
    }

    fn tokenize_and_expand(&mut self, host: &mut dyn YomiHost, line: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        let mut cur = String::new();
        let mut in_token = false;
        let bytes = line.as_bytes();
        let mut i = 0;

        while i < bytes.len() {
            match bytes[i] {
                b' ' | b'\t' => {
                    if in_token {
                        tokens.push(core::mem::take(&mut cur));
                        in_token = false;
                    }
                    i += 1;
                }
                b'\'' => {
                    in_token = true;
                    i += 1;
                    let start = i;
                    while i < bytes.len() && bytes[i] != b'\'' {
                        i += 1;
                    }
                    cur.push_str(&line[start..i]);
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                b'"' => {
                    in_token = true;
                    i += 1;
                    let start = i;
                    while i < bytes.len() && bytes[i] != b'"' {
                        i += 1;
                    }
                    let expanded = self.expand_text(host, &line[start..i]);
                    cur.push_str(&expanded);
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'>' => {
                    if in_token {
                        tokens.push(core::mem::take(&mut cur));
                        in_token = false;
                    }
                    tokens.push("->".into());
                    i += 2;
                }
                b'>' => {
                    if in_token {
                        tokens.push(core::mem::take(&mut cur));
                        in_token = false;
                    }
                    if i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                        tokens.push(">>".into());
                        i += 2;
                    } else {
                        tokens.push(">".into());
                        i += 1;
                    }
                }
                b'<' => {
                    if in_token {
                        tokens.push(core::mem::take(&mut cur));
                        in_token = false;
                    }
                    tokens.push("<".into());
                    i += 1;
                }
                _ => {
                    in_token = true;
                    let start = i;
                    while i < bytes.len()
                        && !matches!(bytes[i], b' ' | b'\t' | b'\'' | b'"' | b'>' | b'<')
                    {
                        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                            break;
                        }
                        if bytes[i] == b'$'
                            && i + 1 < bytes.len()
                            && bytes[i + 1] == b'('
                            && let Some(close) = find_matching_paren(line, i + 2)
                        {
                            i = close + 1;
                            continue;
                        }
                        i += 1;
                    }
                    let expanded = self.expand_text(host, &line[start..i]);
                    cur.push_str(&expanded);
                }
            }
        }
        if in_token {
            tokens.push(cur);
        }
        tokens
    }

    fn exec_builtin(
        &mut self,
        host: &mut dyn YomiHost,
        argv: &[String],
        stdin: &str,
    ) -> (i32, String) {
        let cmd = argv[0].as_str();
        let args = &argv[1..];

        match cmd {
            "help" => (
                0,
                String::from(
                    "\x1b[1;36mYomi\x1b[0m (Tsundoku OS Graph Shell M6)\n\
                     Files (BunkoFS): ls [-l], tree, find, du, cd, pwd, cat, fude/nano, echo, touch, mkdir, cp, mv, rm [-f|-r], trash [empty], restore, stat, grep, sync\n\
                     System & HW:     sysinfo (neofetch), top (monitor), free, df, lsblk, lspci, date, dmesg, rand, uname, uptime\n\
                     Processes:       nodes, graph, qos <node> <rt|ui|def|bg>, pause/resume <node>, kill <node>, wire, tap, swap, poweroff\n\
                     Syntax:          FOO=bar, $FOO, $(cmd), '...', \"...\", |, >, >>, <, if/for/while\n",
                ),
            ),
            "clear" => (0, "\x1b[2J\x1b[H".into()),
            "true" => (0, String::new()),
            "false" => (1, String::new()),
            "pwd" => (0, format!("{}\n", self.cwd)),
            "echo" => {
                let mut out = args.join(" ");
                out.push('\n');
                (0, out)
            }
            "cd" => {
                let target = args.first().map(String::as_str).unwrap_or("/");
                let resolved = self.resolve_path(target);
                match host.fs_stat(&resolved) {
                    Ok((_, _, true)) => {
                        self.cwd = resolved;
                        (0, String::new())
                    }
                    Ok((_, _, false)) => (1, format!("cd: {target}: not a directory\n")),
                    Err(e) => (1, format!("cd: {target}: error ({e})\n")),
                }
            }
            "ls" => {
                let long = args.iter().any(|a| a == "-l" || a == "-la" || a == "-al");
                let target = args
                    .iter()
                    .find(|a| !a.starts_with('-'))
                    .map(String::as_str)
                    .unwrap_or(".");
                let resolved = self.resolve_path(target);
                match host.fs_readdir(&resolved) {
                    Ok(mut entries) => {
                        entries.sort_by(|a, b| a.0.cmp(&b.0));
                        let mut out = String::new();
                        for (name, is_dir, size) in entries {
                            if long {
                                let kind = if is_dir { "dir " } else { "file" };
                                if is_dir {
                                    out.push_str(&format!(
                                        "{kind} {:>8}  \x1b[1;36m{name}/\x1b[0m\n",
                                        size
                                    ));
                                } else {
                                    out.push_str(&format!("{kind} {:>8}  {name}\n", size));
                                }
                            } else if is_dir {
                                out.push_str(&format!("\x1b[1;36m{name}/\x1b[0m  "));
                            } else {
                                out.push_str(&format!("{name}  "));
                            }
                        }
                        if !long && !out.is_empty() {
                            out.push('\n');
                        }
                        (0, out)
                    }
                    Err(e) => (1, format!("ls: {target}: error ({e})\n")),
                }
            }
            "cat" => {
                if args.is_empty() {
                    return (0, stdin.to_string());
                }
                let mut out = String::new();
                for arg in args {
                    let resolved = self.resolve_path(arg);
                    match host.fs_read_file(&resolved) {
                        Ok(bytes) => out.push_str(&String::from_utf8_lossy(&bytes)),
                        Err(e) => return (1, format!("cat: {arg}: error ({e})\n")),
                    }
                }
                (0, out)
            }
            "touch" => {
                let Some(path) = args.first() else {
                    return (1, "usage: touch <file>\n".into());
                };
                let resolved = self.resolve_path(path);
                if host.fs_stat(&resolved).is_ok() {
                    return (0, String::new());
                }
                match host.fs_write_file(&resolved, b"", false) {
                    Ok(()) => (0, String::new()),
                    Err(e) => (1, format!("touch: {path}: error ({e})\n")),
                }
            }
            "mkdir" => {
                let Some(path) = args.first() else {
                    return (1, "usage: mkdir <dir>\n".into());
                };
                let resolved = self.resolve_path(path);
                match host.fs_mkdir(&resolved) {
                    Ok(()) => (0, String::new()),
                    Err(e) => (1, format!("mkdir: {path}: error ({e})\n")),
                }
            }
            "cp" => {
                if args.len() < 2 {
                    return (1, "usage: cp <src> <dst>\n".into());
                }
                let src = self.resolve_path(&args[0]);
                let dst = self.resolve_path(&args[1]);
                match host.fs_read_file(&src) {
                    Ok(bytes) => match host.fs_write_file(&dst, &bytes, false) {
                        Ok(()) => (0, String::new()),
                        Err(e) => (1, format!("cp: {}: error ({e})\n", args[1])),
                    },
                    Err(e) => (1, format!("cp: {}: error ({e})\n", args[0])),
                }
            }
            "mv" => {
                if args.len() < 2 {
                    return (1, "usage: mv <old> <new>\n".into());
                }
                let old_p = self.resolve_path(&args[0]);
                let new_p = self.resolve_path(&args[1]);
                match host.fs_rename(&old_p, &new_p) {
                    Ok(()) => (0, String::new()),
                    Err(e) => (1, format!("mv: error ({e})\n")),
                }
            }
            "rm" => {
                let force = args.iter().any(|a| a == "-f" || a == "-rf" || a == "-fr");
                let recursive = args.iter().any(|a| a == "-r" || a == "-rf" || a == "-fr");
                let Some(path) = args.iter().find(|a| !a.starts_with('-')) else {
                    return (1, "usage: rm [-f] [-r] <path>\n".into());
                };
                let resolved = self.resolve_path(path);
                if force || resolved.starts_with("/Trash/") {
                    match rm_path(host, &resolved, recursive) {
                        Ok(()) => (0, String::new()),
                        Err(e) => (1, format!("rm: {path}: error ({e})\n")),
                    }
                } else {
                    // Safe Trash (macOS / human-centric UX): move to `/Trash/<name>` instead of destroying!
                    let _ = host.fs_mkdir("/Trash");
                    let base = resolved.rsplit('/').next().unwrap_or("item");
                    let dest = format!("/Trash/{base}");
                    let _ = host.fs_unlink(&dest);
                    match host.fs_rename(&resolved, &dest) {
                        Ok(()) => (
                            0,
                            format!(
                                "Moved '{resolved}' -> '{dest}' (use 'restore {base}' or 'rm -f')\n"
                            ),
                        ),
                        Err(e) => (1, format!("rm: {path}: error ({e})\n")),
                    }
                }
            }
            "trash" => {
                let _ = host.fs_mkdir("/Trash");
                if args.first().map(String::as_str) == Some("empty") {
                    match host.fs_readdir("/Trash") {
                        Ok(entries) => {
                            let mut removed = 0usize;
                            for (name, is_dir, _) in entries {
                                let p = format!("/Trash/{name}");
                                if rm_path(host, &p, is_dir).is_ok() {
                                    removed += 1;
                                }
                            }
                            let _ = host.fs_sync();
                            (0, format!("Trash emptied ({removed} item(s) permanently deleted).\n"))
                        }
                        Err(e) => (1, format!("trash: error ({e})\n")),
                    }
                } else {
                    match host.fs_readdir("/Trash") {
                        Ok(entries) if entries.is_empty() => (0, "Trash is empty.\n".into()),
                        Ok(entries) => {
                            let mut out = String::from("\x1b[1;33m/Trash contents:\x1b[0m\n");
                            for (name, is_dir, size) in entries {
                                let kind = if is_dir { "dir " } else { "file" };
                                out.push_str(&format!("  {kind} {:>8}  {name}\n", size));
                            }
                            (0, out)
                        }
                        Err(e) => (1, format!("trash: error ({e})\n")),
                    }
                }
            }
            "restore" => {
                let Some(name) = args.first() else {
                    return (1, "usage: restore <name> [dest_path]\n".into());
                };
                let src = format!("/Trash/{}", name.trim_start_matches('/'));
                let dst = if let Some(custom) = args.get(1) {
                    self.resolve_path(custom)
                } else {
                    self.resolve_path(name)
                };
                match host.fs_rename(&src, &dst) {
                    Ok(()) => (0, format!("Restored '{src}' -> '{dst}'\n")),
                    Err(e) => (1, format!("restore: {name}: error ({e})\n")),
                }
            }
            "tree" => {
                let target = args.first().map(String::as_str).unwrap_or(".");
                let resolved = self.resolve_path(target);
                let mut out = format!("\x1b[1;36m{resolved}\x1b[0m\n");
                let mut dirs = 0usize;
                let mut files = 0usize;
                render_tree(host, &resolved, "", 0, &mut out, &mut dirs, &mut files);
                out.push_str(&format!("\n{dirs} directories, {files} files\n"));
                (0, out)
            }
            "find" => {
                let Some(pattern) = args.first() else {
                    return (1, "usage: find <pattern> [path]\n".into());
                };
                let target = args.get(1).map(String::as_str).unwrap_or(".");
                let resolved = self.resolve_path(target);
                let mut out = String::new();
                find_recursive(host, &resolved, pattern, 0, &mut out);
                (0, out)
            }
            "du" => {
                let target = args.first().map(String::as_str).unwrap_or(".");
                let resolved = self.resolve_path(target);
                let (bytes, files) = du_recursive(host, &resolved, 0);
                (
                    0,
                    format!("{resolved}: {bytes} bytes ({} KiB) across {files} file(s)\n", bytes.div_ceil(1024)),
                )
            }
            "stat" => {
                let target = args.first().map(String::as_str).unwrap_or(".");
                let resolved = self.resolve_path(target);
                match host.fs_stat(&resolved) {
                    Ok((inode, size, is_dir)) => {
                        let kind = if is_dir { "directory" } else { "regular file" };
                        (
                            0,
                            format!("path: {resolved}\ninode: {inode}\ntype: {kind}\nsize: {size} bytes\n"),
                        )
                    }
                    Err(e) => (1, format!("stat: {target}: error ({e})\n")),
                }
            }
            "grep" => {
                let Some(pattern) = args.first() else {
                    return (1, "usage: grep <pattern> [file]\n".into());
                };
                let source = if let Some(file) = args.get(1) {
                    let resolved = self.resolve_path(file);
                    match host.fs_read_file(&resolved) {
                        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                        Err(e) => return (1, format!("grep: {file}: error ({e})\n")),
                    }
                } else {
                    stdin.to_string()
                };
                let mut out = String::new();
                let mut matched = false;
                for line in source.lines() {
                    if line.contains(pattern.as_str()) {
                        out.push_str(line);
                        out.push('\n');
                        matched = true;
                    }
                }
                (if matched { 0 } else { 1 }, out)
            }
            "wc" => {
                let source = if let Some(file) = args.first() {
                    let resolved = self.resolve_path(file);
                    match host.fs_read_file(&resolved) {
                        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                        Err(e) => return (1, format!("wc: {file}: error ({e})\n")),
                    }
                } else {
                    stdin.to_string()
                };
                let lines = source.lines().count();
                let words = source.split_whitespace().count();
                let bytes = source.len();
                (0, format!("{lines} {words} {bytes}\n"))
            }
            "head" => {
                let mut n = 10usize;
                let mut file_arg = None;
                let mut idx = 0;
                while idx < args.len() {
                    if args[idx] == "-n" && idx + 1 < args.len() {
                        n = args[idx + 1].parse().unwrap_or(10);
                        idx += 2;
                    } else {
                        file_arg = Some(args[idx].as_str());
                        idx += 1;
                    }
                }
                let source = if let Some(file) = file_arg {
                    let resolved = self.resolve_path(file);
                    match host.fs_read_file(&resolved) {
                        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                        Err(e) => return (1, format!("head: {file}: error ({e})\n")),
                    }
                } else {
                    stdin.to_string()
                };
                let mut out = String::new();
                for line in source.lines().take(n) {
                    out.push_str(line);
                    out.push('\n');
                }
                (0, out)
            }
            "env" => {
                let mut out = String::new();
                for (k, v) in &self.vars {
                    out.push_str(&format!("{k}={v}\n"));
                }
                (0, out)
            }
            "export" => {
                for arg in args {
                    if let Some((k, v)) = arg.split_once('=')
                        && is_valid_ident(k)
                    {
                        self.vars.insert(k.to_string(), v.to_string());
                    }
                }
                (0, String::new())
            }
            "unset" => {
                for arg in args {
                    self.vars.remove(arg);
                }
                (0, String::new())
            }
            "alias" => {
                if args.is_empty() {
                    let mut out = String::new();
                    for (k, v) in &self.aliases {
                        out.push_str(&format!("alias {k}='{v}'\n"));
                    }
                    return (0, out);
                }
                let joined = args.join(" ");
                if let Some((k, v)) = joined.split_once('=') {
                    self.aliases.insert(k.trim().to_string(), v.trim().to_string());
                    (0, String::new())
                } else {
                    (1, "usage: alias name='expansion'\n".into())
                }
            }
            "history" => {
                let mut out = String::new();
                for (i, h) in self.history.iter().enumerate() {
                    out.push_str(&format!("{:>3}  {h}\n", i + 1));
                }
                (0, out)
            }
            "test" | "[" => {
                let expr: Vec<&str> = args
                    .iter()
                    .map(String::as_str)
                    .filter(|&s| !(cmd == "[" && s == "]"))
                    .collect();
                let ok = match expr.as_slice() {
                    ["-f", p] => {
                        let r = self.resolve_path(p);
                        matches!(host.fs_stat(&r), Ok((_, _, false)))
                    }
                    ["-d", p] => {
                        let r = self.resolve_path(p);
                        matches!(host.fs_stat(&r), Ok((_, _, true)))
                    }
                    ["-n", s] => !s.is_empty(),
                    ["-z", s] => s.is_empty(),
                    [a, "=", b] | [a, "==", b] => a == b,
                    [a, "!=", b] => a != b,
                    [s] => !s.is_empty(),
                    _ => false,
                };
                (if ok { 0 } else { 1 }, String::new())
            }
            "source" | "run" => {
                let Some(path) = args.first() else {
                    return (1, "usage: run <script.yomi>\n".into());
                };
                let resolved = self.resolve_path(path);
                match host.fs_read_file(&resolved) {
                    Ok(bytes) => {
                        let script = String::from_utf8_lossy(&bytes).into_owned();
                        self.eval_script_captured(host, &script)
                    }
                    Err(e) => (1, format!("run: {path}: error ({e})\n")),
                }
            }
            "fude" | "nano" => {
                let target = args.first().map(String::as_str).unwrap_or("untitled.txt");
                let resolved = self.resolve_path(target);
                match host.open_editor(&resolved) {
                    Ok(()) => (0, String::new()),
                    Err(e) => (1, format!("fude: cannot open {target} ({e})\n")),
                }
            }
            "sync" => match host.fs_sync() {
                Ok(()) => (0, "BunkoFS synced to disk.\n".into()),
                Err(e) => (1, format!("sync: error ({e})\n")),
            },
            "df" => match host.fs_statfs() {
                Ok((total, used, sb_gen, inodes, used_inodes, bsz)) => {
                    let avail = total.saturating_sub(used);
                    let total_k = (total * u64::from(bsz)) / 1024;
                    let used_k = (used * u64::from(bsz)) / 1024;
                    let avail_k = (avail * u64::from(bsz)) / 1024;
                    let pct = (used * 100).checked_div(total).unwrap_or(0);
                    (
                        0,
                        format!(
                            "Filesystem    Size(KiB)  Used(KiB)  Avail(KiB)  Use%  Inodes      Gen  Mounted on\n\
                             bunko-v1      {:>9}  {:>9}  {:>10}  {:>3}%  {:>4}/{:<5}  {:>3}  /home/user (SubtreeCap)\n",
                            total_k, used_k, avail_k, pct, used_inodes, inodes, sb_gen
                        ),
                    )
                }
                Err(e) => (1, format!("df: error ({e})\n")),
            },
            "lsblk" => match host.fs_statfs() {
                Ok((total, _, _, _, _, bsz)) => {
                    let size_mib = (total * u64::from(bsz)) / (1024 * 1024);
                    (
                        0,
                        format!(
                            "NAME      DRIVER       SIZE     BLOCKS(4K)  FS        MOUNTPOINT\n\
                             vda       virtio-blk   {:>3} MiB  {:>10}  BunkoFS   /home/user\n",
                            size_mib, total
                        ),
                    )
                }
                Err(e) => (1, format!("lsblk: error ({e})\n")),
            },
            "nodes" | "graph" | "ps" | "wire" | "unwire" | "tap" | "swap" | "profile"
            | "poweroff" | "reboot" | "free" | "lspci" | "uname" | "uptime" | "sysinfo"
            | "neofetch" | "fetch" | "date" | "dmesg" | "rand" | "top" | "monitor" | "qos"
            | "pause" | "resume" | "kill" => {
                let full_cmd = argv.join(" ");
                match host.shisho_command(&full_cmd) {
                    Ok(resp) => (0, resp),
                    Err(e) => (1, format!("shisho: {cmd} failed ({e})\n")),
                }
            }
            _ => (127, format!("yomi: command not found: {cmd}\n")),
        }
    }
}

fn rm_path(host: &mut dyn YomiHost, path: &str, recursive: bool) -> Result<(), i32> {
    if recursive
        && let Ok((_, _, true)) = host.fs_stat(path)
        && let Ok(entries) = host.fs_readdir(path)
    {
        for (name, is_dir, _) in entries {
            let child = if path == "/" {
                format!("/{name}")
            } else {
                format!("{path}/{name}")
            };
            let _ = rm_path(host, &child, is_dir);
        }
    }
    host.fs_unlink(path)
}

fn render_tree(
    host: &mut dyn YomiHost,
    path: &str,
    prefix: &str,
    depth: usize,
    out: &mut String,
    dirs: &mut usize,
    files: &mut usize,
) {
    if depth >= 6 {
        return;
    }
    let Ok(mut entries) = host.fs_readdir(path) else {
        return;
    };
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let total = entries.len();
    for (idx, (name, is_dir, size)) in entries.into_iter().enumerate() {
        let is_last = idx + 1 == total;
        let branch = if is_last { "`-- " } else { "|-- " };
        if is_dir {
            *dirs += 1;
            out.push_str(&format!("{prefix}{branch}\x1b[1;36m{name}/\x1b[0m\n"));
            let child = if path == "/" {
                format!("/{name}")
            } else {
                format!("{path}/{name}")
            };
            let next_prefix = format!("{prefix}{}", if is_last { "    " } else { "|   " });
            render_tree(host, &child, &next_prefix, depth + 1, out, dirs, files);
        } else {
            *files += 1;
            out.push_str(&format!("{prefix}{branch}{name} ({size} B)\n"));
        }
    }
}

fn find_recursive(
    host: &mut dyn YomiHost,
    path: &str,
    pattern: &str,
    depth: usize,
    out: &mut String,
) {
    if depth >= 6 {
        return;
    }
    let Ok(entries) = host.fs_readdir(path) else {
        return;
    };
    for (name, is_dir, _) in entries {
        let full = if path == "/" {
            format!("/{name}")
        } else {
            format!("{path}/{name}")
        };
        if name.contains(pattern) {
            out.push_str(&full);
            if is_dir {
                out.push('/');
            }
            out.push('\n');
        }
        if is_dir {
            find_recursive(host, &full, pattern, depth + 1, out);
        }
    }
}

fn du_recursive(host: &mut dyn YomiHost, path: &str, depth: usize) -> (u64, usize) {
    if depth >= 6 {
        return (0, 0);
    }
    match host.fs_stat(path) {
        Ok((_, size, false)) => (size, 1),
        Ok((_, _, true)) => {
            let mut total_b = 0u64;
            let mut total_f = 0usize;
            if let Ok(entries) = host.fs_readdir(path) {
                for (name, is_dir, size) in entries {
                    if is_dir {
                        let child = if path == "/" {
                            format!("/{name}")
                        } else {
                            format!("{path}/{name}")
                        };
                        let (b, f) = du_recursive(host, &child, depth + 1);
                        total_b += b;
                        total_f += f;
                    } else {
                        total_b += size;
                        total_f += 1;
                    }
                }
            }
            (total_b, total_f)
        }
        Err(_) => (0, 0),
    }
}

fn is_valid_ident(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

fn strip_inline_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    for (i, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => return &line[..i],
            _ => {}
        }
    }
    line
}

fn split_outside_quotes(input: &str, delim: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut paren_depth = 0usize;

    for (i, ch) in input.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '(' if !in_single && !in_double => paren_depth += 1,
            ')' if !in_single && !in_double => paren_depth = paren_depth.saturating_sub(1),
            c if c == delim && !in_single && !in_double && paren_depth == 0 => {
                out.push(&input[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&input[start..]);
    out
}

fn find_matching_paren(s: &str, start: usize) -> Option<usize> {
    let mut depth = 1usize;
    for (rel, ch) in s[start..].char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(start + rel);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_matching_if(lines: &[&str], start: usize, end: usize) -> Option<(Option<usize>, usize)> {
    let mut depth = 0usize;
    let mut else_idx = None;
    for (i, line) in lines.iter().enumerate().take(end).skip(start) {
        let t = strip_inline_comment(line).trim();
        if t.starts_with("if ") {
            depth += 1;
        } else if t == "else" && depth == 0 {
            else_idx = Some(i);
        } else if t == "fi" {
            if depth == 0 {
                return Some((else_idx, i));
            }
            depth -= 1;
        }
    }
    None
}

fn find_matching_done(lines: &[&str], start: usize, end: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, line) in lines.iter().enumerate().take(end).skip(start) {
        let t = strip_inline_comment(line).trim();
        if t.starts_with("for ") || t.starts_with("while ") {
            depth += 1;
        } else if t == "done" {
            if depth == 0 {
                return Some(i);
            }
            depth -= 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use super::*;

    struct MockHost {
        files: BTreeMap<String, Vec<u8>>,
        dirs: Vec<String>,
        stdout: String,
        shisho_log: Vec<String>,
    }

    impl MockHost {
        fn new() -> Self {
            Self {
                files: BTreeMap::new(),
                dirs: vec!["/".into()],
                stdout: String::new(),
                shisho_log: Vec::new(),
            }
        }
    }

    impl YomiHost for MockHost {
        fn fs_stat(&mut self, path: &str) -> Result<(u64, u64, bool), i32> {
            if self.dirs.iter().any(|d| d == path) {
                return Ok((1, 0, true));
            }
            if let Some(f) = self.files.get(path) {
                return Ok((2, f.len() as u64, false));
            }
            Err(-104)
        }

        fn fs_read_file(&mut self, path: &str) -> Result<Vec<u8>, i32> {
            self.files.get(path).cloned().ok_or(-104)
        }

        fn fs_write_file(&mut self, path: &str, data: &[u8], append: bool) -> Result<(), i32> {
            if append {
                self.files
                    .entry(path.to_string())
                    .or_default()
                    .extend_from_slice(data);
            } else {
                self.files.insert(path.to_string(), data.to_vec());
            }
            Ok(())
        }

        fn fs_readdir(&mut self, path: &str) -> Result<Vec<(String, bool, u64)>, i32> {
            let prefix = if path == "/" {
                "/".to_string()
            } else {
                format!("{path}/")
            };
            let mut out = Vec::new();
            for d in &self.dirs {
                if let Some(rest) = d.strip_prefix(&prefix)
                    && !rest.is_empty()
                    && !rest.contains('/')
                {
                    out.push((rest.to_string(), true, 0));
                }
            }
            for (f, data) in &self.files {
                if let Some(rest) = f.strip_prefix(&prefix)
                    && !rest.is_empty()
                    && !rest.contains('/')
                {
                    out.push((rest.to_string(), false, data.len() as u64));
                }
            }
            Ok(out)
        }

        fn fs_mkdir(&mut self, path: &str) -> Result<(), i32> {
            self.dirs.push(path.to_string());
            Ok(())
        }

        fn fs_unlink(&mut self, path: &str) -> Result<(), i32> {
            self.files.remove(path).map(|_| ()).ok_or(-104)
        }

        fn fs_rename(&mut self, old_path: &str, new_path: &str) -> Result<(), i32> {
            let data = self.files.remove(old_path).ok_or(-104)?;
            self.files.insert(new_path.to_string(), data);
            Ok(())
        }

        fn fs_sync(&mut self) -> Result<(), i32> {
            Ok(())
        }

        fn shisho_command(&mut self, cmd: &str) -> Result<String, i32> {
            self.shisho_log.push(cmd.to_string());
            Ok(format!("[shisho] ok: {cmd}\n"))
        }

        fn write_stdout(&mut self, text: &str) {
            self.stdout.push_str(text);
        }
    }

    #[test]
    fn script_pipes_redirections_vars_and_control_flow() {
        let mut host = MockHost::new();
        let mut sh = YomiShell::new();

        let script = r#"
mkdir /demo
NAME=tsundoku
echo "hello $NAME" > /demo/a.txt
echo "second line" >> /demo/a.txt
OUT=$(cat /demo/a.txt | grep tsundoku)
if test "$OUT" = "hello tsundoku"
then
    for x in one two
    do
        echo "item:$x"
    done
else
    echo "FAILED"
fi
"#;
        let status = sh.eval_script(&mut host, script);
        assert_eq!(status, 0);
        assert_eq!(host.stdout, "item:one\nitem:two\n");
    }

    #[test]
    fn patchbay_commands_and_line_editor_tab_completion() {
        let mut host = MockHost::new();
        let mut sh = YomiShell::new();
        host.fs_write_file("/welcome.txt", b"hi", false).unwrap();

        let st = sh.eval_line(&mut host, "nodes; wire a:1 -> b:0; tap a b");
        assert_eq!(st, 0);
        assert_eq!(
            host.shisho_log,
            vec!["nodes", "wire a:1 -> b:0", "tap a b"]
        );

        let mut ed = LineEditor::new();
        for &b in b"cat wel" {
            ed.insert_char(b);
        }
        let cands = sh.completion_candidates(&mut host, ed.text());
        assert_eq!(ed.tab_complete(&cands), EditAction::Redraw);
        assert_eq!(ed.text(), "cat welcome.txt ");
    }

    #[test]
    fn safe_trash_restore_tree_find_and_du_work() {
        let mut host = MockHost::new();
        let mut sh = YomiShell::new();
        host.fs_mkdir("/Documents").unwrap();
        host.fs_write_file("/Documents/doc.txt", b"hello world", false)
            .unwrap();

        let (st, tree_out) = sh.eval_line_captured(&mut host, "tree /");
        assert_eq!(st, 0);
        assert!(tree_out.contains("Documents/"));
        assert!(tree_out.contains("doc.txt"));

        let (_, find_out) = sh.eval_line_captured(&mut host, "find doc");
        assert!(find_out.contains("/Documents/doc.txt"));

        let (_, du_out) = sh.eval_line_captured(&mut host, "du /Documents");
        assert!(du_out.contains("11 bytes"));

        // Safe rm moves into /Trash, restore brings it back!
        let (st_rm, _) = sh.eval_line_captured(&mut host, "rm /Documents/doc.txt");
        assert_eq!(st_rm, 0);
        assert!(host.fs_stat("/Trash/doc.txt").is_ok());

        let (st_res, _) = sh.eval_line_captured(&mut host, "restore doc.txt /Documents/doc.txt");
        assert_eq!(st_res, 0);
        assert!(host.fs_stat("/Documents/doc.txt").is_ok());

        // Safe rm again -> trash empty deletes permanently.
        sh.eval_line_captured(&mut host, "rm /Documents/doc.txt");
        let (st_emp, emp_out) = sh.eval_line_captured(&mut host, "trash empty");
        assert_eq!(st_emp, 0);
        assert!(emp_out.contains("1 item(s)"));
        assert!(host.fs_stat("/Trash/doc.txt").is_err());
    }
}
