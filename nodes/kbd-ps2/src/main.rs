#![no_std]
#![no_main]

//! Ring 3 PS/2 keyboard driver node (`kbd-ps2`).
//!
//! Receives `IRQ_EVENT_V1` on slot 0 (with `IoPortCap(0x60, 0x64)` + `IrqCap(1)`),
//! decodes PS/2 Set 1 scancodes, and emits `KEY_EVENT_V1` on slot 1.

use core::panic::PanicInfo;

use tsundoku_node::{
    AbiError, ControlPage, ControlPageClient, IrqEventPayload, KeyEventPayload, KeyModifiers,
    NodeLoop, WaitMask, sys_debug_log,
};

const PS2_DATA_PORT: u16 = 0x60;
const PS2_STATUS_PORT: u16 = 0x64;

#[inline]
unsafe fn inb(port: u16) -> u8 {
    let val: u8;
    // SAFETY: Caller holds `IoPortCap` for `port` (enforced by hardware TSS IOPB).
    unsafe {
        core::arch::asm!(
            "in al, dx",
            in("dx") port,
            out("al") val,
            options(nomem, nostack, preserves_flags),
        );
    }
    val
}

fn decode_set1(code: u8, shift: bool, caps: bool) -> u32 {
    let upper = shift ^ caps;
    let ch = match code {
        0x01 => '\x1B',
        0x02 => if shift { '!' } else { '1' },
        0x03 => if shift { '@' } else { '2' },
        0x04 => if shift { '#' } else { '3' },
        0x05 => if shift { '$' } else { '4' },
        0x06 => if shift { '%' } else { '5' },
        0x07 => if shift { '^' } else { '6' },
        0x08 => if shift { '&' } else { '7' },
        0x09 => if shift { '*' } else { '8' },
        0x0A => if shift { '(' } else { '9' },
        0x0B => if shift { ')' } else { '0' },
        0x0C => if shift { '_' } else { '-' },
        0x0D => if shift { '+' } else { '=' },
        0x0E => '\x08',
        0x0F => '\t',
        0x10 => if upper { 'Q' } else { 'q' },
        0x11 => if upper { 'W' } else { 'w' },
        0x12 => if upper { 'E' } else { 'e' },
        0x13 => if upper { 'R' } else { 'r' },
        0x14 => if upper { 'T' } else { 't' },
        0x15 => if upper { 'Y' } else { 'y' },
        0x16 => if upper { 'U' } else { 'u' },
        0x17 => if upper { 'I' } else { 'i' },
        0x18 => if upper { 'O' } else { 'o' },
        0x19 => if upper { 'P' } else { 'p' },
        0x1A => if shift { '{' } else { '[' },
        0x1B => if shift { '}' } else { ']' },
        0x1C => '\n',
        0x1E => if upper { 'A' } else { 'a' },
        0x1F => if upper { 'S' } else { 's' },
        0x20 => if upper { 'D' } else { 'd' },
        0x21 => if upper { 'F' } else { 'f' },
        0x22 => if upper { 'G' } else { 'g' },
        0x23 => if upper { 'H' } else { 'h' },
        0x24 => if upper { 'J' } else { 'j' },
        0x25 => if upper { 'K' } else { 'k' },
        0x26 => if upper { 'L' } else { 'l' },
        0x27 => if shift { ':' } else { ';' },
        0x28 => if shift { '"' } else { '\'' },
        0x29 => if shift { '~' } else { '`' },
        0x2B => if shift { '|' } else { '\\' },
        0x2C => if upper { 'Z' } else { 'z' },
        0x2D => if upper { 'X' } else { 'x' },
        0x2E => if upper { 'C' } else { 'c' },
        0x2F => if upper { 'V' } else { 'v' },
        0x30 => if upper { 'B' } else { 'b' },
        0x31 => if upper { 'N' } else { 'n' },
        0x32 => if upper { 'M' } else { 'm' },
        0x33 => if shift { '<' } else { ',' },
        0x34 => if shift { '>' } else { '.' },
        0x35 => if shift { '?' } else { '/' },
        0x39 => ' ',
        _ => return 0,
    };
    ch as u32
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(cp_ptr: *const ControlPage) -> ! {
    let client = unsafe { ControlPageClient::from_raw(cp_ptr) }.expect("valid ControlPage");
    let mut irq_in = client.wait_open_reader(0);
    let mut key_out = client.wait_open_writer(1);

    // Verify hardware IoPortCap(0x64) access and drain any stale firmware bytes from i8042
    // so edge-triggered IRQ1 fires cleanly on VirtualBox/UEFI and real hardware.
    for _ in 0..16 {
        let status = unsafe { inb(PS2_STATUS_PORT) };
        if status == 0xFF || (status & 1) == 0 {
            break;
        }
        let _ = unsafe { inb(PS2_DATA_PORT) };
    }
    sys_debug_log("kbd-ps2 ready (IoPortCap 0x60/0x64 verified)");

    let wait_mask = WaitMask::bit(0).unwrap();
    let node_loop = NodeLoop::new(64);
    let mut mods = KeyModifiers::empty();
    let mut extended = false;

    loop {
        let mut emitted = false;
        while let Ok(slot) = irq_in.try_pop() {
            let Some(irq) = IrqEventPayload::from_msg_slot(&slot) else {
                continue;
            };

            let scancode = if irq.has_raw_byte != 0 {
                irq.raw_byte
            } else {
                // Drain hardware i8042 output buffer when real IRQ1 fires.
                let status = unsafe { inb(PS2_STATUS_PORT) };
                if (status & 1) == 0 {
                    continue;
                }
                unsafe { inb(PS2_DATA_PORT) }
            };

            if scancode == 0xE0 {
                extended = true;
                continue;
            }

            let pressed = (scancode & 0x80) == 0;
            let base = scancode & 0x7F;
            let mut ev_mods = mods;
            if extended {
                ev_mods |= KeyModifiers::EXTENDED;
            }
            extended = false;

            match base {
                0x2A | 0x36 => {
                    mods.set(KeyModifiers::SHIFT, pressed);
                    continue;
                }
                0x1D => {
                    mods.set(KeyModifiers::CTRL, pressed);
                    continue;
                }
                0x38 => {
                    mods.set(KeyModifiers::ALT, pressed);
                    continue;
                }
                0x3A if pressed => {
                    mods.toggle(KeyModifiers::CAPS_LOCK);
                    continue;
                }
                _ => {}
            }

            let codepoint = if ev_mods.contains(KeyModifiers::EXTENDED) {
                0
            } else {
                decode_set1(
                    base,
                    mods.contains(KeyModifiers::SHIFT),
                    mods.contains(KeyModifiers::CAPS_LOCK),
                )
            };
            let key_ev = KeyEventPayload {
                scancode: u16::from(base),
                modifiers: ev_mods,
                codepoint,
                pressed: u8::from(pressed),
                _reserved: [0; 7],
            };

            let seq = key_out.next_seq();
            if let Ok(msg) = key_ev.to_msg_slot(seq) {
                match key_out.try_push(msg) {
                    Ok(()) => emitted = true,
                    Err(AbiError::BufferFull) => {}
                    Err(_) => {}
                }
            }
        }

        if emitted {
            client.mark_notify(1);
            let _ = client.flush_notifications();
        }

        let _ = node_loop.wait_or_poll(&client, wait_mask, u64::MAX, || irq_in.available() > 0);
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("kbd-ps2 panic");
    loop {
        core::hint::spin_loop();
    }
}
