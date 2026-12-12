#![no_std]
#![no_main]

//! Ring 3 M2 router node (`router-demo`).
//!
//! Receives `KEY_EVENT_V1` on slot 0, echoes typed input & simple commands as
//! `CONSOLE_TEXT_V1` chunks on slot 1, and verifies `sys_sync` timeout semantics.

use core::panic::PanicInfo;

use tsundoku_node::{
    AbiError, ConsoleTextChunk, ControlPage, ControlPageClient, KeyEventPayload, NodeLoop,
    RingWriter, SyncFlags, WaitMask, sys_debug_log,
};

fn send_text(client: &ControlPageClient, out: &mut RingWriter, bytes: &[u8]) {
    let mut offset = 0usize;
    while offset < bytes.len() {
        let end = (offset + tsundoku_node::abi::MAX_CONSOLE_TEXT_BYTES).min(bytes.len());
        let chunk = ConsoleTextChunk::from_bytes_slice(
            &bytes[offset..end],
            ConsoleTextChunk::FLAG_FLUSH,
        );
        if let Ok(chunk) = chunk {
            let seq = out.next_seq();
            if let Ok(slot) = chunk.to_msg_slot(seq) {
                while out.try_push(slot) == Err(AbiError::BufferFull) {
                    client.mark_notify(1);
                    let _ = client.flush_notifications();
                    core::hint::spin_loop();
                }
            }
        }
        offset = end;
    }
    client.mark_notify(1);
    let _ = client.flush_notifications();
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(cp_ptr: *const ControlPage) -> ! {
    let client = unsafe { ControlPageClient::from_raw(cp_ptr) }.expect("valid ControlPage");
    let mut key_in = client.open_reader(0).expect("KeyEvent input on slot 0");
    let mut text_out = client.open_writer(1).expect("ConsoleText output on slot 1");

    let wait_mask = WaitMask::bit(0).unwrap();

    // Verify `sys_sync` relative timeout behavior (30 ms) when no key events have arrived yet.
    if key_in.available() == 0 {
        match client.sync(wait_mask, SyncFlags::WAIT_ANY, 30_000_000) {
            Err(AbiError::TimedOut) => sys_debug_log("M2_SYNC_TIMEOUT_OK"),
            Ok(_) => sys_debug_log("router-demo woke early on input"),
            Err(_) => sys_debug_log("router-demo unexpected sys_sync error"),
        }
    }

    send_text(
        &client,
        &mut text_out,
        b"Tsundoku OS (Hon M2 Ring 3 Patchbay)\nkbd-ps2 -> router-demo -> fb-console\n> ",
    );

    let node_loop = NodeLoop::new(64);
    let mut line_buf = [0u8; 64];
    let mut line_len = 0usize;

    loop {
        while let Ok(slot) = key_in.try_pop() {
            let Some(key) = KeyEventPayload::from_msg_slot(&slot) else {
                continue;
            };
            if key.pressed == 0 || key.codepoint == 0 {
                continue;
            }
            let Ok(ch) = u8::try_from(key.codepoint) else {
                continue;
            };

            match ch {
                b'\x08' => {
                    if line_len > 0 {
                        line_len -= 1;
                        send_text(&client, &mut text_out, b"\x08");
                    }
                }
                b'\n' => {
                    send_text(&client, &mut text_out, b"\n");
                    let cmd = &line_buf[..line_len];
                    if cmd == b"help" {
                        send_text(
                            &client,
                            &mut text_out,
                            b"commands: help, status, or type any text\n> ",
                        );
                    } else if cmd == b"status" {
                        send_text(
                            &client,
                            &mut text_out,
                            b"graph: IRQ1 -> kbd-ps2 -> router-demo -> fb-console [OK]\n> ",
                        );
                    } else if !cmd.is_empty() {
                        send_text(&client, &mut text_out, b"[ok] ");
                        send_text(&client, &mut text_out, cmd);
                        send_text(&client, &mut text_out, b"\n> ");
                    } else {
                        send_text(&client, &mut text_out, b"> ");
                    }
                    line_len = 0;
                }
                0x20..=0x7E => {
                    if line_len < line_buf.len() {
                        line_buf[line_len] = ch;
                        line_len += 1;
                    }
                    send_text(&client, &mut text_out, &[ch]);
                }
                _ => {}
            }
        }

        let _ = node_loop.wait_or_poll(&client, wait_mask, u64::MAX, || key_in.available() > 0);
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("router-demo panic");
    loop {
        core::hint::spin_loop();
    }
}
