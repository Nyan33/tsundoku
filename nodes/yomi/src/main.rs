#![no_std]
#![no_main]

//! Ring 3 **Yomi (読み)** interactive graph shell node (`nodes/yomi`).
//!
//! Port layout:
//! - Slot 0 (in):  `schema::KEY_EVENT_V1` from `kbd-ps2` (optional in headless script mode)
//! - Slot 1 (out): `schema::CONSOLE_TEXT_V1` to `fb-console` (ANSI/VT colors & cursor control)
//! - Slot 2 (out): `schema::FS_RPC_V1` requests to `bunko-fs`
//! - Slot 3 (in):  `schema::FS_RPC_V1` replies from `bunko-fs`
//! - Slot 4 (out): `schema::SHISHO_SHELL_V1` live Patchbay commands to `Shisho`
//! - Slot 5 (in):  `schema::SHISHO_SHELL_V1` replies from `Shisho`

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::panic::PanicInfo;

use linked_list_allocator::LockedHeap;
use tsundoku_fude::{FudeEditor, FudeEvent, FudeStorage};
use tsundoku_nmtui::{NmtuiApp, NmtuiBackend, NmtuiEvent};
use tsundoku_node::{
    AbiError, ConsoleTextChunk, ControlPage, ControlPageClient, FsRpcOp, FsRpcPageMeta, FsRpcReply,
    FsRpcRequest, KeyEventPayload, KeyModifiers, MsgFlags, MsgSlot, NodeLoop, OwnedPagePool,
    OwnedPageSpan, PAGE_SIZE, PagePerms, RingReader, RingWriter, SyncFlags, WaitMask, schema,
    send_pages, sys_debug_log,
};
use tsundoku_tui::decode_key_event;
use tsundoku_yomi::{EditAction, LineEditor, YomiHost, YomiShell};

const USER_HEAP_SIZE: usize = 256 * 1024;
static mut USER_HEAP: [u8; USER_HEAP_SIZE] = [0u8; USER_HEAP_SIZE];

#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

struct RingYomiHost {
    client: ControlPageClient,
    key_in: Option<RingReader>,
    text_out: Option<RingWriter>,
    fs_out: RingWriter,
    fs_in: RingReader,
    shisho_out: Option<RingWriter>,
    shisho_in: Option<RingReader>,
    net_out: Option<RingWriter>,
    net_in: Option<RingReader>,
    io_span: Option<OwnedPageSpan>,
    next_req_id: u32,
}

impl FudeStorage for RingYomiHost {
    fn save_file(&mut self, path: &str, data: &[u8]) -> Result<(), i32> {
        self.fs_write_file(path, data, false)?;
        let _ = self.fs_sync();
        Ok(())
    }
}

impl NmtuiBackend for RingYomiHost {
    fn load_net_config(&mut self) -> Option<String> {
        self.fs_read_file("/.net.conf")
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    fn save_net_config(&mut self, content: &str) -> Result<(), i32> {
        self.fs_write_file("/.net.conf", content.as_bytes(), false)?;
        let _ = self.fs_sync();
        Ok(())
    }

    fn net_rpc(&mut self, cmd: &str) -> Result<String, i32> {
        self.net_command(cmd)
    }
}

impl RingYomiHost {
    fn alloc_req_id(&mut self) -> u32 {
        let id = self.next_req_id;
        self.next_req_id = self.next_req_id.wrapping_add(1).max(1);
        id
    }

    fn push_blocking(
        client: &ControlPageClient,
        out: &mut RingWriter,
        out_slot: u8,
        slot: MsgSlot,
    ) {
        loop {
            match out.try_push(slot) {
                Ok(()) => {
                    client.mark_notify(out_slot);
                    let _ = client.flush_notifications();
                    return;
                }
                Err(AbiError::BufferFull | AbiError::PortPaused) => {
                    let _ = client.sync(WaitMask::EMPTY, SyncFlags::empty(), 2_000_000);
                }
                Err(_) => return,
            }
        }
    }

    fn fs_rpc(&mut self, req: FsRpcRequest) -> Result<FsRpcReply, i32> {
        let seq = self.fs_out.next_seq();
        let slot = req.to_msg_slot(seq).map_err(|_| -1)?;
        Self::push_blocking(&self.client, &mut self.fs_out, 2, slot);

        let wait = WaitMask::bit(3).unwrap();
        loop {
            if let Ok(rslot) = self.fs_in.try_pop()
                && let Some(rep) = FsRpcReply::from_msg_slot(&rslot)
            {
                return if rep.status == 0 {
                    Ok(rep)
                } else {
                    Err(rep.status)
                };
            }
            let _ = self.client.sync(wait, SyncFlags::WAIT_ANY, 20_000_000);
        }
    }

    fn fs_page_xfer(&mut self, meta: FsRpcPageMeta) -> Result<(FsRpcPageMeta, usize), i32> {
        let span = self.io_span.take().ok_or(-11)?;
        send_pages(
            &self.client,
            &mut self.fs_out,
            2,
            schema::FS_RPC_V1,
            span,
            0,
            PagePerms::READ | PagePerms::WRITE,
            &meta.to_bytes(),
        )
        .map_err(|_| -1)?;

        let wait = WaitMask::bit(3).unwrap();
        loop {
            if let Ok(rslot) = self.fs_in.try_pop()
                && let Some(desc) = rslot.as_page_transfer()
            {
                let rmeta = FsRpcPageMeta::from_bytes(&desc.inline_meta);
                self.io_span = Some(OwnedPageSpan {
                    vaddr: desc.dst_hint_vaddr,
                    page_count: desc.page_count,
                });
                return if rmeta.status == 0 {
                    Ok((rmeta, rmeta.byte_len as usize))
                } else {
                    Err(i32::from(rmeta.status))
                };
            }
            let _ = self.client.sync(wait, SyncFlags::WAIT_ANY, 20_000_000);
        }
    }

    fn mount_subtree(&mut self, path: &str) -> Result<(), i32> {
        let req_id = self.alloc_req_id();
        let req = FsRpcRequest::new_path(req_id, FsRpcOp::MountSubtree, 0, 0, 0, path)
            .map_err(|_| -1)?;
        self.fs_rpc(req).map(|_| ())
    }

    /// Executes a path-bearing BunkoFS RPC, automatically falling back from inline (<=28B)
    /// to Zero-Copy `PAGE_TRANSFER` for longer paths (e.g. cross-directory `rename` / Trash).
    fn fs_path_op(&mut self, op: FsRpcOp, flags: u8, path: &str) -> Result<(u64, u64, u64), i32> {
        let req_id = self.alloc_req_id();
        if path.len() <= 28 {
            let req = FsRpcRequest::new_path(req_id, op, flags, 0, 0, path).map_err(|_| -1)?;
            let rep = self.fs_rpc(req)?;
            return Ok((rep.inode_id, rep.size, rep.mode_flags));
        }
        let span = self.io_span.as_mut().ok_or(-11)?;
        let cap = (span.page_count as usize) * PAGE_SIZE;
        if path.len() > cap {
            return Err(-1);
        }
        unsafe {
            span.as_mut_slice()[..path.len()].copy_from_slice(path.as_bytes());
        }
        let meta = FsRpcPageMeta {
            req_id,
            op: op as u16,
            status: i16::from(flags),
            inode_id: 0,
            byte_len: path.len() as u32,
        };
        let (rmeta, nbytes) = self.fs_page_xfer(meta)?;
        let mode_flags = if op == FsRpcOp::Stat {
            let span = self.io_span.as_ref().ok_or(-11)?;
            let mut b8 = [0u8; 8];
            b8.copy_from_slice(unsafe { &span.as_slice()[0..8] });
            u64::from_le_bytes(b8)
        } else {
            0
        };
        Ok((u64::from(rmeta.inode_id), nbytes as u64, mode_flags))
    }
}

impl YomiHost for RingYomiHost {
    fn fs_stat(&mut self, path: &str) -> Result<(u64, u64, bool), i32> {
        let (inode_id, size, mode_flags) = self.fs_path_op(FsRpcOp::Stat, 0, path)?;
        Ok((inode_id, size, (mode_flags & 0xF) == 2))
    }

    fn fs_read_file(&mut self, path: &str) -> Result<Vec<u8>, i32> {
        let (inode_id, size, _) = self.fs_path_op(FsRpcOp::Open, 0, path)?;
        if size == 0 {
            return Ok(Vec::new());
        }
        let max_len = self
            .io_span
            .as_ref()
            .map_or(0, |s| (s.page_count as usize) * PAGE_SIZE);
        let to_read = (size as usize).min(max_len);

        let meta = FsRpcPageMeta {
            req_id: self.alloc_req_id(),
            op: FsRpcOp::Read as u16,
            status: 0,
            inode_id: inode_id as u32,
            byte_len: to_read as u32,
        };
        let (_, nread) = self.fs_page_xfer(meta)?;
        let span = self.io_span.as_ref().ok_or(-11)?;
        let bytes = unsafe { &span.as_slice()[..nread] };
        Ok(bytes.to_vec())
    }

    fn fs_write_file(&mut self, path: &str, data: &[u8], append: bool) -> Result<(), i32> {
        let flags = if append {
            FsRpcRequest::FLAG_CREATE
        } else {
            FsRpcRequest::FLAG_CREATE | FsRpcRequest::FLAG_TRUNCATE
        };
        let (inode_id, _, _) = self.fs_path_op(FsRpcOp::Open, flags, path)?;

        if data.is_empty() {
            return Ok(());
        }

        let span = self.io_span.as_mut().ok_or(-11)?;
        let cap = (span.page_count as usize) * PAGE_SIZE;
        let take = data.len().min(cap);
        unsafe {
            span.as_mut_slice()[..take].copy_from_slice(&data[..take]);
        }

        let meta = FsRpcPageMeta {
            req_id: self.alloc_req_id(),
            op: FsRpcOp::Write as u16,
            status: if append {
                FsRpcPageMeta::REQ_FLAG_APPEND
            } else {
                0
            },
            inode_id: inode_id as u32,
            byte_len: take as u32,
        };
        self.fs_page_xfer(meta)?;
        Ok(())
    }

    fn fs_readdir(&mut self, path: &str) -> Result<Vec<(String, bool, u64)>, i32> {
        let (inode_id, _, is_dir) = self.fs_stat(path)?;
        if !is_dir {
            return Err(-106);
        }
        let meta = FsRpcPageMeta {
            req_id: self.alloc_req_id(),
            op: FsRpcOp::ReadDir as u16,
            status: 0,
            inode_id: inode_id as u32,
            byte_len: PAGE_SIZE as u32,
        };
        let (_, nbytes) = self.fs_page_xfer(meta)?;
        let span = self.io_span.as_ref().ok_or(-11)?;
        let text = core::str::from_utf8(unsafe { &span.as_slice()[..nbytes] }).unwrap_or("");
        let mut entries = Vec::new();
        for line in text.lines() {
            let mut parts = line.split('\t');
            let Some(kind) = parts.next() else {
                continue;
            };
            let Some(size_s) = parts.next() else {
                continue;
            };
            let Some(name) = parts.next() else {
                continue;
            };
            let size = size_s.parse::<u64>().unwrap_or(0);
            entries.push((name.to_string(), kind == "d", size));
        }
        Ok(entries)
    }

    fn fs_mkdir(&mut self, path: &str) -> Result<(), i32> {
        self.fs_path_op(FsRpcOp::Mkdir, 0, path).map(|_| ())
    }

    fn fs_unlink(&mut self, path: &str) -> Result<(), i32> {
        self.fs_path_op(FsRpcOp::Unlink, 0, path).map(|_| ())
    }

    fn fs_rename(&mut self, old_path: &str, new_path: &str) -> Result<(), i32> {
        let combined = format!("{old_path}:{new_path}");
        self.fs_path_op(FsRpcOp::Rename, 0, &combined).map(|_| ())
    }

    fn fs_sync(&mut self) -> Result<(), i32> {
        let req_id = self.alloc_req_id();
        let req =
            FsRpcRequest::new_path(req_id, FsRpcOp::Sync, 0, 0, 0, "").map_err(|_| -1)?;
        self.fs_rpc(req).map(|_| ())
    }

    fn fs_statfs(&mut self) -> Result<(u64, u64, u64, u32, u32, u32), i32> {
        let req_id = self.alloc_req_id();
        let req =
            FsRpcRequest::new_path(req_id, FsRpcOp::StatFs, 0, 0, 0, "").map_err(|_| -1)?;
        let rep = self.fs_rpc(req)?;
        let mut b4 = [0u8; 4];
        b4.copy_from_slice(&rep.extra[0..4]);
        let inode_count = u32::from_le_bytes(b4);
        b4.copy_from_slice(&rep.extra[4..8]);
        let used_inodes = u32::from_le_bytes(b4);
        b4.copy_from_slice(&rep.extra[8..12]);
        let block_size = u32::from_le_bytes(b4);
        Ok((
            rep.inode_id,
            rep.size,
            rep.mode_flags,
            inode_count,
            used_inodes,
            block_size,
        ))
    }

    fn shisho_command(&mut self, cmd: &str) -> Result<String, i32> {
        if self.shisho_out.is_none() {
            self.shisho_out = self.client.open_writer(4);
        }
        if self.shisho_in.is_none() {
            self.shisho_in = self.client.open_reader(5);
        }
        let (Some(out), Some(in_r)) = (self.shisho_out.as_mut(), self.shisho_in.as_mut()) else {
            return Err(-6);
        };

        let bytes = cmd.as_bytes();
        let mut off = 0usize;
        while off < bytes.len() || off == 0 {
            let end = (off + 48).min(bytes.len());
            let mut slot = MsgSlot::inline(schema::SHISHO_SHELL_V1, out.next_seq(), &bytes[off..end])
                .map_err(|_| -1)?;
            if end == bytes.len() {
                slot.flags |= MsgFlags::END_OF_STREAM;
            }
            Self::push_blocking(&self.client, out, 4, slot);
            off = end;
            if bytes.is_empty() {
                break;
            }
        }

        let wait = WaitMask::bit(5).unwrap();
        let mut response = Vec::new();
        loop {
            match in_r.try_pop() {
                Ok(rslot) => {
                    let take = (rslot.len as usize).min(48);
                    response.extend_from_slice(&rslot.payload[..take]);
                    if rslot.flags.contains(MsgFlags::END_OF_STREAM) {
                        break;
                    }
                }
                Err(AbiError::WouldBlock) => {
                    let _ = self.client.sync(wait, SyncFlags::WAIT_ANY, 20_000_000);
                }
                Err(_) => return Err(-6),
            }
        }
        Ok(String::from_utf8_lossy(&response).into_owned())
    }

    fn net_command(&mut self, cmd: &str) -> Result<String, i32> {
        self.net_command_streaming(cmd, false)
    }

    fn net_command_streaming(
        &mut self,
        cmd: &str,
        stream_to_stdout: bool,
    ) -> Result<String, i32> {
        if self.net_out.is_none() {
            self.net_out = self.client.open_writer(6);
        }
        if self.net_in.is_none() {
            self.net_in = self.client.open_reader(7);
        }
        let (Some(out), Some(in_r)) = (self.net_out.as_mut(), self.net_in.as_mut()) else {
            return Err(-6);
        };

        let bytes = cmd.as_bytes();
        let mut off = 0usize;
        while off < bytes.len() || off == 0 {
            let end = (off + 48).min(bytes.len());
            let mut slot = MsgSlot::inline(schema::NET_RPC_V1, out.next_seq(), &bytes[off..end])
                .map_err(|_| -1)?;
            if end == bytes.len() {
                slot.flags |= MsgFlags::END_OF_STREAM;
            }
            Self::push_blocking(&self.client, out, 6, slot);
            off = end;
            if bytes.is_empty() {
                break;
            }
        }

        let wait = WaitMask::bit(7).unwrap();
        let mut response = Vec::new();
        loop {
            match in_r.try_pop() {
                Ok(rslot) => {
                    let take = (rslot.len as usize).min(48);
                    let chunk = &rslot.payload[..take];
                    if stream_to_stdout {
                        if let Ok(s) = core::str::from_utf8(chunk) {
                            if let Some(t_out) = self.text_out.as_mut() {
                                let mut co = 0usize;
                                let cb = s.as_bytes();
                                while co < cb.len() {
                                    let ce = (co + tsundoku_node::abi::MAX_CONSOLE_TEXT_BYTES)
                                        .min(cb.len());
                                    if let Ok(tc) = ConsoleTextChunk::from_bytes_slice(
                                        &cb[co..ce],
                                        ConsoleTextChunk::FLAG_FLUSH,
                                    ) {
                                        let seq = t_out.next_seq();
                                        if let Ok(tslot) = tc.to_msg_slot(seq) {
                                            Self::push_blocking(&self.client, t_out, 1, tslot);
                                        }
                                    }
                                    co = ce;
                                }
                            }
                        }
                    } else {
                        response.extend_from_slice(chunk);
                    }
                    if rslot.flags.contains(MsgFlags::END_OF_STREAM) {
                        break;
                    }
                }
                Err(AbiError::WouldBlock) => {
                    let _ = self.client.sync(wait, SyncFlags::WAIT_ANY, 20_000_000);
                }
                Err(_) => return Err(-6),
            }
        }
        Ok(String::from_utf8_lossy(&response).into_owned())
    }

    fn open_nmtui(&mut self) -> Result<(), i32> {
        if self.key_in.is_none() {
            return Err(-6);
        }
        let (cols, rows) = self
            .shisho_command("termsize")
            .ok()
            .and_then(|s| {
                let mut it = s.split_whitespace();
                let c = it.next()?.parse::<usize>().ok()?;
                let r = it.next()?.parse::<usize>().ok()?;
                Some((c.max(60), r.max(20)))
            })
            .unwrap_or((156, 48));

        self.write_stdout("\x1b[?25l");
        let mut app = NmtuiApp::new(cols, rows, self);
        let first = app.render();
        self.write_stdout(&first);

        let key_wait = WaitMask::bit(0).unwrap();
        let node_loop = NodeLoop::new(64);
        loop {
            let mut exited = false;
            loop {
                let maybe_slot = match self.key_in.as_mut() {
                    Some(k) => k.try_pop().ok(),
                    None => None,
                };
                let Some(slot) = maybe_slot else {
                    break;
                };
                let Some(ev) = KeyEventPayload::from_msg_slot(&slot) else {
                    continue;
                };
                let Some(key) = decode_key_event(&ev) else {
                    continue;
                };
                let res = app.handle_key(key, self);
                let diff = app.render();
                self.write_stdout(&diff);
                if res == NmtuiEvent::Exit {
                    exited = true;
                    break;
                }
            }
            if exited {
                break;
            }
            let has_key = self.key_in.as_ref().is_some_and(|k| k.available() > 0);
            let _ = node_loop.wait_or_poll(&self.client, key_wait, u64::MAX, || has_key);
        }

        self.write_stdout("\x1b[0m\x1b[2J\x1b[H\x1b[?25h");
        Ok(())
    }

    fn open_editor(&mut self, path: &str) -> Result<(), i32> {
        if self.key_in.is_none() {
            return Err(-6);
        }
        let initial = self
            .fs_read_file(path)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();

        // Query real framebuffer console dimensions (`cols rows`) from Shisho so Fude fills 100% of screen.
        let (cols, rows) = self
            .shisho_command("termsize")
            .ok()
            .and_then(|s| {
                let mut it = s.split_whitespace();
                let c = it.next()?.parse::<usize>().ok()?;
                let r = it.next()?.parse::<usize>().ok()?;
                Some((c.max(40), r.max(12)))
            })
            .unwrap_or((156, 48));

        // Keep hardware blinking cursor visible so Fude's active line/column cursor is always clear!
        self.write_stdout("\x1b[?25h");
        let mut editor = FudeEditor::new(path, &initial, cols, rows);
        let first_frame = editor.render();
        self.write_stdout(&first_frame);

        let key_wait = WaitMask::bit(0).unwrap();
        let node_loop = NodeLoop::new(64);
        loop {
            let mut exited = false;
            loop {
                let maybe_slot = match self.key_in.as_mut() {
                    Some(k) => k.try_pop().ok(),
                    None => None,
                };
                let Some(slot) = maybe_slot else {
                    break;
                };
                let Some(ev) = KeyEventPayload::from_msg_slot(&slot) else {
                    continue;
                };
                let Some(key) = decode_key_event(&ev) else {
                    continue;
                };
                let res = editor.handle_key(key, self);
                let diff = editor.render();
                self.write_stdout(&diff);
                if res == FudeEvent::Exit {
                    exited = true;
                    break;
                }
            }
            if exited {
                break;
            }
            let has_key = self.key_in.as_ref().is_some_and(|k| k.available() > 0);
            let _ = node_loop.wait_or_poll(&self.client, key_wait, u64::MAX, || has_key);
        }

        // Restore clean shell screen and blinking hardware cursor after exiting Fude.
        self.write_stdout("\x1b[0m\x1b[2J\x1b[H\x1b[?25h");
        Ok(())
    }

    fn write_stdout(&mut self, text: &str) {
        if self.text_out.is_none() {
            self.text_out = self.client.open_writer(1);
        }
        let Some(out) = self.text_out.as_mut() else {
            return;
        };
        let bytes = text.as_bytes();
        let mut offset = 0usize;
        while offset < bytes.len() {
            let end = (offset + tsundoku_node::abi::MAX_CONSOLE_TEXT_BYTES).min(bytes.len());
            if let Ok(chunk) =
                ConsoleTextChunk::from_bytes_slice(&bytes[offset..end], ConsoleTextChunk::FLAG_FLUSH)
            {
                let seq = out.next_seq();
                if let Ok(slot) = chunk.to_msg_slot(seq) {
                    Self::push_blocking(&self.client, out, 1, slot);
                }
            }
            offset = end;
        }
    }
}

fn redraw_line(host: &mut RingYomiHost, shell: &YomiShell, editor: &LineEditor) {
    let prompt = shell.prompt();
    let text = editor.text();
    let tail_back = text.len().saturating_sub(editor.cursor);
    // Overwrite in place first, then erase only trailing stale chars (`\x1b[K`) — zero flicker!
    let mut seq = format!("\r{prompt}{text}\x1b[K");
    if tail_back > 0 {
        seq.push_str(&format!("\x1b[{tail_back}D"));
    }
    host.write_stdout(&seq);
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(cp_ptr: *const ControlPage) -> ! {
    // Initialize Ring 3 heap allocator backed by static 256 KiB BSS region.
    unsafe {
        let heap_ptr = (&raw mut USER_HEAP) as *mut u8;
        ALLOCATOR.lock().init(heap_ptr, USER_HEAP_SIZE);
    }

    let client = unsafe { ControlPageClient::from_raw(cp_ptr) }.expect("valid ControlPage");
    let fs_out = client.wait_open_writer(2);
    let fs_in = client.wait_open_reader(3);
    let text_out = client.open_writer(1);
    let shisho_out = client.open_writer(4);
    let shisho_in = client.open_reader(5);
    let net_out = client.open_writer(6);
    let net_in = client.open_reader(7);

    let mut pool = OwnedPagePool::from_control_page(&client).expect("yomi owned page arena");
    let io_span = pool.take_span(8).expect("8-page (32 KiB) BunkoFS transfer buffer");

    let mut host = RingYomiHost {
        client,
        key_in: None,
        text_out,
        fs_out,
        fs_in,
        shisho_out,
        shisho_in,
        net_out,
        net_in,
        io_span: Some(io_span),
        next_req_id: 1,
    };

    if host.client.is_self_test_mode() {
        host.mount_subtree("/home/user")
            .expect("Yomi MountSubtree(/home/user)");
    } else {
        host.mount_subtree("/home")
            .expect("Yomi MountSubtree(/home)");
    }

    let mut shell = YomiShell::new();
    shell.load_history(&mut host);

    // Automated M6 QEMU self-test mode: run `test.yomi` + Patchbay + M7.8 + fastfetch + multi-user auth checks.
    if host.client.is_self_test_mode() {
        let (st, out) = shell.eval_line_captured(&mut host, "run /test.yomi; echo STATUS:$?");
        let dbg = format!("yomi script st={st} out={}", out.trim());
        sys_debug_log(&dbg);
        if st == 0 && out.contains("hello tsundoku") {
            sys_debug_log("M6_YOMI_SCRIPT_OK");
        }
        // Double-check `cat /demo/hello.txt | grep tsundoku` directly as well!
        let (st2, out2) =
            shell.eval_line_captured(&mut host, "cat /demo/hello.txt | grep tsundoku");
        if st2 == 0 && out2.trim() == "hello tsundoku" {
            let (st_n, out_n) = shell.eval_line_captured(&mut host, "nodes");
            let (st_w, out_w) = shell.eval_line_captured(&mut host, "wire yomi:6 -> fb-console:4");
            let (st_t, out_t) = shell.eval_line_captured(&mut host, "tap kbd-ps2 router-demo");
            let (st_f, out_f) = shell.eval_line_captured(&mut host, "free");
            let (st_d, out_d) = shell.eval_line_captured(&mut host, "df");
            let (st_p, out_p) = shell.eval_line_captured(&mut host, "lspci");
            let (st_top, out_top) = shell.eval_line_captured(&mut host, "top");
            let (st_q, out_q) = shell.eval_line_captured(&mut host, "qos bunko-fs interactive");
            let (st_dt, out_dt) = shell.eval_line_captured(&mut host, "date");
            let (st_dm, out_dm) = shell.eval_line_captured(&mut host, "dmesg");
            // Live real-hardware fastfetch (sends hwinfo + termsize to Shisho)
            let (st_ff, out_ff) = shell.eval_line_captured(&mut host, "fastfetch");
            // M7.8 live BunkoFS v2 checks: tree/find/du + safe Trash/restore
            let (st_tr, out_tr) = shell.eval_line_captured(&mut host, "tree /");
            let (st_fn, out_fn) = shell.eval_line_captured(&mut host, "find guide /");
            let (st_du, out_du) = shell.eval_line_captured(&mut host, "du /");
            let _ = shell.eval_line_captured(&mut host, "echo keep > /demo/trash_test.txt");
            let (st_rm, _) = shell.eval_line_captured(&mut host, "rm /demo/trash_test.txt");
            let (st_tl, out_tl) = shell.eval_line_captured(&mut host, "trash");
            let (st_rs, _) = shell.eval_line_captured(
                &mut host,
                "restore trash_test.txt /demo/trash_test.txt",
            );
            let (st_ct, out_ct) =
                shell.eval_line_captured(&mut host, "cat /demo/trash_test.txt");
            let _ = shell.eval_line_captured(&mut host, "rm -f /demo/trash_test.txt");
            // Live multi-user SHA-256 auth + role enforcement check (`useradd` sends 1 `rand` to Shisho)
            let (st_ua, _) =
                shell.eval_line_captured(&mut host, "useradd alice secret standard");
            let (st_su, _) = shell.eval_line_captured(&mut host, "su alice secret");
            let (st_dn, out_dn) = shell.eval_line_captured(&mut host, "kill fb-console");
            let (st_sb, _) = shell.eval_line_captured(&mut host, "su user tsundoku");
            let (st_ud, _) = shell.eval_line_captured(&mut host, "userdel alice");
            let _ = shell.eval_line_captured(&mut host, "rm -rf /alice");
            let (st_rn, out_rn) = shell.eval_line_captured(&mut host, "rand");
            if st_n == 0
                && out_n.contains("bunko-fs")
                && st_w == 0
                && out_w.contains("OK")
                && st_t == 0
                && out_t.contains("OK")
                && st_f == 0
                && out_f.contains("MiB")
                && st_d == 0
                && out_d.contains("bunko-v1")
                && st_p == 0
                && out_p.contains("VirtIO-Blk")
                && st_top == 0
                && out_top.contains("Activity Monitor")
                && st_q == 0
                && out_q.contains("Interactive")
                && st_dt == 0
                && out_dt.contains("UTC")
                && st_dm == 0
                && (out_dm.contains("[HON]") || out_dm.contains("[MM]") || out_dm.contains("[TEST]"))
                && st_ff == 0
                && out_ff.contains("CPU:")
                && out_ff.contains("Disk:")
                && out_ff.contains("KiB")
                && st_rn == 0
                && out_rn.starts_with("0x")
                && st_tr == 0
                && out_tr.contains("Documents/")
                && out_tr.contains("Trash/")
                && st_fn == 0
                && out_fn.contains("/Documents/guide.txt")
                && st_du == 0
                && out_du.contains("KiB")
                && st_rm == 0
                && st_tl == 0
                && out_tl.contains("trash_test.txt")
                && st_rs == 0
                && st_ct == 0
                && out_ct.trim() == "keep"
                && st_ua == 0
                && st_su == 0
                && st_dn == 1
                && out_dn.contains("permission denied")
                && st_sb == 0
                && st_ud == 0
            {
                sys_debug_log("M6_YOMI_PATCHBAY_OK");
            }
        }
        loop {
            let _ = host
                .client
                .sync(WaitMask::EMPTY, SyncFlags::empty(), 200_000_000);
        }
    }

    // Interactive mode: wait for keyboard + console, load BunkoFS user DB, and run login + REPL!
    host.key_in = Some(host.client.wait_open_reader(0));
    if host.text_out.is_none() {
        host.text_out = Some(host.client.wait_open_writer(1));
    }

    shell.load_users(&mut host);
    shell.apply_saved_net_config(&mut host);
    sys_debug_log("yomi interactive shell ready");

    run_login_prompt(&mut host, &mut shell);

    let mut editor = LineEditor::new();
    redraw_line(&mut host, &shell, &editor);

    let key_wait = WaitMask::bit(0).unwrap();
    let node_loop = NodeLoop::new(64);

    loop {
        loop {
            let maybe_slot = match host.key_in.as_mut() {
                Some(k) => k.try_pop().ok(),
                None => None,
            };
            let Some(slot) = maybe_slot else {
                break;
            };
            let Some(key) = KeyEventPayload::from_msg_slot(&slot) else {
                continue;
            };
            if key.pressed == 0 {
                continue;
            }

            let ctrl = key.modifiers.contains(KeyModifiers::CTRL);
            let ext = key.modifiers.contains(KeyModifiers::EXTENDED);

            let was_at_end = editor.cursor == editor.buf.len();
            let mut fast_echo: Option<u8> = None;

            let action = if ext {
                match key.scancode {
                    0x48 => editor.history_prev(&shell.history),
                    0x50 => editor.history_next(&shell.history),
                    0x4B => editor.move_left(),
                    0x4D => editor.move_right(),
                    0x47 => editor.move_home(),
                    0x4F => editor.move_end(),
                    0x53 => editor.delete(),
                    _ => EditAction::None,
                }
            } else if ctrl {
                match key.codepoint as u8 {
                    b'a' | b'A' => editor.move_home(),
                    b'e' | b'E' => editor.move_end(),
                    b'k' | b'K' => editor.kill_to_eol(),
                    b'u' | b'U' => editor.kill_to_sol(),
                    b'w' | b'W' => editor.kill_prev_word(),
                    b'l' | b'L' => EditAction::ClearScreen,
                    b'c' | b'C' => {
                        host.write_stdout("^C\n");
                        editor = LineEditor::new();
                        EditAction::Redraw
                    }
                    _ => EditAction::None,
                }
            } else {
                match key.codepoint {
                    0x08 => {
                        let a = editor.backspace();
                        if was_at_end && a == EditAction::Redraw {
                            fast_echo = Some(0x08);
                        }
                        a
                    }
                    0x09 => {
                        let cands = shell.completion_candidates(&mut host, editor.text());
                        editor.tab_complete(&cands)
                    }
                    0x0A => editor.submit(),
                    0x20..=0x7E => {
                        let ch = key.codepoint as u8;
                        let a = editor.insert_char(ch);
                        if was_at_end && a == EditAction::Redraw {
                            fast_echo = Some(ch);
                        }
                        a
                    }
                    _ => EditAction::None,
                }
            };

            match action {
                EditAction::Redraw => {
                    if let Some(ch) = fast_echo {
                        let buf = [ch];
                        if let Ok(s) = core::str::from_utf8(&buf) {
                            host.write_stdout(s);
                        }
                    } else {
                        redraw_line(&mut host, &shell, &editor);
                    }
                }
                EditAction::ClearScreen => {
                    host.write_stdout("\x1b[2J\x1b[H");
                    redraw_line(&mut host, &shell, &editor);
                }
                EditAction::Submit(line) => {
                    host.write_stdout("\n");
                    shell.record_history(&mut host, &line);
                    let _ = shell.eval_line(&mut host, &line);
                    if shell.logout_requested {
                        run_login_prompt(&mut host, &mut shell);
                        editor = LineEditor::new();
                    }
                    redraw_line(&mut host, &shell, &editor);
                }
                EditAction::None => {}
            }
        }

        let has_key = host.key_in.as_ref().is_some_and(|k| k.available() > 0);
        let _ = node_loop.wait_or_poll(&host.client, key_wait, u64::MAX, || has_key);
    }
}

fn read_interactive_field(host: &mut RingYomiHost, mask_char: Option<u8>) -> String {
    let key_wait = WaitMask::bit(0).unwrap();
    let node_loop = NodeLoop::new(64);
    let mut buf = Vec::<u8>::new();
    loop {
        loop {
            let maybe_slot = match host.key_in.as_mut() {
                Some(k) => k.try_pop().ok(),
                None => None,
            };
            let Some(slot) = maybe_slot else {
                break;
            };
            let Some(key) = KeyEventPayload::from_msg_slot(&slot) else {
                continue;
            };
            if key.pressed == 0 || key.modifiers.contains(KeyModifiers::EXTENDED) {
                continue;
            }
            match key.codepoint {
                0x0A => {
                    host.write_stdout("\n");
                    return String::from_utf8(buf).unwrap_or_default();
                }
                0x08 => {
                    if !buf.is_empty() {
                        buf.pop();
                        host.write_stdout("\x08");
                    }
                }
                0x20..=0x7E => {
                    if buf.len() < 48 {
                        let ch = key.codepoint as u8;
                        buf.push(ch);
                        let shown = [mask_char.unwrap_or(ch)];
                        if let Ok(s) = core::str::from_utf8(&shown) {
                            host.write_stdout(s);
                        }
                    }
                }
                _ => {}
            }
        }
        let has_key = host.key_in.as_ref().is_some_and(|k| k.available() > 0);
        let _ = node_loop.wait_or_poll(&host.client, key_wait, u64::MAX, || has_key);
    }
}

fn run_login_prompt(host: &mut RingYomiHost, shell: &mut YomiShell) {
    shell.logout_requested = false;
    host.write_stdout(
        "\x1b[0m\x1b[2J\x1b[H\x1b[?25h\
         \x1b[1;36m==================================================================\x1b[0m\n\
         \x1b[1;33m  Tsundoku OS 64-bit | Multi-User Login (SHA-256 Capability Auth)\x1b[0m\n\
         \x1b[1;36m==================================================================\x1b[0m\n\
         Accounts: \x1b[1;32muser\x1b[0m (password: \x1b[1;33mtsundoku\x1b[0m, admin)  |  \x1b[1;36mguest\x1b[0m (empty pass, standard)\n\n",
    );

    loop {
        host.write_stdout("\x1b[1;36mtsundoku login:\x1b[0m ");
        let raw_user = read_interactive_field(host, None);
        let username = raw_user.trim();
        if username.is_empty() {
            continue;
        }
        host.write_stdout("\x1b[1;36mPassword:\x1b[0m ");
        let password = read_interactive_field(host, Some(b'*'));
        match shell.login_as(host, username, &password) {
            Ok(()) => {
                host.write_stdout(&format!(
                    "\n\x1b[1;32mWelcome, {}!\x1b[0m (role=\x1b[1;36m{}\x1b[0m, home=\x1b[1;33m{}\x1b[0m)\n\
                     Try \x1b[1;32mfastfetch\x1b[0m, \x1b[1;32mnmtui\x1b[0m, \x1b[1;32mip\x1b[0m, \x1b[1;32mtop\x1b[0m, \x1b[1;32musers\x1b[0m, \x1b[1;32mtree\x1b[0m, \x1b[1;32mfude Documents/guide.txt\x1b[0m, or \x1b[1;32mhelp\x1b[0m.\n\n",
                    shell.current_user,
                    shell.current_role.as_str(),
                    shell.home_dir
                ));
                return;
            }
            Err(msg) => {
                host.write_stdout(&format!("\x1b[1;31m{msg}\x1b[0m\n\n"));
            }
        }
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("yomi panic");
    loop {
        core::hint::spin_loop();
    }
}
