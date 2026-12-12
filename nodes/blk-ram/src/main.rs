#![no_std]
#![no_main]

//! Ring 3 RAM block device fallback node (`blk-ram`).
//!
//! Implements the exact same Zero-Copy ownership-ping-pong `schema::BLK_IO_V1` protocol
//! as `blk-virtio`, backed by 1024 x 4 KiB (4 MiB) in-memory storage for Live ISO / diskless boots.

use core::mem::MaybeUninit;
use core::panic::PanicInfo;

use tsundoku_node::{
    AbiError, BlkIoOp, BlkIoPageMeta, BlkIoReply, BlkIoRequest, ControlPage, ControlPageClient,
    MsgFlags, MsgSlot, NodeLoop, OwnedPageSpan, PAGE_SIZE, PagePerms, RingWriter, SyncFlags,
    WaitMask, schema, send_pages, sys_debug_log,
};

const RAM_BLOCKS: usize = 1024; // 4 MiB Live RAM disk
static mut RAM_STORAGE: MaybeUninit<[[u8; PAGE_SIZE]; RAM_BLOCKS]> = MaybeUninit::uninit();

fn push_reply(client: &ControlPageClient, out: &mut RingWriter, slot: MsgSlot) {
    loop {
        match out.try_push(slot) {
            Ok(()) => {
                client.mark_notify(1);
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

#[unsafe(no_mangle)]
pub extern "C" fn _start(cp_ptr: *const ControlPage) -> ! {
    let client = unsafe { ControlPageClient::from_raw(cp_ptr) }.expect("valid ControlPage");
    let mut req_in = client.wait_open_reader(0);
    let mut rep_out = client.wait_open_writer(1);

    sys_debug_log("blk-ram ready (4 MiB Live RAM disk)");

    let wait_mask = WaitMask::bit(0).unwrap();
    let node_loop = NodeLoop::new(64);

    loop {
        while let Ok(slot) = req_in.try_pop() {
            if slot.schema_id != schema::BLK_IO_V1 {
                continue;
            }

            if slot.flags.contains(MsgFlags::PAGE_TRANSFER) {
                let Some(desc) = slot.as_page_transfer() else {
                    continue;
                };
                let meta = BlkIoPageMeta::from_bytes(&desc.inline_meta);
                let span = OwnedPageSpan {
                    vaddr: desc.dst_hint_vaddr,
                    page_count: desc.page_count,
                };
                let pages = span.page_count as usize;
                let lba = meta.lba as usize;
                let ok = lba.saturating_add(pages) <= RAM_BLOCKS
                    && match BlkIoOp::from_u16(meta.op) {
                        Some(BlkIoOp::Read) => {
                            let dst = unsafe {
                                core::slice::from_raw_parts_mut(
                                    span.vaddr as *mut u8,
                                    pages * PAGE_SIZE,
                                )
                            };
                            for i in 0..pages {
                                let blk = unsafe {
                                    &(*(&raw const RAM_STORAGE).cast::<[[u8; PAGE_SIZE]; RAM_BLOCKS]>())[lba + i]
                                };
                                dst[i * PAGE_SIZE..(i + 1) * PAGE_SIZE].copy_from_slice(blk);
                            }
                            true
                        }
                        Some(BlkIoOp::Write) => {
                            let src = unsafe {
                                core::slice::from_raw_parts(
                                    span.vaddr as *const u8,
                                    pages * PAGE_SIZE,
                                )
                            };
                            for i in 0..pages {
                                let blk = unsafe {
                                    &mut (*(&raw mut RAM_STORAGE).cast::<[[u8; PAGE_SIZE]; RAM_BLOCKS]>())[lba + i]
                                };
                                blk.copy_from_slice(&src[i * PAGE_SIZE..(i + 1) * PAGE_SIZE]);
                            }
                            true
                        }
                        _ => false,
                    };

                let reply_meta = BlkIoPageMeta {
                    req_id: meta.req_id,
                    op: meta.op,
                    status: if ok { 0 } else { -1 },
                    lba: meta.lba,
                };
                let _ = send_pages(
                    &client,
                    &mut rep_out,
                    1,
                    schema::BLK_IO_V1,
                    span,
                    0,
                    PagePerms::READ | PagePerms::WRITE,
                    &reply_meta.to_bytes(),
                );
            } else if let Some(req) = BlkIoRequest::from_msg_slot(&slot) {
                let reply = match BlkIoOp::from_u16(req.op) {
                    Some(BlkIoOp::Identify) => BlkIoReply {
                        req_id: req.req_id,
                        op: req.op,
                        status: 0,
                        value: RAM_BLOCKS as u64,
                        block_size: PAGE_SIZE as u32,
                        _pad: 0,
                    },
                    Some(BlkIoOp::Flush) => BlkIoReply {
                        req_id: req.req_id,
                        op: req.op,
                        status: 0,
                        value: 0,
                        block_size: PAGE_SIZE as u32,
                        _pad: 0,
                    },
                    _ => BlkIoReply {
                        req_id: req.req_id,
                        op: req.op,
                        status: -(AbiError::InvalidArg as i16),
                        value: 0,
                        block_size: PAGE_SIZE as u32,
                        _pad: 0,
                    },
                };
                let seq = rep_out.next_seq();
                if let Ok(rslot) = reply.to_msg_slot(seq) {
                    push_reply(&client, &mut rep_out, rslot);
                }
            }
        }

        let _ = node_loop.wait_or_poll(&client, wait_mask, u64::MAX, || req_in.available() > 0);
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("blk-ram panic");
    loop {
        core::hint::spin_loop();
    }
}
