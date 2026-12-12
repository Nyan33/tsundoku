//! x86_64 architecture support (COM1 serial, GDT/TSS+IOPB, IDT, APIC/IOAPIC, SYSCALL, debug exit).

pub mod apic;
pub mod cpuid;
pub mod debug_exit;
pub mod gdt;
pub mod idt;
pub mod ioport;
pub mod pci;
pub mod rng;
pub mod rtc;
pub mod serial;
pub mod smp;
pub mod syscall;

use x86_64::registers::control::{Cr0, Cr0Flags, Cr4, Cr4Flags};

/// Enables x86_64 FPU/SSE instructions (`FXSAVE`/`FXRSTOR`, XMM registers) for Ring 0 & Ring 3.
pub fn init_fpu_sse() {
    // SAFETY: Standard x86_64 SSE enable sequence (clear EM/TS, set MP, set OSFXSR/OSXMMEXCPT).
    unsafe {
        Cr0::update(|flags| {
            flags.remove(Cr0Flags::EMULATE_COPROCESSOR | Cr0Flags::TASK_SWITCHED);
            flags.insert(Cr0Flags::MONITOR_COPROCESSOR);
        });
        Cr4::update(|flags| {
            flags.insert(Cr4Flags::OSFXSR | Cr4Flags::OSXMMEXCPT_ENABLE);
        });
    }
}

#[inline]
pub fn disable_interrupts() {
    x86_64::instructions::interrupts::disable();
}

#[inline]
pub fn enable_interrupts() {
    x86_64::instructions::interrupts::enable();
}

#[inline]
pub fn without_interrupts<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    x86_64::instructions::interrupts::without_interrupts(f)
}

#[inline]
pub fn halt() {
    x86_64::instructions::hlt();
}

#[allow(dead_code)]
pub fn hcf() -> ! {
    disable_interrupts();
    loop {
        halt();
    }
}

#[allow(dead_code)]
#[inline]
pub fn breakpoint() {
    x86_64::instructions::interrupts::int3();
}

#[inline]
pub fn read_rsp() -> u64 {
    let rsp: u64;
    // SAFETY: Reading the current stack pointer register has no side effects.
    unsafe {
        core::arch::asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack, preserves_flags));
    }
    rsp
}

#[inline]
pub fn read_tsc() -> u64 {
    // SAFETY: `rdtsc` is always available on x86_64.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Returns `true` if CPUID leaf 1 reports hardware PCID support (ECX bit 17).
pub fn cpuid_has_pcid() -> bool {
    let res = core::arch::x86_64::__cpuid(1);
    (res.ecx & (1 << 17)) != 0
}
