//! QEMU `isa-debug-exit` port (`0xf4`) integration for deterministic oracle runs.

use x86_64::instructions::port::PortWriteOnly;

#[allow(dead_code)]
const ISA_DEBUG_EXIT_PORT: u16 = 0xF4;

/// Exit status written to QEMU `isa-debug-exit`.
///
/// QEMU exits with `(value << 1) | 1`, so `0x10` becomes `33` and `0x11` becomes `35`.
#[repr(u32)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub enum QemuExitCode {
    Success = 0x10,
    Failed = 0x11,
}

/// Terminates QEMU via `isa-debug-exit`, or halts forever on bare hardware.
#[allow(dead_code)]
pub fn exit_qemu(code: QemuExitCode) -> ! {
    super::disable_interrupts();
    // SAFETY: Port 0xF4 is configured as QEMU `isa-debug-exit` (iobase=0xf4, iosize=0x04).
    unsafe {
        PortWriteOnly::<u32>::new(ISA_DEBUG_EXIT_PORT).write(code as u32);
    }
    super::hcf();
}
