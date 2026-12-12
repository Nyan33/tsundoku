#![no_std]
#![deny(unsafe_code)]

//! **Tsundoku `nmtui`** — Interactive Network Manager TUI & Config Engine (`#![no_std]` + `alloc`).
//!
//! Manages persistent `BunkoFS` network configuration (`/.net.conf`), live IPv4 DHCP/Static
//! settings, custom DNS servers (Cloudflare / Google / Quad9 / manual), and Wi-Fi connection
//! profiles over `schema::NET_RPC_V1`.

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use tsundoku_tui::{ScreenBuffer, Style, TuiKey, color};

/// Persistent network configuration stored in `/.net.conf` on `BunkoFS`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetConfig {
    pub mode_static: bool,
    pub ip_cidr: String,
    pub gateway: String,
    pub dns_override: bool,
    pub dns1: String,
    pub dns2: String,
    pub wifi_ssid: String,
    pub wifi_security: String,
    pub wifi_pass: String,
    pub wifi_connected: bool,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            mode_static: false,
            ip_cidr: "10.0.2.15/24".into(),
            gateway: "10.0.2.2".into(),
            dns_override: false,
            dns1: "1.1.1.1".into(),
            dns2: "8.8.8.8".into(),
            wifi_ssid: "Tsundoku-Lab-5G".into(),
            wifi_security: "WPA2-PSK".into(),
            wifi_pass: String::new(),
            wifi_connected: false,
        }
    }
}

impl NetConfig {
    /// Parses `key=value` lines from `/.net.conf` (ignoring `#` comments).
    pub fn parse(text: &str) -> Self {
        let mut cfg = Self::default();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();
            match key {
                "mode" => cfg.mode_static = val.eq_ignore_ascii_case("static"),
                "ip" => {
                    if !val.is_empty() {
                        cfg.ip_cidr = val.to_string();
                    }
                }
                "gateway" => {
                    if !val.is_empty() {
                        cfg.gateway = val.to_string();
                    }
                }
                "dns_override" => cfg.dns_override = val == "true" || val == "1",
                "dns1" => cfg.dns1 = val.to_string(),
                "dns2" => cfg.dns2 = val.to_string(),
                "wifi_ssid" => cfg.wifi_ssid = val.to_string(),
                "wifi_security" => cfg.wifi_security = val.to_string(),
                "wifi_pass" => cfg.wifi_pass = val.to_string(),
                "wifi_connected" => cfg.wifi_connected = val == "true" || val == "1",
                _ => {}
            }
        }
        cfg
    }

    /// Serializes config to human-readable `/.net.conf` format (also editable in `Fude`).
    pub fn serialize(&self) -> String {
        format!(
            "# Tsundoku OS Network Configuration (edit via `nmtui`, `dns set`, `wifi`, or `fude /.net.conf`)\n\
             mode={}\n\
             ip={}\n\
             gateway={}\n\
             dns_override={}\n\
             dns1={}\n\
             dns2={}\n\
             wifi_connected={}\n\
             wifi_ssid={}\n\
             wifi_security={}\n\
             wifi_pass={}\n",
            if self.mode_static { "static" } else { "dhcp" },
            self.ip_cidr,
            self.gateway,
            if self.dns_override { "true" } else { "false" },
            self.dns1,
            self.dns2,
            if self.wifi_connected { "true" } else { "false" },
            self.wifi_ssid,
            self.wifi_security,
            self.wifi_pass,
        )
    }

    /// Builds the sequence of live `NET_RPC_V1` commands required to apply this config to `net-stack`.
    pub fn apply_commands(&self) -> Vec<String> {
        let mut cmds = Vec::new();
        if self.mode_static {
            cmds.push(format!("config static {} {}", self.ip_cidr, self.gateway));
        } else {
            cmds.push("config mode dhcp".into());
        }
        if self.dns_override && !self.dns1.trim().is_empty() {
            if self.dns2.trim().is_empty() {
                cmds.push(format!("config dns {}", self.dns1.trim()));
            } else {
                cmds.push(format!("config dns {} {}", self.dns1.trim(), self.dns2.trim()));
            }
        } else {
            cmds.push("config dns auto".into());
        }
        if self.wifi_connected && !self.wifi_ssid.trim().is_empty() {
            if self.wifi_pass.is_empty() {
                cmds.push(format!("wifi connect {}", self.wifi_ssid.trim()));
            } else {
                cmds.push(format!(
                    "wifi connect {} {}",
                    self.wifi_ssid.trim(),
                    self.wifi_pass
                ));
            }
        } else {
            cmds.push("wifi disconnect".into());
        }
        cmds
    }
}

/// Host bridge implemented by `nodes/yomi` (over `BunkoFS` + `NET_RPC_V1`) and test mocks.
pub trait NmtuiBackend {
    fn load_net_config(&mut self) -> Option<String>;
    fn save_net_config(&mut self, content: &str) -> Result<(), i32>;
    fn net_rpc(&mut self, cmd: &str) -> Result<String, i32>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WifiEntry {
    pub ssid: String,
    pub rssi: String,
    pub band: String,
    pub security: String,
    pub connected: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum NmtuiEvent {
    Continue,
    Exit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Screen {
    MainMenu,
    EditConnection,
    WifiList,
    WifiPassword { target_idx: usize, password: String },
    Status,
}

const DNS_PRESETS: &[(&str, &str, &str, bool)] = &[
    ("Cloudflare", "1.1.1.1", "1.0.0.1", true),
    ("Google", "8.8.8.8", "8.8.4.4", true),
    ("Quad9", "9.9.9.9", "149.112.112.112", true),
    ("Auto DHCP", "10.0.2.3", "", false),
];

/// Interactive `nmtui`-style Network Manager TUI application.
pub struct NmtuiApp {
    buf: ScreenBuffer,
    screen: Screen,
    main_idx: usize,
    edit_row: usize,
    preset_idx: usize,
    wifi_idx: usize,
    cfg: NetConfig,
    wifi_list: Vec<WifiEntry>,
    status_lines: Vec<String>,
    toast: String,
}

impl NmtuiApp {
    pub fn new(cols: usize, rows: usize, backend: &mut dyn NmtuiBackend) -> Self {
        let cfg = backend
            .load_net_config()
            .map(|s| NetConfig::parse(&s))
            .unwrap_or_default();
        let mut app = Self {
            buf: ScreenBuffer::new(cols.max(60), rows.max(20)),
            screen: Screen::MainMenu,
            main_idx: 0,
            edit_row: 0,
            preset_idx: 0,
            wifi_idx: 0,
            cfg,
            wifi_list: Vec::new(),
            status_lines: Vec::new(),
            toast: "Use Up/Down + Enter to navigate, Esc/Q to quit.".into(),
        };
        app.refresh_wifi(backend);
        app.refresh_status(backend);
        app
    }

    pub fn config(&self) -> &NetConfig {
        &self.cfg
    }

    fn refresh_wifi(&mut self, backend: &mut dyn NmtuiBackend) {
        self.wifi_list.clear();
        if let Ok(raw) = backend.net_rpc("wifi scan --raw") {
            for line in raw.lines() {
                // Format from net-stack: `*| |<ssid>\t<rssi>\t<band>\t<security>`
                if let Some(rest) = line.strip_prefix("SCAN\t") {
                    let parts: Vec<&str> = rest.split('\t').collect();
                    if parts.len() >= 5 {
                        self.wifi_list.push(WifiEntry {
                            connected: parts[0] == "*",
                            ssid: parts[1].to_string(),
                            rssi: parts[2].to_string(),
                            band: parts[3].to_string(),
                            security: parts[4].to_string(),
                        });
                    }
                }
            }
        }
        if self.wifi_list.is_empty() {
            self.wifi_list.push(WifiEntry {
                ssid: "Tsundoku-Lab-5G".into(),
                rssi: "-42 dBm".into(),
                band: "5GHz".into(),
                security: "WPA2-PSK".into(),
                connected: self.cfg.wifi_connected && self.cfg.wifi_ssid == "Tsundoku-Lab-5G",
            });
            self.wifi_list.push(WifiEntry {
                ssid: "Guest-Open-WiFi".into(),
                rssi: "-58 dBm".into(),
                band: "2.4GHz".into(),
                security: "Open".into(),
                connected: self.cfg.wifi_connected && self.cfg.wifi_ssid == "Guest-Open-WiFi",
            });
        }
        if self.wifi_idx >= self.wifi_list.len() {
            self.wifi_idx = 0;
        }
    }

    fn refresh_status(&mut self, backend: &mut dyn NmtuiBackend) {
        self.status_lines.clear();
        match backend.net_rpc("ip") {
            Ok(text) => {
                for line in text.lines() {
                    self.status_lines.push(line.to_string());
                }
            }
            Err(e) => self
                .status_lines
                .push(format!("net-stack unavailable (err={e})")),
        }
        if let Ok(ws) = backend.net_rpc("wifi status") {
            self.status_lines.push(String::new());
            for line in ws.lines() {
                self.status_lines.push(line.to_string());
            }
        }
    }

    fn save_and_apply(&mut self, backend: &mut dyn NmtuiBackend) {
        let serialized = self.cfg.serialize();
        if let Err(e) = backend.save_net_config(&serialized) {
            self.toast = format!("Failed to save /.net.conf (err={e})");
            return;
        }
        let mut last_msg = String::from("Saved /.net.conf & applied live!");
        for cmd in self.cfg.apply_commands() {
            match backend.net_rpc(&cmd) {
                Ok(resp) => {
                    if let Some(first) = resp.lines().next()
                        && !first.is_empty()
                    {
                        last_msg = format!("Applied: {first}");
                    }
                }
                Err(e) => {
                    last_msg = format!("Saved config; RPC '{cmd}' failed ({e})");
                }
            }
        }
        self.toast = last_msg;
        self.refresh_wifi(backend);
        self.refresh_status(backend);
    }

    pub fn handle_key(&mut self, key: TuiKey, backend: &mut dyn NmtuiBackend) -> NmtuiEvent {
        if matches!(key, TuiKey::Ctrl(b'c')) {
            return NmtuiEvent::Exit;
        }

        match self.screen.clone() {
            Screen::MainMenu => match key {
                TuiKey::Up | TuiKey::Char(b'k') => {
                    self.main_idx = if self.main_idx == 0 { 3 } else { self.main_idx - 1 };
                }
                TuiKey::Down | TuiKey::Char(b'j') | TuiKey::Tab => {
                    self.main_idx = (self.main_idx + 1) % 4;
                }
                TuiKey::Enter | TuiKey::Char(b' ') => match self.main_idx {
                    0 => {
                        self.edit_row = 0;
                        self.screen = Screen::EditConnection;
                        self.toast = "Tab/Up/Down to move, Type to edit, Ctrl+S or Enter on Save.".into();
                    }
                    1 => {
                        self.refresh_wifi(backend);
                        self.screen = Screen::WifiList;
                        self.toast = "Enter=Connect, D=Disconnect, R=Rescan, Esc=Back".into();
                    }
                    2 => {
                        self.refresh_status(backend);
                        self.screen = Screen::Status;
                        self.toast = "P=Ping Gateway, T=Test DNS (example.com), R=Refresh, Esc=Back".into();
                    }
                    _ => return NmtuiEvent::Exit,
                },
                TuiKey::Esc | TuiKey::Char(b'q') | TuiKey::Char(b'Q') => return NmtuiEvent::Exit,
                _ => {}
            },

            Screen::EditConnection => match key {
                TuiKey::Esc => {
                    self.screen = Screen::MainMenu;
                    self.toast = "Returned to main menu.".into();
                }
                TuiKey::Ctrl(b's') => self.save_and_apply(backend),
                TuiKey::Up => {
                    self.edit_row = if self.edit_row == 0 { 7 } else { self.edit_row - 1 };
                }
                TuiKey::Down | TuiKey::Tab => {
                    self.edit_row = (self.edit_row + 1) % 8;
                }
                TuiKey::Left if self.edit_row == 6 => {
                    self.preset_idx = if self.preset_idx == 0 {
                        DNS_PRESETS.len() - 1
                    } else {
                        self.preset_idx - 1
                    };
                }
                TuiKey::Right if self.edit_row == 6 => {
                    self.preset_idx = (self.preset_idx + 1) % DNS_PRESETS.len();
                }
                TuiKey::Left | TuiKey::Right | TuiKey::Char(b' ') if self.edit_row == 0 => {
                    self.cfg.mode_static = !self.cfg.mode_static;
                }
                TuiKey::Left | TuiKey::Right | TuiKey::Char(b' ') if self.edit_row == 3 => {
                    self.cfg.dns_override = !self.cfg.dns_override;
                }
                TuiKey::Enter => match self.edit_row {
                    0 => self.cfg.mode_static = !self.cfg.mode_static,
                    3 => self.cfg.dns_override = !self.cfg.dns_override,
                    6 => {
                        let (label, d1, d2, ov) = DNS_PRESETS[self.preset_idx];
                        self.cfg.dns_override = ov;
                        self.cfg.dns1 = d1.into();
                        self.cfg.dns2 = d2.into();
                        self.toast = format!(
                            "Preset '{label}' loaded ({d1}) — press Save & Apply or Ctrl+S!"
                        );
                    }
                    7 => self.save_and_apply(backend),
                    _ => self.edit_row = (self.edit_row + 1) % 8,
                },
                TuiKey::Backspace => {
                    if let Some(field) = self.active_edit_field_mut() {
                        field.pop();
                    }
                }
                TuiKey::Char(ch) if (0x21..=0x7E).contains(&ch) => {
                    if let Some(field) = self.active_edit_field_mut()
                        && field.len() < 32
                    {
                        field.push(ch as char);
                    }
                }
                _ => {}
            },

            Screen::WifiList => match key {
                TuiKey::Esc | TuiKey::Char(b'q') | TuiKey::Char(b'Q') => {
                    self.screen = Screen::MainMenu;
                    self.toast = "Returned to main menu.".into();
                }
                TuiKey::Up | TuiKey::Char(b'k') => {
                    if !self.wifi_list.is_empty() {
                        self.wifi_idx = if self.wifi_idx == 0 {
                            self.wifi_list.len() - 1
                        } else {
                            self.wifi_idx - 1
                        };
                    }
                }
                TuiKey::Down | TuiKey::Char(b'j') | TuiKey::Tab => {
                    if !self.wifi_list.is_empty() {
                        self.wifi_idx = (self.wifi_idx + 1) % self.wifi_list.len();
                    }
                }
                TuiKey::Char(b'r') | TuiKey::Char(b'R') => {
                    self.refresh_wifi(backend);
                    self.toast = format!("Rescanned wlan0 ({} network(s) found).", self.wifi_list.len());
                }
                TuiKey::Char(b'd') | TuiKey::Char(b'D') => {
                    self.cfg.wifi_connected = false;
                    let _ = backend.net_rpc("wifi disconnect");
                    let _ = backend.save_net_config(&self.cfg.serialize());
                    self.refresh_wifi(backend);
                    self.toast = "Disconnected wlan0 and saved /.net.conf.".into();
                }
                TuiKey::Enter => {
                    if let Some(net) = self.wifi_list.get(self.wifi_idx).cloned() {
                        if net.security.eq_ignore_ascii_case("Open") {
                            self.connect_wifi_entry(&net, "", backend);
                        } else {
                            self.screen = Screen::WifiPassword {
                                target_idx: self.wifi_idx,
                                password: String::new(),
                            };
                            self.toast = format!(
                                "Enter passphrase for '{}' ({}), Enter=Connect, Esc=Cancel",
                                net.ssid, net.security
                            );
                        }
                    }
                }
                _ => {}
            },

            Screen::WifiPassword {
                target_idx,
                mut password,
            } => match key {
                TuiKey::Esc => {
                    self.screen = Screen::WifiList;
                    self.toast = "Cancelled Wi-Fi authentication.".into();
                }
                TuiKey::Backspace => {
                    password.pop();
                    self.screen = Screen::WifiPassword {
                        target_idx,
                        password,
                    };
                }
                TuiKey::Char(ch) if (0x20..=0x7E).contains(&ch) => {
                    if password.len() < 48 {
                        password.push(ch as char);
                    }
                    self.screen = Screen::WifiPassword {
                        target_idx,
                        password,
                    };
                }
                TuiKey::Enter => {
                    if let Some(net) = self.wifi_list.get(target_idx).cloned() {
                        self.connect_wifi_entry(&net, &password, backend);
                    }
                    self.screen = Screen::WifiList;
                }
                _ => {
                    self.screen = Screen::WifiPassword {
                        target_idx,
                        password,
                    };
                }
            },

            Screen::Status => match key {
                TuiKey::Esc | TuiKey::Char(b'q') | TuiKey::Char(b'Q') => {
                    self.screen = Screen::MainMenu;
                    self.toast = "Returned to main menu.".into();
                }
                TuiKey::Char(b'r') | TuiKey::Char(b'R') => {
                    self.refresh_status(backend);
                    self.toast = "Refreshed live network status.".into();
                }
                TuiKey::Char(b'p') | TuiKey::Char(b'P') => {
                    let gw = self.cfg.gateway.clone();
                    match backend.net_rpc(&format!("ping {gw} 2 --fast")) {
                        Ok(out) => {
                            let summary = out.lines().last().unwrap_or("done");
                            self.toast = format!("Ping {gw}: {summary}");
                        }
                        Err(e) => self.toast = format!("Ping failed ({e})"),
                    }
                    self.refresh_status(backend);
                }
                TuiKey::Char(b't') | TuiKey::Char(b'T') => {
                    match backend.net_rpc("dns example.com") {
                        Ok(out) => self.toast = format!("DNS test: {}", out.trim()),
                        Err(e) => self.toast = format!("DNS test failed ({e})"),
                    }
                    self.refresh_status(backend);
                }
                _ => {}
            },
        }
        NmtuiEvent::Continue
    }

    fn connect_wifi_entry(
        &mut self,
        net: &WifiEntry,
        password: &str,
        backend: &mut dyn NmtuiBackend,
    ) {
        let cmd = if password.is_empty() {
            format!("wifi connect {}", net.ssid)
        } else {
            format!("wifi connect {} {}", net.ssid, password)
        };
        match backend.net_rpc(&cmd) {
            Ok(resp) => {
                if resp.starts_with("OK") || resp.contains("Connected") {
                    self.cfg.wifi_ssid = net.ssid.clone();
                    self.cfg.wifi_security = net.security.clone();
                    self.cfg.wifi_pass = password.to_string();
                    self.cfg.wifi_connected = true;
                    let _ = backend.save_net_config(&self.cfg.serialize());
                    self.toast = format!("Connected to '{}' & saved /.net.conf!", net.ssid);
                } else {
                    self.toast = resp.trim().to_string();
                }
            }
            Err(e) => self.toast = format!("Wi-Fi connect RPC error ({e})"),
        }
        self.refresh_wifi(backend);
    }

    fn active_edit_field_mut(&mut self) -> Option<&mut String> {
        match self.edit_row {
            1 => Some(&mut self.cfg.ip_cidr),
            2 => Some(&mut self.cfg.gateway),
            4 => Some(&mut self.cfg.dns1),
            5 => Some(&mut self.cfg.dns2),
            _ => None,
        }
    }

    /// Renders the current `nmtui` screen and emits a minimal ANSI diff string.
    pub fn render(&mut self) -> String {
        let cols = self.buf.cols;
        let rows = self.buf.rows;
        self.buf.clear();

        let header_style = Style {
            fg: color::BRIGHT_WHITE,
            bg: color::BLUE,
            bold: true,
            reverse: false,
        };
        let box_border = Style {
            fg: color::BRIGHT_CYAN,
            bg: color::DEFAULT,
            bold: true,
            reverse: false,
        };
        let label_style = Style::fg_bold(color::BRIGHT_YELLOW);
        let text_style = Style::fg(color::WHITE);
        let dim_style = Style::fg(color::GRAY);
        let selected_style = Style {
            fg: color::BLACK,
            bg: color::BRIGHT_CYAN,
            bold: true,
            reverse: false,
        };
        let ok_style = Style::fg_bold(color::BRIGHT_GREEN);

        // Top bar
        let title = " Tsundoku OS NetworkManager TUI (nmtui) — Config: /.net.conf ";
        self.buf.fill_row(0, b' ', header_style);
        self.buf.put_str(0, 0, title, header_style);

        // Centered dialog box dimensions
        let box_w = 76usize.min(cols.saturating_sub(4));
        let box_h = 18usize.min(rows.saturating_sub(4));
        let x0 = (cols.saturating_sub(box_w)) / 2;
        let y0 = (rows.saturating_sub(box_h)) / 2;

        draw_box(&mut self.buf, x0, y0, box_w, box_h, box_border);

        match &self.screen {
            Screen::MainMenu => {
                self.buf.put_str(
                    x0 + 3,
                    y0,
                    " NetworkManager TUI ",
                    Style::fg_bold(color::BRIGHT_WHITE),
                );
                self.buf.put_str(
                    x0 + 3,
                    y0 + 2,
                    "Select an option to configure networking & Wi-Fi:",
                    text_style,
                );
                let items = [
                    "1. Edit a connection        (IPv4 DHCP/Static & Custom DNS)",
                    "2. Activate a Wi-Fi network (Scan & connect wlan0 profiles)",
                    "3. Live Network Status      (eth0/wlan0, Ping & DNS test)  ",
                    "4. Quit                     (Return to Yomi shell)         ",
                ];
                for (i, item) in items.iter().enumerate() {
                    let st = if i == self.main_idx {
                        selected_style
                    } else {
                        text_style
                    };
                    let prefix = if i == self.main_idx { " > " } else { "   " };
                    self.buf.put_str(x0 + 4, y0 + 5 + i * 2, prefix, st);
                    self.buf.put_str(x0 + 7, y0 + 5 + i * 2, item, st);
                }
                let dns_summary = if self.cfg.dns_override {
                    format!("Custom ({}, {})", self.cfg.dns1, self.cfg.dns2)
                } else {
                    "Auto (DHCP)".into()
                };
                let wifi_summary = if self.cfg.wifi_connected {
                    format!("Connected: {}", self.cfg.wifi_ssid)
                } else {
                    "Disconnected".into()
                };
                self.buf.put_str(
                    x0 + 3,
                    y0 + box_h - 3,
                    &format!("DNS: {dns_summary}   |   Wi-Fi: {wifi_summary}"),
                    ok_style,
                );
            }

            Screen::EditConnection => {
                self.buf.put_str(
                    x0 + 3,
                    y0,
                    " Edit Connection (eth0 / Custom DNS) ",
                    Style::fg_bold(color::BRIGHT_WHITE),
                );
                let mode_val = if self.cfg.mode_static {
                    "[ Manual (Static) ]  (Space to toggle)"
                } else {
                    "[ DHCP (Automatic) ] (Space to toggle)"
                };
                let dns_mode_val = if self.cfg.dns_override {
                    "[ Custom DNS Servers ] (Space to toggle)"
                } else {
                    "[ Automatic (DHCP) ]   (Space to toggle)"
                };
                let (p_name, p_d1, _, _) = DNS_PRESETS[self.preset_idx];
                let preset_val = format!("< {p_name} ({p_d1}) >  (Left/Right + Enter)");

                let rows_data: [(&str, String); 8] = [
                    ("IPv4 Mode:    ", mode_val.into()),
                    ("IPv4 CIDR:    ", format!("[ {:<24} ]", self.cfg.ip_cidr)),
                    ("Gateway:      ", format!("[ {:<24} ]", self.cfg.gateway)),
                    ("DNS Mode:     ", dns_mode_val.into()),
                    ("Primary DNS:  ", format!("[ {:<24} ]", self.cfg.dns1)),
                    ("Secondary DNS:", format!("[ {:<24} ]", self.cfg.dns2)),
                    ("DNS Preset:   ", preset_val),
                    ("Action:       ", "[   Save & Apply to net-stack (Ctrl+S)   ]".into()),
                ];

                for (i, (lbl, val)) in rows_data.iter().enumerate() {
                    let y = y0 + 2 + i + usize::from(i >= 3) + usize::from(i >= 7);
                    if y >= y0 + box_h - 1 {
                        break;
                    }
                    self.buf.put_str(x0 + 3, y, lbl, label_style);
                    let st = if i == self.edit_row {
                        selected_style
                    } else if i == 7 {
                        ok_style
                    } else {
                        text_style
                    };
                    self.buf.put_str(x0 + 18, y, val, st);
                }
            }

            Screen::WifiList => {
                self.buf.put_str(
                    x0 + 3,
                    y0,
                    " Activate a Wi-Fi Connection (wlan0) ",
                    Style::fg_bold(color::BRIGHT_WHITE),
                );
                self.buf.put_str(
                    x0 + 3,
                    y0 + 2,
                    "   SSID                      SIGNAL      BAND    SECURITY",
                    label_style,
                );
                for (i, net) in self.wifi_list.iter().enumerate().take(box_h.saturating_sub(6)) {
                    let st = if i == self.wifi_idx {
                        selected_style
                    } else if net.connected {
                        ok_style
                    } else {
                        text_style
                    };
                    let mark = if net.connected { "*" } else { " " };
                    let line = format!(
                        " {mark} {:<25} {:<11} {:<7} {:<12}",
                        net.ssid, net.rssi, net.band, net.security
                    );
                    self.buf.put_str(x0 + 3, y0 + 4 + i, &line, st);
                }
                self.buf.put_str(
                    x0 + 3,
                    y0 + box_h - 2,
                    "[Enter] Connect   [D] Disconnect   [R] Rescan   [Esc] Back",
                    dim_style,
                );
            }

            Screen::WifiPassword {
                target_idx,
                password,
            } => {
                let ssid = self
                    .wifi_list
                    .get(*target_idx)
                    .map(|n| n.ssid.as_str())
                    .unwrap_or("Wi-Fi");
                let sec = self
                    .wifi_list
                    .get(*target_idx)
                    .map(|n| n.security.as_str())
                    .unwrap_or("WPA2-PSK");
                self.buf.put_str(
                    x0 + 3,
                    y0,
                    " Wi-Fi Authentication ",
                    Style::fg_bold(color::BRIGHT_WHITE),
                );
                self.buf.put_str(
                    x0 + 4,
                    y0 + 4,
                    &format!("Network:  {ssid} ({sec})"),
                    label_style,
                );
                let masked: String = core::iter::repeat_n('*', password.len()).collect();
                self.buf.put_str(x0 + 4, y0 + 7, "Password:", label_style);
                self.buf.put_str(
                    x0 + 15,
                    y0 + 7,
                    &format!("[ {:<36} ]", masked),
                    selected_style,
                );
                self.buf.put_str(
                    x0 + 4,
                    y0 + 10,
                    "Tip: WPA2/WPA3 requires >= 8 characters. Press Enter to connect.",
                    dim_style,
                );
            }

            Screen::Status => {
                self.buf.put_str(
                    x0 + 3,
                    y0,
                    " Live Network Status & Diagnostics ",
                    Style::fg_bold(color::BRIGHT_WHITE),
                );
                for (i, line) in self
                    .status_lines
                    .iter()
                    .enumerate()
                    .take(box_h.saturating_sub(4))
                {
                    let clipped: String = line.chars().take(box_w.saturating_sub(6)).collect();
                    self.buf.put_str(x0 + 3, y0 + 2 + i, &clipped, text_style);
                }
                self.buf.put_str(
                    x0 + 3,
                    y0 + box_h - 2,
                    "[P] Ping Gateway   [T] Test DNS   [R] Refresh   [Esc] Back",
                    dim_style,
                );
            }
        }

        // Bottom toast/status bar
        self.buf.fill_row(rows - 1, b' ', header_style);
        self.buf
            .put_str(1, rows - 1, &self.toast, header_style);

        self.buf.render_diff(0, 0)
    }
}

fn draw_box(buf: &mut ScreenBuffer, x0: usize, y0: usize, w: usize, h: usize, style: Style) {
    if w < 2 || h < 2 {
        return;
    }
    buf.put_str(x0, y0, "+", style);
    buf.put_str(x0 + w - 1, y0, "+", style);
    buf.put_str(x0, y0 + h - 1, "+", style);
    buf.put_str(x0 + w - 1, y0 + h - 1, "+", style);
    for x in (x0 + 1)..(x0 + w - 1) {
        buf.put_str(x, y0, "-", style);
        buf.put_str(x, y0 + h - 1, "-", style);
    }
    for y in (y0 + 1)..(y0 + h - 1) {
        buf.put_str(x0, y, "|", style);
        buf.put_str(x0 + w - 1, y, "|", style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockBackend {
        saved: String,
        rpcs: Vec<String>,
    }

    impl MockBackend {
        fn new() -> Self {
            Self {
                saved: NetConfig::default().serialize(),
                rpcs: Vec::new(),
            }
        }
    }

    impl NmtuiBackend for MockBackend {
        fn load_net_config(&mut self) -> Option<String> {
            Some(self.saved.clone())
        }
        fn save_net_config(&mut self, content: &str) -> Result<(), i32> {
            self.saved = content.to_string();
            Ok(())
        }
        fn net_rpc(&mut self, cmd: &str) -> Result<String, i32> {
            self.rpcs.push(cmd.to_string());
            if cmd == "wifi scan --raw" {
                Ok("SCAN\t \tTsundoku-Lab-5G\t-42 dBm\t5GHz\tWPA2-PSK\nSCAN\t \tGuest-Open\t-60 dBm\t2.4GHz\tOpen\n".into())
            } else if cmd.starts_with("wifi connect") {
                Ok("OK Connected to Wi-Fi\n".into())
            } else {
                Ok("OK\n".into())
            }
        }
    }

    #[test]
    fn net_config_roundtrip_and_nmtui_custom_dns_and_wifi_work() {
        let mut backend = MockBackend::new();
        let mut app = NmtuiApp::new(100, 30, &mut backend);
        let first = app.render();
        assert!(!first.is_empty());

        // Enter Edit Connection, toggle Custom DNS, save & apply!
        assert_eq!(app.handle_key(TuiKey::Enter, &mut backend), NmtuiEvent::Continue);
        assert_eq!(app.screen, Screen::EditConnection);
        // Move down to row 6 (DNS Preset: Cloudflare 1.1.1.1) and press Enter
        for _ in 0..6 {
            app.handle_key(TuiKey::Down, &mut backend);
        }
        app.handle_key(TuiKey::Enter, &mut backend);
        assert!(app.config().dns_override);
        assert_eq!(app.config().dns1, "1.1.1.1");

        // Ctrl+S saves to /.net.conf and sends `config dns 1.1.1.1 1.0.0.1`
        app.handle_key(TuiKey::Ctrl(b's'), &mut backend);
        assert!(backend.rpcs.iter().any(|c| c == "config dns 1.1.1.1 1.0.0.1"));
        let reparsed = NetConfig::parse(&backend.saved);
        assert!(reparsed.dns_override);
        assert_eq!(reparsed.dns1, "1.1.1.1");

        // Back to menu -> Activate Wi-Fi -> connect to Open network (#1)
        app.handle_key(TuiKey::Esc, &mut backend);
        app.handle_key(TuiKey::Down, &mut backend);
        app.handle_key(TuiKey::Enter, &mut backend);
        assert_eq!(app.screen, Screen::WifiList);
        app.handle_key(TuiKey::Down, &mut backend);
        app.handle_key(TuiKey::Enter, &mut backend);
        assert!(app.config().wifi_connected);
        assert_eq!(app.config().wifi_ssid, "Guest-Open");

        // Quit cleanly
        app.handle_key(TuiKey::Esc, &mut backend);
        assert_eq!(app.handle_key(TuiKey::Char(b'q'), &mut backend), NmtuiEvent::Exit);
    }
}
