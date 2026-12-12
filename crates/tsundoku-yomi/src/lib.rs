#![no_std]
#![deny(unsafe_code)]

//! **Yomi (読み)** — Tsundoku OS interactive graph shell engine (`#![no_std]` + `alloc`).
//!
//! Combines familiar `bash`-style ergonomics (line editing, history, `Tab` completion,
//! variables, quotes, `$(...)`, pipes, redirections, `if`/`for`/`while` scripting, and
//! filesystem utilities over `BunkoFS`) with native Patchbay commands (`nodes`, `graph`,
//! `wire`, `tap`, `swap`, `profile`).

extern crate alloc;

pub mod auth;
pub use auth::{UserDb, UserRecord, UserRole};

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Built-in commands used for `help` and `Tab` completion.
pub const BUILTIN_COMMANDS: &[&str] = &[
    "alias", "cat", "cd", "clear", "cp", "curl", "date", "df", "dmesg", "dns", "du", "echo", "env",
    "export", "false", "fastfetch", "fetch", "find", "free", "fude", "graph", "grep", "head",
    "help", "history", "id", "ifconfig", "ip", "kill", "logout", "ls", "lsblk", "lspci", "mkdir",
    "monitor", "mv", "nano", "neofetch", "netctl", "nmtui", "nodes", "nslookup", "passwd", "pause",
    "ping", "poweroff", "profile", "ps", "pwd", "qos", "rand", "reboot", "restore", "resume", "rm",
    "run", "source", "stat", "su", "swap", "sync", "sysinfo", "tap", "test", "top", "touch",
    "trash", "tree", "true", "uname", "unset", "unwire", "uptime", "useradd", "userdel", "users",
    "wc", "wget", "whoami", "wifi", "wire",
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
    fn net_command(&mut self, _cmd: &str) -> Result<String, i32> {
        Err(-6)
    }
    fn net_command_streaming(
        &mut self,
        cmd: &str,
        _stream_to_stdout: bool,
    ) -> Result<String, i32> {
        self.net_command(cmd)
    }
    fn open_nmtui(&mut self) -> Result<(), i32> {
        Err(-6)
    }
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
    pub home_dir: String,
    pub current_user: String,
    pub current_uid: u32,
    pub current_role: UserRole,
    pub user_db_path: String,
    pub users: UserDb,
    pub logout_requested: bool,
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
            home_dir: "/".into(),
            current_user: "user".into(),
            current_uid: 1000,
            current_role: UserRole::Admin,
            user_db_path: "/.users.db".into(),
            users: UserDb::default_seed(),
            logout_requested: false,
            vars,
            aliases,
            history: Vec::new(),
            last_status: 0,
        }
    }

    /// Returns the active user's Trash directory (`"/Trash"` if mounted at `/`, else `"$HOME/Trash"`).
    pub fn trash_dir(&self) -> String {
        if self.home_dir == "/" {
            "/Trash".into()
        } else {
            format!("{}/Trash", self.home_dir)
        }
    }

    /// Loads user accounts from `/.users.db` on `BunkoFS` (or seeds default `user` + `guest`).
    pub fn load_users(&mut self, host: &mut dyn YomiHost) {
        if let Ok(bytes) = host.fs_read_file(&self.user_db_path) {
            let text = String::from_utf8_lossy(&bytes);
            self.users = UserDb::parse(&text);
        } else {
            self.users = UserDb::default_seed();
            let _ = self.save_users(host);
        }
    }

    /// Persists the user database to `BunkoFS`.
    pub fn save_users(&self, host: &mut dyn YomiHost) -> Result<(), i32> {
        let data = self.users.serialize();
        host.fs_write_file(&self.user_db_path, data.as_bytes(), false)?;
        let _ = host.fs_sync();
        Ok(())
    }

    /// Loads `/.net.conf` from `BunkoFS` and pushes saved non-default IPv4/DNS/Wi-Fi settings live to `net-stack`.
    pub fn apply_saved_net_config(&self, host: &mut dyn YomiHost) {
        if let Ok(bytes) = host.fs_read_file("/.net.conf") {
            let text = String::from_utf8_lossy(&bytes);
            let cfg = tsundoku_nmtui::NetConfig::parse(&text);
            if cfg.mode_static {
                let _ = host.net_command(&format!("config static {} {}", cfg.ip_cidr, cfg.gateway));
            }
            if cfg.dns_override && !cfg.dns1.trim().is_empty() {
                let rpc = if cfg.dns2.trim().is_empty() {
                    format!("config dns {}", cfg.dns1.trim())
                } else {
                    format!("config dns {} {}", cfg.dns1.trim(), cfg.dns2.trim())
                };
                let _ = host.net_command(&rpc);
            }
            if cfg.wifi_connected && !cfg.wifi_ssid.trim().is_empty() {
                let rpc = if cfg.wifi_pass.is_empty() {
                    format!("wifi connect {}", cfg.wifi_ssid.trim())
                } else {
                    format!("wifi connect {} {}", cfg.wifi_ssid.trim(), cfg.wifi_pass)
                };
                let _ = host.net_command(&rpc);
            }
        }
    }

    /// Authenticates and switches the active session to `username`.
    pub fn login_as(
        &mut self,
        host: &mut dyn YomiHost,
        username: &str,
        password: &str,
    ) -> Result<(), String> {
        let rec = self
            .users
            .authenticate(username, password)
            .ok_or_else(|| "Login incorrect.".to_string())?
            .clone();
        self.activate_user(host, &rec);
        Ok(())
    }

    fn activate_user(&mut self, host: &mut dyn YomiHost, rec: &UserRecord) {
        self.current_user = rec.name.clone();
        self.current_uid = rec.uid;
        self.current_role = rec.role;
        self.logout_requested = false;
        let home = if host.fs_stat(&rec.home).is_ok() {
            rec.home.clone()
        } else {
            let _ = host.fs_mkdir(&rec.home);
            if host.fs_stat(&rec.home).is_ok() {
                rec.home.clone()
            } else {
                "/".into()
            }
        };
        let _ = host.fs_mkdir(&format!("{}/Documents", home.trim_end_matches('/')));
        let _ = host.fs_mkdir(&format!("{}/Scripts", home.trim_end_matches('/')));
        let _ = host.fs_mkdir(&format!("{}/Trash", home.trim_end_matches('/')));
        self.home_dir = home.clone();
        self.cwd = home.clone();
        self.vars.insert("USER".into(), rec.name.clone());
        self.vars.insert("HOME".into(), home);
        self.vars
            .insert("ROLE".into(), rec.role.as_str().to_string());
    }

    /// Formats the colorful ANSI prompt (`user@tsundoku:~$ `).
    pub fn prompt(&self) -> String {
        let display_cwd = if self.home_dir != "/" && self.cwd == self.home_dir {
            "~".to_string()
        } else if self.home_dir != "/"
            && let Some(rest) = self.cwd.strip_prefix(&self.home_dir)
            && rest.starts_with('/')
        {
            format!("~{rest}")
        } else {
            self.cwd.clone()
        };
        let user_color = if self.current_role == UserRole::Admin {
            "\x1b[1;32m"
        } else {
            "\x1b[1;36m"
        };
        format!(
            "{user_color}{}@tsundoku\x1b[0m:\x1b[1;33m{display_cwd}\x1b[0m$ ",
            self.current_user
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

    /// Resolves a user path against `self.cwd` (supporting `~`, `.`, and `..`).
    pub fn resolve_path(&self, raw: &str) -> String {
        if raw.is_empty() || raw == "~" {
            return self.home_dir.clone();
        }
        let expanded = if let Some(rest) = raw.strip_prefix("~/") {
            if self.home_dir == "/" {
                format!("/{rest}")
            } else {
                format!("{}/{rest}", self.home_dir)
            }
        } else {
            raw.to_string()
        };
        let combined = if expanded.starts_with('/') {
            expanded
        } else if self.cwd == "/" {
            format!("/{expanded}")
        } else {
            format!("{}/{expanded}", self.cwd)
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
                    "\x1b[1;36mYomi\x1b[0m (Tsundoku OS Graph Shell + Multi-User)\n\
                     Files (BunkoFS): ls [-l], tree, find, du, cd [~], pwd, cat, fude/nano, echo, touch, mkdir, cp, mv, rm [-f|-r], trash [empty], restore, stat, grep, sync\n\
                     Users & Auth:    whoami, id, users, useradd <name> <pass> [admin|standard], userdel <name>, passwd [user] <pass>, su <name> [pass], logout\n\
                     Networking (M8): nmtui, ip, ping <host> [n], dns <domain | set <ip1> [ip2] | auto | show>, wifi [scan|connect|disconnect|status], netctl, curl <http://...>\n\
                     System & HW:     fastfetch (sysinfo/neofetch), top (monitor), free, df, lsblk, lspci, date, dmesg, rand, uname, uptime\n\
                     Processes:       nodes, graph, qos <node> <rt|ui|def|bg>, pause/resume <node>, kill <node>, wire, tap, swap, poweroff\n\
                     Syntax:          FOO=bar, $FOO, $(cmd), '...', \"...\", |, >, >>, <, if/for/while\n",
                ),
            ),
            "clear" => (0, "\x1b[2J\x1b[H".into()),
            "true" => (0, String::new()),
            "false" => (1, String::new()),
            "pwd" => (0, format!("{}\n", self.cwd)),
            "whoami" => (0, format!("{}\n", self.current_user)),
            "id" => (
                0,
                format!(
                    "uid={}({}) role={} home={}\n",
                    self.current_uid,
                    self.current_user,
                    self.current_role.as_str(),
                    self.home_dir
                ),
            ),
            "users" => {
                let mut out = String::from("UID   USER             ROLE      HOME\n");
                for u in &self.users.users {
                    let marker = if u.name == self.current_user { "*" } else { " " };
                    out.push_str(&format!(
                        "{:<5} {}{:<15} {:<9} {}\n",
                        u.uid,
                        marker,
                        u.name,
                        u.role.as_str(),
                        u.home
                    ));
                }
                (0, out)
            }
            "useradd" => {
                if self.current_role != UserRole::Admin {
                    return (
                        1,
                        "permission denied: 'useradd' requires admin role (use 'su user <pass>')\n"
                            .into(),
                    );
                }
                if args.len() < 2 {
                    return (
                        1,
                        "usage: useradd <username> <password> [admin|standard]\n".into(),
                    );
                }
                let uname = args[0].as_str();
                let pass = args[1].as_str();
                let role = if let Some(r) = args.get(2) {
                    match UserRole::parse(r) {
                        Some(parsed) => parsed,
                        None => return (1, "useradd: role must be 'admin' or 'standard'\n".into()),
                    }
                } else {
                    UserRole::Standard
                };
                let salt = fetch_salt_hex(host);
                match self.users.add_user(uname, pass, role, &salt) {
                    Ok(rec) => {
                        let home = rec.home.clone();
                        let uid = rec.uid;
                        let role_s = rec.role.as_str();
                        let _ = host.fs_mkdir(&home);
                        let _ = host.fs_mkdir(&format!("{home}/Documents"));
                        let _ = host.fs_mkdir(&format!("{home}/Scripts"));
                        let _ = host.fs_mkdir(&format!("{home}/Trash"));
                        let _ = self.save_users(host);
                        (
                            0,
                            format!(
                                "Created user '{uname}' (uid={uid}, role={role_s}, home={home}, SHA-256 salted)\n"
                            ),
                        )
                    }
                    Err(e) => (1, format!("useradd: {e}\n")),
                }
            }
            "userdel" => {
                if self.current_role != UserRole::Admin {
                    return (
                        1,
                        "permission denied: 'userdel' requires admin role\n".into(),
                    );
                }
                let Some(uname) = args.first() else {
                    return (1, "usage: userdel <username>\n".into());
                };
                if uname == &self.current_user {
                    return (1, "userdel: cannot delete the currently logged-in user\n".into());
                }
                match self.users.remove_user(uname) {
                    Ok(()) => {
                        let _ = self.save_users(host);
                        (0, format!("Deleted user '{uname}'\n"))
                    }
                    Err(e) => (1, format!("userdel: {e}\n")),
                }
            }
            "passwd" => {
                let (target, new_pass) = match args {
                    [new_p] => (self.current_user.clone(), new_p.as_str()),
                    [user_arg, new_p] => {
                        if user_arg != &self.current_user && self.current_role != UserRole::Admin {
                            return (
                                1,
                                "permission denied: only admin can change another user's password\n"
                                    .into(),
                            );
                        }
                        (user_arg.clone(), new_p.as_str())
                    }
                    _ => return (1, "usage: passwd [username] <new_password>\n".into()),
                };
                let salt = fetch_salt_hex(host);
                match self.users.set_password(&target, new_pass, &salt) {
                    Ok(()) => {
                        let _ = self.save_users(host);
                        (
                            0,
                            format!("Password updated for '{target}' (re-hashed with RDRAND SHA-256 salt)\n"),
                        )
                    }
                    Err(e) => (1, format!("passwd: {e}\n")),
                }
            }
            "su" => {
                let Some(target) = args.first() else {
                    return (1, "usage: su <username> [password]\n".into());
                };
                let pass = args.get(1).map(String::as_str).unwrap_or("");
                let allowed = if self.current_role == UserRole::Admin && args.len() == 1 {
                    self.users.find(target).cloned()
                } else {
                    self.users.authenticate(target, pass).cloned()
                };
                match allowed {
                    Some(rec) => {
                        let name = rec.name.clone();
                        let role_s = rec.role.as_str();
                        self.activate_user(host, &rec);
                        (0, format!("Switched to user '{name}' (role={role_s}, home={})\n", self.home_dir))
                    }
                    None => (1, format!("su: authentication failed for '{target}'\n")),
                }
            }
            "logout" => {
                self.logout_requested = true;
                (0, format!("Logging out '{}'...\n", self.current_user))
            }
            "echo" => {
                let mut out = args.join(" ");
                out.push('\n');
                (0, out)
            }
            "cd" => {
                let target = args.first().map(String::as_str).unwrap_or("~");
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
                let trash = self.trash_dir();
                let trash_prefix = format!("{trash}/");
                if force || resolved.starts_with(&trash_prefix) {
                    match rm_path(host, &resolved, recursive) {
                        Ok(()) => (0, String::new()),
                        Err(e) => (1, format!("rm: {path}: error ({e})\n")),
                    }
                } else {
                    // Safe Trash (macOS / human-centric UX): move to `$HOME/Trash/<name>` instead of destroying!
                    let _ = host.fs_mkdir(&trash);
                    let base = resolved.rsplit('/').next().unwrap_or("item");
                    let dest = format!("{trash}/{base}");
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
                let trash = self.trash_dir();
                let _ = host.fs_mkdir(&trash);
                if args.first().map(String::as_str) == Some("empty") {
                    match host.fs_readdir(&trash) {
                        Ok(entries) => {
                            let mut removed = 0usize;
                            for (name, is_dir, _) in entries {
                                let p = format!("{trash}/{name}");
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
                    match host.fs_readdir(&trash) {
                        Ok(entries) if entries.is_empty() => (0, "Trash is empty.\n".into()),
                        Ok(entries) => {
                            let mut out = format!("\x1b[1;33m{trash} contents:\x1b[0m\n");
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
                let trash = self.trash_dir();
                let src = format!("{trash}/{}", name.trim_start_matches('/'));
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
            "nmtui" => {
                if self.current_role != UserRole::Admin {
                    return (
                        1,
                        "permission denied: 'nmtui' requires admin role (use 'su user <pass>')\n"
                            .into(),
                    );
                }
                match host.open_nmtui() {
                    Ok(()) => (0, String::new()),
                    Err(e) => (1, format!("nmtui: cannot launch TUI ({e})\n")),
                }
            }
            "dns" | "nslookup" => {
                let sub = args.first().map(String::as_str).unwrap_or("");
                match sub {
                    "show" | "" => match host.net_command("config show") {
                        Ok(resp) => (0, resp),
                        Err(e) => (1, format!("dns: net-stack unavailable ({e})\n")),
                    },
                    "auto" => {
                        if self.current_role != UserRole::Admin {
                            return (1, "permission denied: 'dns auto' requires admin role\n".into());
                        }
                        let mut cfg = load_net_conf(host);
                        cfg.dns_override = false;
                        save_net_conf(host, &cfg);
                        match host.net_command("config dns auto") {
                            Ok(resp) => (0, resp),
                            Err(e) => (1, format!("dns: net-stack unavailable ({e})\n")),
                        }
                    }
                    "set" => {
                        if self.current_role != UserRole::Admin {
                            return (1, "permission denied: 'dns set' requires admin role\n".into());
                        }
                        if args.len() < 2 {
                            return (1, "usage: dns set <primary_ip> [secondary_ip]\n".into());
                        }
                        let mut cfg = load_net_conf(host);
                        cfg.dns_override = true;
                        cfg.dns1 = args[1].clone();
                        cfg.dns2 = args.get(2).cloned().unwrap_or_default();
                        let rpc = if cfg.dns2.is_empty() {
                            format!("config dns {}", cfg.dns1)
                        } else {
                            format!("config dns {} {}", cfg.dns1, cfg.dns2)
                        };
                        match host.net_command(&rpc) {
                            Ok(resp) => {
                                if resp.starts_with("OK") {
                                    save_net_conf(host, &cfg);
                                }
                                (if resp.starts_with("OK") { 0 } else { 1 }, resp)
                            }
                            Err(e) => (1, format!("dns: net-stack unavailable ({e})\n")),
                        }
                    }
                    _ => {
                        let full_cmd = argv.join(" ");
                        match host.net_command(&full_cmd) {
                            Ok(resp) => (0, resp),
                            Err(e) => (1, format!("dns: net-stack unavailable ({e})\n")),
                        }
                    }
                }
            }
            "wifi" => {
                let sub = args.first().map(String::as_str).unwrap_or("status");
                let is_mutating = matches!(sub, "connect" | "disconnect");
                if is_mutating && self.current_role != UserRole::Admin {
                    return (
                        1,
                        "permission denied: modifying Wi-Fi requires admin role\n".into(),
                    );
                }
                let full_cmd = if args.is_empty() {
                    "wifi status".to_string()
                } else {
                    argv.join(" ")
                };
                match host.net_command(&full_cmd) {
                    Ok(resp) => {
                        if resp.starts_with("OK") {
                            let mut cfg = load_net_conf(host);
                            if sub == "connect"
                                && let Some(ssid) = args.get(1)
                            {
                                cfg.wifi_connected = true;
                                cfg.wifi_ssid = ssid.clone();
                                cfg.wifi_pass = if args.len() > 2 {
                                    args[2..].join(" ")
                                } else {
                                    String::new()
                                };
                                save_net_conf(host, &cfg);
                            } else if sub == "disconnect" {
                                cfg.wifi_connected = false;
                                save_net_conf(host, &cfg);
                            }
                        }
                        (if resp.starts_with("ERR") { 1 } else { 0 }, resp)
                    }
                    Err(e) => (1, format!("wifi: net-stack unavailable ({e})\n")),
                }
            }
            "netctl" => {
                let sub = args.first().map(String::as_str).unwrap_or("show");
                match sub {
                    "show" => {
                        let cfg = load_net_conf(host);
                        let live = host
                            .net_command("config show")
                            .unwrap_or_else(|_| "net-stack unavailable\n".into());
                        (
                            0,
                            format!(
                                "\x1b[1;36m=== Live net-stack ===\x1b[0m\n{live}\n\x1b[1;36m=== Saved /.net.conf ===\x1b[0m\n{}",
                                cfg.serialize()
                            ),
                        )
                    }
                    "reload" => {
                        if self.current_role != UserRole::Admin {
                            return (1, "permission denied: 'netctl reload' requires admin role\n".into());
                        }
                        self.apply_saved_net_config(host);
                        (0, "Reloaded /.net.conf and applied live to net-stack.\n".into())
                    }
                    "dhcp" => {
                        if self.current_role != UserRole::Admin {
                            return (1, "permission denied: 'netctl dhcp' requires admin role\n".into());
                        }
                        let mut cfg = load_net_conf(host);
                        cfg.mode_static = false;
                        save_net_conf(host, &cfg);
                        match host.net_command("config mode dhcp") {
                            Ok(r) => (0, r),
                            Err(e) => (1, format!("netctl: error ({e})\n")),
                        }
                    }
                    "static" => {
                        if self.current_role != UserRole::Admin {
                            return (1, "permission denied: 'netctl static' requires admin role\n".into());
                        }
                        if args.len() < 3 {
                            return (1, "usage: netctl static <ip/prefix> <gateway>\n".into());
                        }
                        let rpc = format!("config static {} {}", args[1], args[2]);
                        match host.net_command(&rpc) {
                            Ok(r) => {
                                if r.starts_with("OK") {
                                    let mut cfg = load_net_conf(host);
                                    cfg.mode_static = true;
                                    cfg.ip_cidr = args[1].clone();
                                    cfg.gateway = args[2].clone();
                                    save_net_conf(host, &cfg);
                                }
                                (if r.starts_with("OK") { 0 } else { 1 }, r)
                            }
                            Err(e) => (1, format!("netctl: error ({e})\n")),
                        }
                    }
                    _ => (
                        1,
                        "usage: netctl <show | reload | dhcp | static <ip/prefix> <gateway>>\n"
                            .into(),
                    ),
                }
            }
            "ping" => {
                let full_cmd = argv.join(" ");
                match host.net_command_streaming(&full_cmd, stdin.is_empty()) {
                    Ok(resp) => (0, resp),
                    Err(e) => (
                        1,
                        format!("net: ping unavailable (net-stack port not wired, err={e})\n"),
                    ),
                }
            }
            "ip" | "ifconfig" | "curl" | "wget" => {
                let full_cmd = argv.join(" ");
                match host.net_command(&full_cmd) {
                    Ok(resp) => (0, resp),
                    Err(e) => (
                        1,
                        format!("net: {cmd} unavailable (net-stack port not wired, err={e})\n"),
                    ),
                }
            }
            "sysinfo" | "fastfetch" | "neofetch" | "fetch" => (0, self.render_fastfetch(host)),
            "wire" | "unwire" | "tap" | "swap" | "profile" | "poweroff" | "reboot" | "qos"
            | "pause" | "resume" | "kill" => {
                if self.current_role != UserRole::Admin {
                    return (
                        1,
                        format!(
                            "permission denied: '{cmd}' requires admin role (use 'su user <pass>')\n"
                        ),
                    );
                }
                let full_cmd = argv.join(" ");
                match host.shisho_command(&full_cmd) {
                    Ok(resp) => (0, resp),
                    Err(e) => (1, format!("shisho: {cmd} failed ({e})\n")),
                }
            }
            "nodes" | "graph" | "ps" | "free" | "lspci" | "uname" | "uptime" | "date"
            | "dmesg" | "rand" | "top" | "monitor" => {
                let full_cmd = argv.join(" ");
                match host.shisho_command(&full_cmd) {
                    Ok(resp) => (0, resp),
                    Err(e) => (1, format!("shisho: {cmd} failed ({e})\n")),
                }
            }
            _ => (127, format!("yomi: command not found: {cmd}\n")),
        }
    }

    /// Renders a Fastfetch-style system summary strictly from live hardware & FS telemetry.
    fn render_fastfetch(&self, host: &mut dyn YomiHost) -> String {
        let mut kv: BTreeMap<String, String> = BTreeMap::new();
        if let Ok(raw) = host.shisho_command("hwinfo") {
            for line in raw.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    kv.insert(k.trim().to_string(), v.trim().to_string());
                }
            }
        }
        let get = |k: &str, fallback: &str| -> String {
            kv.get(k)
                .filter(|v| !v.is_empty())
                .cloned()
                .unwrap_or_else(|| fallback.to_string())
        };

        let cpu_brand = get("cpu_brand", "unknown");
        let cpu_vendor = get("cpu_vendor", "");
        let hypervisor = get("hypervisor", "unknown");
        let cores = get("cores", "1");
        let tsc_mhz = get("tsc_mhz", "0");
        let features = get("features", "none");
        let mem_used_kib: u64 = get("mem_used_kib", "0").parse().unwrap_or(0);
        let mem_total_kib: u64 = get("mem_total_kib", "0").parse().unwrap_or(0);
        let mem_kernel_kib: u64 = get("mem_kernel_kib", "0").parse().unwrap_or(0);
        let mem_pct = (mem_used_kib * 100).checked_div(mem_total_kib).unwrap_or(0);
        let lfb_w = get("lfb_w", "0");
        let lfb_h = get("lfb_h", "0");
        let lfb_bpp = get("lfb_bpp", "0");
        let up_ms: u64 = get("uptime_ms", "0").parse().unwrap_or(0);
        let nodes = get("nodes", "0");
        let wires = get("wires", "0");
        let zc_pages = get("zc_pages", "0");
        let profile = get("profile", "unknown");
        let rtc_utc = get("rtc_utc", "unknown");

        let term_sz = host
            .shisho_command("termsize")
            .ok()
            .and_then(|s| {
                let mut it = s.split_whitespace();
                let c = it.next()?;
                let r = it.next()?;
                Some(format!("{c}x{r}"))
            })
            .unwrap_or_else(|| "unknown".into());

        let storage_line = match host.fs_statfs() {
            Ok((total_b, used_b, gen_id, inodes, used_inodes, bsz)) => {
                let total_k = (total_b * u64::from(bsz)) / 1024;
                let used_k = (used_b * u64::from(bsz)) / 1024;
                let pct = (used_b * 100).checked_div(total_b).unwrap_or(0);
                format!(
                    "{used_k} KiB / {total_k} KiB ({pct}%, {used_inodes}/{inodes} inodes, gen {gen_id})"
                )
            }
            Err(_) => "unavailable".into(),
        };

        let up_secs = up_ms / 1000;
        let up_mins = up_secs / 60;
        let up_rem = up_secs % 60;

        let logo = [
            "\x1b[1;36m  _______                    __      __        \x1b[0m",
            "\x1b[1;36m /_  __(_)_ ____  ___  ___  / /____ / /____ __ \x1b[0m",
            "\x1b[1;36m  / / (_-< / / / / _ \\/ _ \\/  '_/ // /  '_// / \x1b[0m",
            "\x1b[1;36m /_/ /___/\\_,_/_//_/_/_//_/_/\\_\\\\_,_/_/\\_\\\\_,_/\x1b[0m",
            "                                               ",
        ];

        let cpu_display = if cpu_vendor.is_empty() || cpu_brand.contains(&cpu_vendor) {
            format!("{cpu_brand} ({cores}T @ ~{tsc_mhz} MHz)")
        } else {
            format!("{cpu_brand} [{cpu_vendor}] ({cores}T @ ~{tsc_mhz} MHz)")
        };

        let header = format!(
            "\x1b[1;32m{}@tsundoku\x1b[0m (\x1b[1;36m{}\x1b[0m, uid={})",
            self.current_user,
            self.current_role.as_str(),
            self.current_uid
        );
        let rows = [
            header,
            "----------------------------------------------".into(),
            format!(
                "\x1b[1;33mOS:\x1b[0m       Tsundoku OS {} x86_64 ({profile})",
                env!("CARGO_PKG_VERSION")
            ),
            format!("\x1b[1;33mHost:\x1b[0m     {hypervisor}"),
            format!("\x1b[1;33mCPU:\x1b[0m      {cpu_display}"),
            format!("\x1b[1;33mFlags:\x1b[0m    {features}"),
            format!(
                "\x1b[1;33mMemory:\x1b[0m   {} MiB / {} MiB ({mem_pct}% | kernel {mem_kernel_kib} KiB)",
                mem_used_kib / 1024,
                mem_total_kib / 1024
            ),
            format!("\x1b[1;33mDisk:\x1b[0m     {storage_line}"),
            format!("\x1b[1;33mDisplay:\x1b[0m  {lfb_w}x{lfb_h} @ {lfb_bpp}bpp (term {term_sz})"),
            format!("\x1b[1;33mGraph:\x1b[0m    {nodes} nodes, {wires} wires, {zc_pages} Zero-Copy pages"),
            format!("\x1b[1;33mClock:\x1b[0m    {rtc_utc}"),
            format!("\x1b[1;33mUptime:\x1b[0m   {up_mins}m {up_rem}s"),
        ];

        let mut out = String::new();
        for (i, info) in rows.iter().enumerate() {
            let l = if i < logo.len() { logo[i] } else { logo[4] };
            out.push_str(l);
            out.push_str("  ");
            out.push_str(info);
            out.push('\n');
        }
        out
    }
}

fn load_net_conf(host: &mut dyn YomiHost) -> tsundoku_nmtui::NetConfig {
    host.fs_read_file("/.net.conf")
        .map(|b| tsundoku_nmtui::NetConfig::parse(&String::from_utf8_lossy(&b)))
        .unwrap_or_default()
}

fn save_net_conf(host: &mut dyn YomiHost, cfg: &tsundoku_nmtui::NetConfig) {
    let data = cfg.serialize();
    let _ = host.fs_write_file("/.net.conf", data.as_bytes(), false);
    let _ = host.fs_sync();
}

fn fetch_salt_hex(host: &mut dyn YomiHost) -> String {
    if let Ok(raw) = host.shisho_command("rand") {
        let trimmed = raw.trim().trim_start_matches("0x");
        if trimmed.len() >= 16 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            return trimmed[..16].to_ascii_lowercase();
        }
    }
    "5453554e444f4b55".into()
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

    #[test]
    fn sha256_and_multiuser_auth_roles_and_fastfetch_work() {
        // FIPS 180-4 SHA-256 standard vector for "abc".
        assert_eq!(
            auth::sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let mut host = MockHost::new();
        let mut sh = YomiShell::new();
        sh.load_users(&mut host);

        let (st, who) = sh.eval_line_captured(&mut host, "whoami");
        assert_eq!(st, 0);
        assert_eq!(who.trim(), "user");

        // Admin creates a standard user `alice` with password `secret`.
        let (st_add, _) = sh.eval_line_captured(&mut host, "useradd alice secret standard");
        assert_eq!(st_add, 0);
        assert!(host.fs_stat("/alice/Trash").is_ok());

        // Switching to `alice` with wrong password fails, right password succeeds.
        let (st_bad, _) = sh.eval_line_captured(&mut host, "su alice wrong");
        assert_ne!(st_bad, 0);
        let (st_ok, _) = sh.eval_line_captured(&mut host, "su alice secret");
        assert_eq!(st_ok, 0);
        assert_eq!(sh.current_user, "alice");
        assert_eq!(sh.current_role, UserRole::Standard);

        // Standard user cannot run privileged node-control or user-admin commands.
        let (st_deny, out_deny) = sh.eval_line_captured(&mut host, "kill fb-console");
        assert_eq!(st_deny, 1);
        assert!(out_deny.contains("permission denied"));

        // Switch back to admin `user` and delete `alice`.
        let (st_back, _) = sh.eval_line_captured(&mut host, "su user tsundoku");
        assert_eq!(st_back, 0);
        let (st_del, _) = sh.eval_line_captured(&mut host, "userdel alice");
        assert_eq!(st_del, 0);
    }
}
