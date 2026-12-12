#![no_std]
#![no_main]

//! Ring 3 M2–M3 router node (`router-demo`).
//!
//! - Slot 0 (in):  `KEY_EVENT_V1` from `kbd-ps2`
//! - Slot 1 (out): `CONSOLE_TEXT_V1` to `fb-console`
//! - Slot 2 (out): `FRAMEBUFFER_V1` Zero-Copy 64 KiB banner pages to `fb-console`
//! - Slot 3 (in):  `FRAMEBUFFER_V1` Zero-Copy ping-pong returned pages from `fb-console`

use core::panic::PanicInfo;

use tsundoku_node::{
    AbiError, BannerFrameMeta, ConsoleTextChunk, ControlPage, ControlPageClient, KeyEventPayload,
    NodeLoop, OwnedPagePool, PagePerms, RingWriter, SyncFlags, WaitMask, recv_pages, schema,
    send_pages, sys_debug_log,
};

fn fnv1a_32(data: &[u8]) -> u32 {
    let mut hash: u32 = 0x811C_9DC5;
    for &b in data {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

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
    let mut fb_out = client.open_writer(2);
    let mut fb_return_in = client.open_reader(3);

    let key_wait = WaitMask::bit(0).unwrap();

    // Verify `sys_sync` relative timeout behavior (30 ms) when no key events have arrived yet.
    if key_in.available() == 0 {
        match client.sync(key_wait, SyncFlags::WAIT_ANY, 30_000_000) {
            Err(AbiError::TimedOut) => sys_debug_log("M2_SYNC_TIMEOUT_OK"),
            Ok(_) => sys_debug_log("router-demo woke early on input"),
            Err(_) => sys_debug_log("router-demo unexpected sys_sync error"),
        }
    }

    send_text(
        &client,
        &mut text_out,
        b"Tsundoku OS (Hon M3 Zero-Copy Patchbay)\nkbd-ps2 -> router-demo <-> fb-console\n> ",
    );

    // M3 Zero-Copy 64 KiB (16-page) graphic banner transfer (256x64 BGRA = 65536 bytes).
    if let (Some(out), Some(mut pool)) = (
        fb_out.as_mut(),
        OwnedPagePool::from_control_page(&client),
    ) && let Some(mut span) = pool.take_span(16)
    {
        let checksum = unsafe {
            let bytes = span.as_mut_slice();
            let pixels = core::slice::from_raw_parts_mut(bytes.as_mut_ptr() as *mut u32, 256 * 64);
            for y in 0..64u32 {
                for x in 0..256u32 {
                    let color = if y < 4 || y >= 60 || x < 4 || x >= 252 {
                        0x0000_A59B // Ao-shingo border
                    } else if y < 22 {
                        0x00D9_3829 // Aka stripe
                    } else if y < 42 {
                        0x00E8_A317 // Yamabuki stripe
                    } else {
                        0x0000_A59B // Ao-shingo stripe
                    };
                    pixels[(y * 256 + x) as usize] = color;
                }
            }
            fnv1a_32(bytes)
        };

        let meta = BannerFrameMeta {
            width: 256,
            height: 64,
            frame_id: 1,
            checksum,
        };
        if send_pages(
            &client,
            out,
            2,
            schema::FRAMEBUFFER_V1,
            span,
            0,
            PagePerms::READ | PagePerms::WRITE,
            &meta.to_bytes(),
        )
        .is_ok()
        {
            sys_debug_log("router-demo sent 16-page Zero-Copy banner to fb-console");
        }
    }

    let mut wait_mask = key_wait;
    if fb_return_in.is_some() {
        wait_mask = wait_mask.union(WaitMask::bit(3).unwrap());
    }

    let node_loop = NodeLoop::new(64);
    let mut line_buf = [0u8; 64];
    let mut line_len = 0usize;
    let mut pingpong_done = false;

    loop {
        if let Some(ret_in) = fb_return_in.as_mut() {
            while let Ok((mut returned_span, desc)) = recv_pages(ret_in) {
                if returned_span.page_count == 16 && !pingpong_done {
                    // Prove ownership returned cleanly by writing into the reclaimed page span.
                    unsafe {
                        let s = returned_span.as_mut_slice();
                        s[0] = 0x5A;
                        s[65535] = 0xA5;
                    }
                    let _ = desc.inline_meta;
                    pingpong_done = true;
                    sys_debug_log("M3_PINGPONG_OK");
                }
            }
        }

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
                            b"graph: IRQ1 -> kbd-ps2 -> router-demo <-> fb-console [M3 Zero-Copy OK]\n> ",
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

        let _ = node_loop.wait_or_poll(&client, wait_mask, u64::MAX, || {
            key_in.available() > 0 || fb_return_in.as_ref().is_some_and(|r| r.available() > 0)
        });
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("router-demo panic");
    loop {
        core::hint::spin_loop();
    }
}
