//! x86_64 architecture support (COM1 serial, GDT/TSS, IDT, APIC, QEMU debug exit).

pub mod apic;
pub mod debug_exit;
pub mod gdt;
pub mod idt;
pub mod serial;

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
