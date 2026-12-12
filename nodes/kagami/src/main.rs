#![no_std]
#![no_main]

//! Kagami (鏡 — Mirror): Ring 3 Wiretap/Tee inspector & deterministic replay node.
//!
//! - Slot 0 (in):  incoming stream from producer `A`
//! - Slot 1 (out): 1:1 transparent proxy to consumer `B` (wiretap/tee)
//! - Slot 2 (out, optional): deterministic replay stream triggered on `MsgFlags::END_OF_STREAM`
//!
//! Handles `PortState::Paused` gracefully so `Shisho` can hot-swap or tap connections live.

use core::panic::PanicInfo;

use tsundoku_node::{
    AbiError, ControlPage, ControlPageClient, MsgFlags, MsgSlot, RingWriter, SyncFlags, WaitMask,
    sys_debug_log,
};

const MAX_RECORDED_SLOTS: usize = 64;

fn push_reliable(
    client: &ControlPageClient,
    writer: &mut RingWriter,
    out_slot: u8,
    slot: MsgSlot,
) -> bool {
    loop {
        match writer.try_push(slot) {
            Ok(()) => return true,
            Err(AbiError::BufferFull) | Err(AbiError::PortPaused) => {
                client.mark_notify(out_slot);
                let _ = client.sync(WaitMask::EMPTY, SyncFlags::WAIT_ANY, 10_000_000);
            }
            Err(_) => return false,
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(cp_ptr: *const ControlPage) -> ! {
    let client = unsafe { ControlPageClient::from_raw(cp_ptr) }.expect("valid ControlPage");
    let wait_mask = WaitMask::bit(0).unwrap();

    // Wait until Shisho finishes binding/rewiring slots 0 (in) and 1 (out).
    let (mut input, mut output) = loop {
        if let (Some(r), Some(w)) = (client.open_reader(0), client.open_writer(1)) {
            break (r, w);
        }
        let _ = client.sync(wait_mask, SyncFlags::WAIT_ANY, 10_000_000);
    };

    let mut replay_out = client.open_writer(2);
    let mut log_buf = [MsgSlot::ZEROED; MAX_RECORDED_SLOTS];
    let mut log_len = 0usize;

    loop {
        let mut forwarded = false;
        let mut replay_triggered = false;

        loop {
            match input.try_pop() {
                Ok(slot) => {
                    if log_len < MAX_RECORDED_SLOTS {
                        log_buf[log_len] = slot;
                        log_len += 1;
                    }
                    if push_reliable(&client, &mut output, 1, slot) {
                        forwarded = true;
                    }
                    if slot.flags.contains(MsgFlags::END_OF_STREAM) {
                        replay_triggered = true;
                    }
                }
                Err(AbiError::WouldBlock) => break,
                Err(AbiError::PortPaused) => {
                    let _ = client.sync(wait_mask, SyncFlags::WAIT_ANY, 10_000_000);
                    break;
                }
                Err(_) => break,
            }
        }

        if forwarded {
            client.mark_notify(1);
            let _ = client.flush_notifications();
        }

        if replay_triggered {
            if replay_out.is_none() {
                replay_out = client.open_writer(2);
            }
            if let Some(rout) = replay_out.as_mut() {
                for &recorded in &log_buf[..log_len] {
                    let _ = push_reliable(&client, rout, 2, recorded);
                }
                client.mark_notify(2);
                let _ = client.flush_notifications();
                log_len = 0;
            }
        }

        let _ = client.sync(wait_mask, SyncFlags::WAIT_ANY, 20_000_000);
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("kagami panic");
    loop {
        core::hint::spin_loop();
    }
}
