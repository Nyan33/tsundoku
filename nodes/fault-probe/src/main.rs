#![no_std]
#![no_main]

//! Isolation test probe: intentionally attempts `in al, 0x60` without `IoPortCap`.
//! The kernel must trap `#GP` and terminate ONLY this node.

use core::panic::PanicInfo;

use tsundoku_node::{ControlPage, sys_debug_log};

#[unsafe(no_mangle)]
pub extern "C" fn _start(_cp: *const ControlPage) -> ! {
    sys_debug_log("probing unauthorized in al, 0x60 (expecting Ring 3 #GP kill)");

    let _forbidden: u8;
    // SAFETY: Deliberately illegal I/O port read in Ring 3 to test TSS IOPB isolation.
    unsafe {
        core::arch::asm!(
            "in al, dx",
            in("dx") 0x60u16,
            out("al") _forbidden,
            options(nomem, nostack, preserves_flags),
        );
    }

    sys_debug_log("ERROR: unauthorized I/O port read did NOT fault!");
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
