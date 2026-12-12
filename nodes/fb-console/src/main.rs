#![no_std]
#![no_main]

//! Ring 3 linear framebuffer console node (`fb-console`).
//!
//! - Slot 0 (in):  `CONSOLE_TEXT_V1` from `router-demo`
//! - Slot 1 (in):  `FRAMEBUFFER_V1` Zero-Copy 64 KiB banner from `router-demo`
//! - Slot 2 (out): `FRAMEBUFFER_V1` Zero-Copy ping-pong return to `router-demo`
//! - Slot 3 (in):  optional `FRAMEBUFFER_V1` from `uam-probe` (M3 fail-fast oracle)

mod font;

use core::panic::PanicInfo;

use tsundoku_node::{
    BannerFrameMeta, ConsoleTextChunk, ControlPage, ControlPageClient, FramebufferMeta, NodeLoop,
    PagePerms, WaitMask, recv_pages, schema, send_pages, sys_debug_log,
};

const CELL_W: u32 = 8;
const CELL_H: u32 = 16;
const MARGIN_X: u32 = 16;
const MARGIN_Y: u32 = 16;

const BG_COLOR: u32 = 0x001E_2D40;
const FG_COLOR: u32 = 0x00F2_ECE1;
const CURSOR_COLOR: u32 = 0x0000_A59B;
const UAM_MAGIC_TAG: u64 = 0x5453_554E_444F_4B55;

/// Pre-filled background scanline for instant full-screen `clear()` and line erases.
static BG_SCANLINE: [u32; 2048] = [BG_COLOR; 2048];

/// Warm Japanese-ink inspired 16-color ANSI SGR palette.
const ANSI_PALETTE: [u32; 16] = [
    0x0014_1E2B, // 0 black
    0x00D9_534F, // 1 red
    0x0066_BB6A, // 2 green
    0x00E6_B450, // 3 yellow
    0x005C_9CE6, // 4 blue
    0x00B3_88EB, // 5 magenta
    0x004D_D0E1, // 6 cyan
    0x00E6_E1D5, // 7 white
    0x005A_6B7C, // 8 bright black (gray)
    0x00FF_7B72, // 9 bright red
    0x008A_E68E, // 10 bright green
    0x00FF_D573, // 11 bright yellow
    0x0082_B8FF, // 12 bright blue
    0x00D2_A8FF, // 13 bright magenta
    0x0076_E4F7, // 14 bright cyan
    0x00FF_FBF2, // 15 bright white
];

#[derive(Copy, Clone, PartialEq, Eq)]
enum AnsiState {
    Normal,
    Esc,
    Csi,
}

fn fnv1a_32(data: &[u8]) -> u32 {
    let mut hash: u32 = 0x811C_9DC5;
    for &b in data {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

struct FbConsole {
    fb: Option<FramebufferMeta>,
    col: u32,
    row: u32,
    cols: u32,
    rows: u32,
    fg: u32,
    bg: u32,
    bold: bool,
    reverse: bool,
    ansi_state: AnsiState,
    csi_params: [u16; 4],
    csi_count: usize,
    csi_cur: u16,
    csi_has_digit: bool,
    csi_private: bool,
    cursor_enabled: bool,
    cursor_drawn: bool,
    pending_wrap: bool,
    cursor_saved: [u32; (CELL_W * 3) as usize],
    line_buf: [u8; 64],
    line_len: usize,
}

impl FbConsole {
    fn new(fb: Option<FramebufferMeta>) -> Self {
        let (cols, rows) = if let Some(m) = fb {
            let usable_w = m.width.saturating_sub(MARGIN_X * 2);
            let usable_h = m.height.saturating_sub(MARGIN_Y * 2);
            ((usable_w / CELL_W).max(1), (usable_h / CELL_H).max(1))
        } else {
            (80, 25)
        };

        let mut console = Self {
            fb,
            col: 0,
            row: 0,
            cols,
            rows,
            fg: FG_COLOR,
            bg: BG_COLOR,
            bold: false,
            reverse: false,
            ansi_state: AnsiState::Normal,
            csi_params: [0; 4],
            csi_count: 0,
            csi_cur: 0,
            csi_has_digit: false,
            csi_private: false,
            cursor_enabled: true,
            cursor_drawn: false,
            pending_wrap: false,
            cursor_saved: [BG_COLOR; (CELL_W * 3) as usize],
            line_buf: [0u8; 64],
            line_len: 0,
        };
        console.clear();
        console.draw_cursor(true);
        console
    }

    #[inline]
    fn put_pixel(&self, x: u32, y: u32, color: u32) {
        let Some(fb) = self.fb else {
            return;
        };
        if x >= fb.width || y >= fb.height || fb.bpp != 32 {
            return;
        }
        let byte_off = (y as usize) * (fb.pitch as usize) + (x as usize) * 4;
        if byte_off + 4 > fb.size as usize {
            return;
        }
        let ptr = (fb.vaddr as usize + byte_off) as *mut u32;
        // SAFETY: Bounds checked against `fb.size` inside our Ring 3 mapped `MmioCap`.
        unsafe {
            ptr.write_volatile(color);
        }
    }

    fn blit_banner_top_right(&self, pixels: &[u32], width: u32, height: u32) {
        let Some(fb) = self.fb else {
            return;
        };
        let dst_x0 = fb.width.saturating_sub(width + MARGIN_X);
        let dst_y0 = MARGIN_Y;
        for y in 0..height {
            for x in 0..width {
                let idx = (y * width + x) as usize;
                if let Some(&px) = pixels.get(idx) {
                    self.put_pixel(dst_x0 + x, dst_y0 + y, px);
                }
            }
        }
    }

    fn clear(&mut self) {
        if let Some(fb) = self.fb
            && fb.bpp == 32
        {
            let copy_pixels = (fb.width as usize).min(BG_SCANLINE.len());
            let pitch = fb.pitch as usize;
            let base = fb.vaddr as usize;
            for y in 0..fb.height as usize {
                let row_ptr = (base + y * pitch) as *mut u32;
                // SAFETY: `copy_pixels <= fb.width` and within mapped LFB row.
                unsafe {
                    core::ptr::copy_nonoverlapping(BG_SCANLINE.as_ptr(), row_ptr, copy_pixels);
                }
            }
        }
        self.col = 0;
        self.row = 0;
        self.pending_wrap = false;
    }

    fn fill_rect_bg(&self, x0: u32, y0: u32, width: u32, height: u32) {
        let Some(fb) = self.fb else {
            return;
        };
        if fb.bpp != 32 || x0 >= fb.width || y0 >= fb.height {
            return;
        }
        let w = width.min(fb.width - x0) as usize;
        let h = height.min(fb.height - y0) as usize;
        let copy_pixels = w.min(BG_SCANLINE.len());
        let pitch = fb.pitch as usize;
        let base = fb.vaddr as usize;
        for dy in 0..h {
            let row_ptr = (base + (y0 as usize + dy) * pitch + (x0 as usize) * 4) as *mut u32;
            // SAFETY: Clamped to framebuffer dimensions.
            unsafe {
                core::ptr::copy_nonoverlapping(BG_SCANLINE.as_ptr(), row_ptr, copy_pixels);
            }
        }
    }

    fn draw_glyph(&self, col: u32, row: u32, ch: u8, fg: u32, bg: u32) {
        let Some(fb) = self.fb else {
            return;
        };
        if fb.bpp != 32 {
            return;
        }
        let px_x = MARGIN_X + col * CELL_W;
        let px_y = MARGIN_Y + row * CELL_H;
        if px_x + CELL_W > fb.width || px_y + CELL_H > fb.height {
            return;
        }
        let bitmap = font::glyph_8x8(ch);
        let pitch = fb.pitch as usize;
        let base = fb.vaddr as usize + (px_x as usize) * 4;
        for (gy, &bits) in bitmap.iter().enumerate() {
            let mut row_px = [bg; 8];
            for (gx, slot) in row_px.iter_mut().enumerate() {
                if (bits & (0x80 >> gx)) != 0 {
                    *slot = fg;
                }
            }
            let y0 = (px_y as usize) + gy * 2;
            let dst0 = (base + y0 * pitch) as *mut u32;
            let dst1 = (base + (y0 + 1) * pitch) as *mut u32;
            // SAFETY: Bounds verified above against `fb.width` and `fb.height`.
            unsafe {
                core::ptr::copy_nonoverlapping(row_px.as_ptr(), dst0, 8);
                core::ptr::copy_nonoverlapping(row_px.as_ptr(), dst1, 8);
            }
        }
    }

    #[inline]
    fn get_pixel(&self, x: u32, y: u32) -> u32 {
        let Some(fb) = self.fb else {
            return BG_COLOR;
        };
        if x >= fb.width || y >= fb.height || fb.bpp != 32 {
            return BG_COLOR;
        }
        let byte_off = (y as usize) * (fb.pitch as usize) + (x as usize) * 4;
        if byte_off + 4 > fb.size as usize {
            return BG_COLOR;
        }
        let ptr = (fb.vaddr as usize + byte_off) as *const u32;
        // SAFETY: Bounds checked against `fb.size` inside our Ring 3 mapped `MmioCap`.
        unsafe { ptr.read_volatile() }
    }

    fn draw_cursor(&mut self, visible: bool) {
        if visible == self.cursor_drawn {
            return;
        }
        let px_x = MARGIN_X + self.col * CELL_W;
        let px_y = MARGIN_Y + self.row * CELL_H + (CELL_H - 3);
        if visible {
            let mut idx = 0usize;
            for dy in 0..3u32 {
                for dx in 0..CELL_W {
                    self.cursor_saved[idx] = self.get_pixel(px_x + dx, px_y + dy);
                    self.put_pixel(px_x + dx, px_y + dy, CURSOR_COLOR);
                    idx += 1;
                }
            }
            self.cursor_drawn = true;
        } else {
            let mut idx = 0usize;
            for dy in 0..3u32 {
                for dx in 0..CELL_W {
                    self.put_pixel(px_x + dx, px_y + dy, self.cursor_saved[idx]);
                    idx += 1;
                }
            }
            self.cursor_drawn = false;
        }
    }

    fn scroll_up(&mut self) {
        if let Some(fb) = self.fb
            && fb.bpp == 32
        {
            let top_y = MARGIN_Y as usize;
            let scroll_lines = ((self.rows - 1) * CELL_H) as usize;
            let row_bytes = (self.cols * CELL_W * 4) as usize;
            let pitch = fb.pitch as usize;
            let margin_bytes = (MARGIN_X * 4) as usize;

            for y in 0..scroll_lines {
                let dst = (fb.vaddr as usize) + (top_y + y) * pitch + margin_bytes;
                let src = (fb.vaddr as usize) + (top_y + y + CELL_H as usize) * pitch + margin_bytes;
                // SAFETY: Non-overlapping rows inside mapped framebuffer region.
                unsafe {
                    core::ptr::copy(src as *const u8, dst as *mut u8, row_bytes);
                }
            }
            self.fill_rect_bg(
                MARGIN_X,
                MARGIN_Y + (self.rows - 1) * CELL_H,
                self.cols * CELL_W,
                CELL_H,
            );
        }
        self.row = self.rows - 1;
    }

    fn newline(&mut self) {
        if self.line_len > 0 {
            let line = &self.line_buf[..self.line_len];
            if line == b"[ok] tsundoku" || line == b"> tsundoku" || line == b"tsundoku" {
                sys_debug_log("M2_FB_RENDERED:tsundoku");
            }
            self.line_len = 0;
        }
        self.col = 0;
        self.pending_wrap = false;
        self.row += 1;
        if self.row >= self.rows {
            self.scroll_up();
        }
    }

    #[inline]
    fn effective_colors(&self) -> (u32, u32) {
        if self.reverse {
            (self.bg, self.fg)
        } else {
            (self.fg, self.bg)
        }
    }

    fn erase_to_eol(&self) {
        let px_x = MARGIN_X + self.col * CELL_W;
        let px_y = MARGIN_Y + self.row * CELL_H;
        let w = self.cols.saturating_sub(self.col) * CELL_W;
        self.fill_rect_bg(px_x, px_y, w, CELL_H);
    }

    fn erase_entire_line(&self) {
        let px_y = MARGIN_Y + self.row * CELL_H;
        self.fill_rect_bg(MARGIN_X, px_y, self.cols * CELL_W, CELL_H);
    }

    fn apply_sgr(&mut self) {
        let count = if self.csi_count == 0 { 1 } else { self.csi_count };
        for i in 0..count {
            let p = if self.csi_count == 0 {
                0
            } else {
                self.csi_params[i]
            };
            match p {
                0 => {
                    self.fg = FG_COLOR;
                    self.bg = BG_COLOR;
                    self.bold = false;
                    self.reverse = false;
                }
                1 => self.bold = true,
                22 => self.bold = false,
                7 => self.reverse = true,
                27 => self.reverse = false,
                30..=37 => {
                    let idx = (p - 30) as usize + if self.bold { 8 } else { 0 };
                    self.fg = ANSI_PALETTE[idx];
                }
                39 => self.fg = FG_COLOR,
                40..=47 => self.bg = ANSI_PALETTE[(p - 40) as usize],
                49 => self.bg = BG_COLOR,
                90..=97 => self.fg = ANSI_PALETTE[8 + (p - 90) as usize],
                100..=107 => self.bg = ANSI_PALETTE[8 + (p - 100) as usize],
                _ => {}
            }
        }
    }

    fn dispatch_csi(&mut self, final_byte: u8) {
        if self.csi_has_digit && self.csi_count < self.csi_params.len() {
            self.csi_params[self.csi_count] = self.csi_cur;
            self.csi_count += 1;
        }
        let p0 = if self.csi_count > 0 {
            self.csi_params[0]
        } else {
            0
        };
        let p1 = if self.csi_count > 1 {
            self.csi_params[1]
        } else {
            0
        };

        match final_byte {
            b'm' => self.apply_sgr(),
            b'H' | b'f' => {
                let r = if p0 == 0 { 0 } else { u32::from(p0 - 1) };
                let c = if p1 == 0 { 0 } else { u32::from(p1 - 1) };
                self.row = r.min(self.rows.saturating_sub(1));
                self.col = c.min(self.cols.saturating_sub(1));
                self.pending_wrap = false;
            }
            b'A' => {
                let n = u32::from(p0.max(1));
                self.row = self.row.saturating_sub(n);
                self.pending_wrap = false;
            }
            b'B' => {
                let n = u32::from(p0.max(1));
                self.row = (self.row + n).min(self.rows.saturating_sub(1));
                self.pending_wrap = false;
            }
            b'C' => {
                let n = u32::from(p0.max(1));
                self.col = (self.col + n).min(self.cols.saturating_sub(1));
                self.pending_wrap = false;
            }
            b'D' => {
                let n = u32::from(p0.max(1));
                self.col = self.col.saturating_sub(n);
                self.pending_wrap = false;
            }
            b'G' => {
                let c = if p0 == 0 { 0 } else { u32::from(p0 - 1) };
                self.col = c.min(self.cols.saturating_sub(1));
                self.pending_wrap = false;
            }
            b'J' => match p0 {
                2 => self.clear(),
                0 => {
                    self.erase_to_eol();
                    for r in (self.row + 1)..self.rows {
                        for c in 0..self.cols {
                            self.draw_glyph(c, r, b' ', self.fg, BG_COLOR);
                        }
                    }
                }
                _ => {}
            },
            b'K' => match p0 {
                0 => self.erase_to_eol(),
                2 => self.erase_entire_line(),
                _ => {}
            },
            b'h' if self.csi_private && p0 == 25 => {
                self.cursor_enabled = true;
            }
            b'l' if self.csi_private && p0 == 25 => {
                self.cursor_enabled = false;
            }
            _ => {}
        }
    }

    fn write_bytes_raw(&mut self, data: &[u8]) {
        for &b in data {
            match self.ansi_state {
                AnsiState::Esc => {
                    if b == b'[' {
                        self.ansi_state = AnsiState::Csi;
                        self.csi_params = [0; 4];
                        self.csi_count = 0;
                        self.csi_cur = 0;
                        self.csi_has_digit = false;
                        self.csi_private = false;
                    } else {
                        self.ansi_state = AnsiState::Normal;
                    }
                }
                AnsiState::Csi => match b {
                    b'0'..=b'9' => {
                        self.csi_cur = self
                            .csi_cur
                            .saturating_mul(10)
                            .saturating_add(u16::from(b - b'0'));
                        self.csi_has_digit = true;
                    }
                    b';' => {
                        if self.csi_count < self.csi_params.len() {
                            self.csi_params[self.csi_count] = self.csi_cur;
                            self.csi_count += 1;
                        }
                        self.csi_cur = 0;
                        self.csi_has_digit = false;
                    }
                    b'?' => self.csi_private = true,
                    0x40..=0x7E => {
                        self.dispatch_csi(b);
                        self.ansi_state = AnsiState::Normal;
                    }
                    _ => self.ansi_state = AnsiState::Normal,
                },
                AnsiState::Normal => match b {
                    0x1B => self.ansi_state = AnsiState::Esc,
                    b'\r' => {
                        self.col = 0;
                        self.pending_wrap = false;
                    }
                    b'\n' => self.newline(),
                    b'\t' => {
                        self.pending_wrap = false;
                        let next = ((self.col / 4) + 1) * 4;
                        let target = next.min(self.cols.saturating_sub(1));
                        let (fg, bg) = self.effective_colors();
                        while self.col < target {
                            self.draw_glyph(self.col, self.row, b' ', fg, bg);
                            self.col += 1;
                        }
                    }
                    b'\x08' => {
                        self.pending_wrap = false;
                        if self.col > 0 {
                            self.col -= 1;
                            self.draw_glyph(self.col, self.row, b' ', self.fg, BG_COLOR);
                        }
                        if self.line_len > 0 {
                            self.line_len -= 1;
                        }
                    }
                    0x20..=0x7E => {
                        if self.pending_wrap {
                            self.pending_wrap = false;
                            self.newline();
                        }
                        if self.line_len < self.line_buf.len() {
                            self.line_buf[self.line_len] = b;
                            self.line_len += 1;
                        }
                        let (fg, bg) = self.effective_colors();
                        self.draw_glyph(self.col, self.row, b, fg, bg);
                        if self.col + 1 >= self.cols {
                            self.pending_wrap = true;
                        } else {
                            self.col += 1;
                        }
                    }
                    _ => {}
                },
            }
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(cp_ptr: *const ControlPage) -> ! {
    let client = unsafe { ControlPageClient::from_raw(cp_ptr) }.expect("valid ControlPage");
    let mut text_in = client.wait_open_reader(0);
    let mut banner_in = client.open_reader(1);
    let mut banner_return_out = client.open_writer(2);
    let mut uam_in = client.open_reader(3);

    let mut console = FbConsole::new(client.framebuffer());
    sys_debug_log("fb-console ready");

    let wait_mask = WaitMask::bit(0)
        .unwrap()
        .union(WaitMask::bit(1).unwrap())
        .union(WaitMask::bit(3).unwrap());

    const CURSOR_BLINK_NS: u64 = 500_000_000;
    let node_loop = NodeLoop::new(64);
    let mut blink_on = true;

    loop {
        if text_in.available() > 0 {
            console.draw_cursor(false);
            while let Ok(slot) = text_in.try_pop() {
                if let Some(chunk) = ConsoleTextChunk::from_msg_slot(&slot) {
                    if (chunk.flags & ConsoleTextChunk::FLAG_CLEAR) != 0 {
                        console.clear();
                    }
                    console.write_bytes_raw(chunk.as_bytes());
                }
            }
            blink_on = true;
            console.draw_cursor(console.cursor_enabled);
        }

        // Zero-Copy 64 KiB banner receive + blit + ping-pong ownership return to `router-demo`.
        if banner_in.is_none() {
            banner_in = client.open_reader(1);
        }
        if banner_return_out.is_none() {
            banner_return_out = client.open_writer(2);
        }
        if let Some(bin) = banner_in.as_mut() {
            while let Ok((span, desc)) = recv_pages(bin) {
                let meta = BannerFrameMeta::from_bytes(&desc.inline_meta);
                let ok = unsafe {
                    let bytes = span.as_slice();
                    let actual = fnv1a_32(bytes);
                    if actual == meta.checksum && meta.width == 256 && meta.height == 64 {
                        let pixels = core::slice::from_raw_parts(
                            bytes.as_ptr() as *const u32,
                            (meta.width * meta.height) as usize,
                        );
                        console.blit_banner_top_right(pixels, meta.width, meta.height);
                        true
                    } else {
                        false
                    }
                };

                if ok {
                    sys_debug_log("M3_ZC_TRANSFER_OK");
                }

                if let Some(ret_out) = banner_return_out.as_mut() {
                    let _ = send_pages(
                        &client,
                        ret_out,
                        2,
                        schema::FRAMEBUFFER_V1,
                        span,
                        0,
                        PagePerms::READ | PagePerms::WRITE,
                        &meta.to_bytes(),
                    );
                }
            }
        }

        // M3 Use-After-Move receiver integrity check (16 pages from `uam-probe`).
        // Slot 3 may be dynamically bound by `Shisho` after initial boot wiring.
        if uam_in.is_none() {
            uam_in = client.open_reader(3);
        }
        if let Some(uin) = uam_in.as_mut() {
            while let Ok((span, desc)) = recv_pages(uin) {
                let meta = BannerFrameMeta::from_bytes(&desc.inline_meta);
                let intact = unsafe {
                    let bytes = span.as_slice();
                    let mut tags_ok = span.page_count == 16 && fnv1a_32(bytes) == meta.checksum;
                    for page in 0..16usize {
                        let base = page * 4096;
                        let mut tag_bytes = [0u8; 8];
                        tag_bytes.copy_from_slice(&bytes[base..base + 8]);
                        let expected = UAM_MAGIC_TAG ^ (page as u64);
                        if u64::from_le_bytes(tag_bytes) != expected {
                            tags_ok = false;
                            break;
                        }
                    }
                    tags_ok
                };

                if intact {
                    sys_debug_log("M3_UAM_RECEIVER_INTACT");
                }
            }
        }

        let wait_res = node_loop.wait_or_poll(&client, wait_mask, CURSOR_BLINK_NS, || {
            text_in.available() > 0
                || banner_in.as_ref().is_some_and(|r| r.available() > 0)
                || uam_in.as_ref().is_some_and(|r| r.available() > 0)
        });
        if wait_res == Err(tsundoku_node::AbiError::TimedOut) && text_in.available() == 0 {
            if console.cursor_enabled {
                blink_on = !blink_on;
                console.draw_cursor(blink_on);
            } else {
                console.draw_cursor(false);
            }
        }
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("fb-console panic");
    loop {
        core::hint::spin_loop();
    }
}
