#![no_std]
#![no_main]

//! Standalone Ring 3 **Fude (筆)** `nano`-style text & config editor node (`nodes/fude`).
//!
//! Port layout:
//! - Slot 0 (in):  `schema::KEY_EVENT_V1` (from `kbd-ps2` or `Shisho` test injector)
//! - Slot 1 (out): optional `schema::CONSOLE_TEXT_V1` to `fb-console`
//! - Slot 2 (out): `schema::FS_RPC_V1` requests to `bunko-fs`
//! - Slot 3 (in):  `schema::FS_RPC_V1` replies from `bunko-fs`

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;

use linked_list_allocator::LockedHeap;
use tsundoku_fude::{FudeEditor, FudeEvent, FudeStorage};
use tsundoku_node::{
    AbiError, ConsoleTextChunk, ControlPage, ControlPageClient, FsRpcOp, FsRpcPageMeta, FsRpcReply,
    FsRpcRequest, KeyEventPayload, MsgSlot, NodeLoop, OwnedPagePool, OwnedPageSpan, PAGE_SIZE,
    PagePerms, RingReader, RingWriter, SyncFlags, WaitMask, schema, send_pages, sys_debug_log,
};
use tsundoku_tui::decode_key_event;

const USER_HEAP_SIZE: usize = 256 * 1024;
static mut USER_HEAP: [u8; USER_HEAP_SIZE] = [0u8; USER_HEAP_SIZE];

#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

struct FsPortStorage {
    client: ControlPageClient,
    fs_out: RingWriter,
    fs_in: RingReader,
    io_span: Option<OwnedPageSpan>,
    next_req_id: u32,
}

impl FsPortStorage {
    fn alloc_id(&mut self) -> u32 {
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

    fn rpc(&mut self, req: FsRpcRequest) -> Result<FsRpcReply, i32> {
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

    fn page_xfer(&mut self, meta: FsRpcPageMeta) -> Result<usize, i32> {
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
                    Ok(rmeta.byte_len as usize)
                } else {
                    Err(i32::from(rmeta.status))
                };
            }
            let _ = self.client.sync(wait, SyncFlags::WAIT_ANY, 20_000_000);
        }
    }

    fn mount_subtree(&mut self, path: &str) -> Result<(), i32> {
        let req = FsRpcRequest::new_path(self.alloc_id(), FsRpcOp::MountSubtree, 0, 0, 0, path)
            .map_err(|_| -1)?;
        self.rpc(req).map(|_| ())
    }

    fn read_file(&mut self, path: &str) -> Result<Vec<u8>, i32> {
        let open_req =
            FsRpcRequest::new_path(self.alloc_id(), FsRpcOp::Open, 0, 0, 0, path).map_err(|_| -1)?;
        let opened = self.rpc(open_req)?;
        if opened.size == 0 {
            return Ok(Vec::new());
        }
        let cap = self
            .io_span
            .as_ref()
            .map_or(0, |s| (s.page_count as usize) * PAGE_SIZE);
        let to_read = (opened.size as usize).min(cap);
        let meta = FsRpcPageMeta {
            req_id: self.alloc_id(),
            op: FsRpcOp::Read as u16,
            status: 0,
            inode_id: opened.inode_id as u32,
            byte_len: to_read as u32,
        };
        let n = self.page_xfer(meta)?;
        let span = self.io_span.as_ref().ok_or(-11)?;
        Ok(unsafe { span.as_slice()[..n].to_vec() })
    }
}

impl FudeStorage for FsPortStorage {
    fn save_file(&mut self, path: &str, data: &[u8]) -> Result<(), i32> {
        let open_req = FsRpcRequest::new_path(
            self.alloc_id(),
            FsRpcOp::Open,
            FsRpcRequest::FLAG_CREATE | FsRpcRequest::FLAG_TRUNCATE,
            0,
            0,
            path,
        )
        .map_err(|_| -1)?;
        let opened = self.rpc(open_req)?;
        if !data.is_empty() {
            let span = self.io_span.as_mut().ok_or(-11)?;
            let cap = (span.page_count as usize) * PAGE_SIZE;
            let take = data.len().min(cap);
            unsafe {
                span.as_mut_slice()[..take].copy_from_slice(&data[..take]);
            }
            let meta = FsRpcPageMeta {
                req_id: self.alloc_id(),
                op: FsRpcOp::Write as u16,
                status: 0,
                inode_id: opened.inode_id as u32,
                byte_len: take as u32,
            };
            self.page_xfer(meta)?;
        }
        let sync_req = FsRpcRequest::new_path(self.alloc_id(), FsRpcOp::Sync, 0, 0, 0, "")
            .map_err(|_| -1)?;
        self.rpc(sync_req)?;
        Ok(())
    }
}

fn send_console(client: &ControlPageClient, out: &mut Option<RingWriter>, text: &str) {
    let Some(writer) = out.as_mut() else {
        return;
    };
    let bytes = text.as_bytes();
    let mut off = 0usize;
    while off < bytes.len() {
        let end = (off + tsundoku_node::abi::MAX_CONSOLE_TEXT_BYTES).min(bytes.len());
        if let Ok(chunk) =
            ConsoleTextChunk::from_bytes_slice(&bytes[off..end], ConsoleTextChunk::FLAG_FLUSH)
        {
            let seq = writer.next_seq();
            if let Ok(slot) = chunk.to_msg_slot(seq) {
                FsPortStorage::push_blocking(client, writer, 1, slot);
            }
        }
        off = end;
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(cp_ptr: *const ControlPage) -> ! {
    unsafe {
        let heap_ptr = (&raw mut USER_HEAP) as *mut u8;
        ALLOCATOR.lock().init(heap_ptr, USER_HEAP_SIZE);
    }

    let client = unsafe { ControlPageClient::from_raw(cp_ptr) }.expect("valid ControlPage");
    let mut key_in = client.wait_open_reader(0);
    let mut text_out = client.open_writer(1);
    let fs_out = client.wait_open_writer(2);
    let fs_in = client.wait_open_reader(3);

    let mut pool = OwnedPagePool::from_control_page(&client).expect("fude owned page arena");
    let io_span = pool.take_span(4).expect("4-page Fude BunkoFS buffer");

    let mut storage = FsPortStorage {
        client,
        fs_out,
        fs_in,
        io_span: Some(io_span),
        next_req_id: 1,
    };

    storage
        .mount_subtree("/home/user")
        .expect("Fude MountSubtree(/home/user)");

    let target_file = "/notes.txt";
    let initial = storage
        .read_file(target_file)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();

    let mut editor = FudeEditor::new(target_file, &initial, 80, 24);
    let frame = editor.render();
    send_console(&storage.client, &mut text_out, &frame);
    sys_debug_log("fude ready");

    let key_wait = WaitMask::bit(0).unwrap();
    let node_loop = NodeLoop::new(64);

    loop {
        let mut exited = false;
        while let Ok(slot) = key_in.try_pop() {
            let Some(ev) = KeyEventPayload::from_msg_slot(&slot) else {
                continue;
            };
            let Some(key) = decode_key_event(&ev) else {
                continue;
            };
            let event = editor.handle_key(key, &mut storage);
            let diff = editor.render();
            send_console(&storage.client, &mut text_out, &diff);
            if event == FudeEvent::Exit {
                exited = true;
                break;
            }
        }
        if exited {
            sys_debug_log("M7_FUDE_EXITED_OK");
            break;
        }
        let _ = node_loop.wait_or_poll(&storage.client, key_wait, u64::MAX, || {
            key_in.available() > 0
        });
    }

    loop {
        let _ = storage
            .client
            .sync(WaitMask::EMPTY, SyncFlags::empty(), 200_000_000);
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("fude panic");
    loop {
        core::hint::spin_loop();
    }
}
