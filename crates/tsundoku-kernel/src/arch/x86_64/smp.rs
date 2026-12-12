//! Multi-core x86_64 SMP bootstrap via `Limine MpRequest` and per-CPU LAPIC ID mapping.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

use limine::mp::Cpu;
use limine::response::MpResponse;

use super::{apic, gdt, idt, syscall};
use crate::mm::vmm;

/// Maximum number of x86_64 logical CPUs supported by `Hon` static per-CPU tables.
pub const MAX_CPUS: usize = 8;

const UNMAPPED_CPU: u8 = 0xFF;
const AP_STACK_SIZE: usize = 32 * 1024;

#[repr(C, align(16))]
struct ApStack([u8; AP_STACK_SIZE]);

/// Permanent `.bss` idle stacks for Application Processors so reclaiming Limine
/// `BOOTLOADER_RECLAIMABLE` memory can never clobber an AP's Ring 0 stack.
static mut AP_IDLE_STACKS: [ApStack; MAX_CPUS] = [const { ApStack([0; AP_STACK_SIZE]) }; MAX_CPUS];

static ONLINE_CPUS: AtomicUsize = AtomicUsize::new(1);
static SMP_READY: AtomicBool = AtomicBool::new(false);
static LAPIC_TO_CPU: [AtomicU8; 256] = [const { AtomicU8::new(UNMAPPED_CPU) }; 256];

/// Registers the Bootstrap Processor (CPU 0) LAPIC ID in the fast lookup table.
pub fn init_bsp(bsp_lapic_id: u32) {
    if (bsp_lapic_id as usize) < LAPIC_TO_CPU.len() {
        LAPIC_TO_CPU[bsp_lapic_id as usize].store(0, Ordering::Release);
    }
    ONLINE_CPUS.store(1, Ordering::Release);
}

/// Returns the current CPU's dense index (`0` for BSP, `1..MAX_CPUS` for APs) in O(1).
#[inline]
pub fn current_cpu_idx() -> usize {
    let lapic_id = apic::current_lapic_id() as usize;
    let mapped = LAPIC_TO_CPU[lapic_id].load(Ordering::Acquire);
    if mapped == UNMAPPED_CPU {
        0
    } else {
        (mapped as usize).min(MAX_CPUS - 1)
    }
}

/// Returns the number of x86_64 CPUs currently online in the SMP scheduler.
#[inline]
pub fn online_cpus() -> usize {
    ONLINE_CPUS.load(Ordering::Acquire)
}

/// Starts all Application Processors (APs) discovered by Limine's `MpRequest`.
pub fn start_aps(mp: &MpResponse) -> usize {
    let bsp_lapic = mp.bsp_lapic_id();
    init_bsp(bsp_lapic);

    let mut next_idx: usize = 1;
    for cpu in mp.cpus() {
        if cpu.lapic_id == bsp_lapic {
            continue;
        }
        if next_idx >= MAX_CPUS {
            break;
        }
        if (cpu.lapic_id as usize) < LAPIC_TO_CPU.len() {
            LAPIC_TO_CPU[cpu.lapic_id as usize].store(next_idx as u8, Ordering::Release);
        }
        next_idx += 1;
    }

    let expected = next_idx;
    if expected <= 1 {
        SMP_READY.store(true, Ordering::Release);
        return 1;
    }

    for cpu in mp.cpus() {
        if cpu.lapic_id == bsp_lapic {
            continue;
        }
        if (cpu.lapic_id as usize) < LAPIC_TO_CPU.len()
            && LAPIC_TO_CPU[cpu.lapic_id as usize].load(Ordering::Acquire) != UNMAPPED_CPU
        {
            cpu.goto_address.write(ap_entry);
        }
    }

    // Wait for all APs to switch onto permanent `.bss` stacks & kernel CR3 before reclaiming memory.
    for _ in 0..80_000_000u32 {
        if ONLINE_CPUS.load(Ordering::Acquire) >= expected {
            break;
        }
        core::hint::spin_loop();
    }
    SMP_READY.store(true, Ordering::Release);
    ONLINE_CPUS.load(Ordering::Acquire)
}

/// Entry point invoked by Limine on each Application Processor (AP).
/// Immediately pivots off Limine's temporary bootloader stack onto our permanent `.bss` stack.
unsafe extern "C" fn ap_entry(cpu: &Cpu) -> ! {
    super::disable_interrupts();
    let cpu_idx = if (cpu.lapic_id as usize) < LAPIC_TO_CPU.len() {
        let mapped = LAPIC_TO_CPU[cpu.lapic_id as usize].load(Ordering::Acquire);
        if mapped == UNMAPPED_CPU {
            1
        } else {
            (mapped as usize).min(MAX_CPUS - 1)
        }
    } else {
        1
    };

    // SAFETY: Taking the raw address of static `.bss` array entry owned exclusively by this AP.
    let stack_base = unsafe { (&raw const AP_IDLE_STACKS[cpu_idx]) as u64 };
    let stack_top = (stack_base + AP_STACK_SIZE as u64) & !0xF;

    // SAFETY: `AP_IDLE_STACKS[cpu_idx]` is exclusively owned by this AP and 16-byte aligned.
    unsafe {
        asm!(
            "mov rsp, {stack}",
            "xor rbp, rbp",
            "mov rdi, {idx}",
            "call {entry}",
            stack = in(reg) stack_top,
            idx = in(reg) cpu_idx,
            entry = sym ap_rust_entry,
            options(noreturn),
        );
    }
}

extern "C" fn ap_rust_entry(cpu_idx: usize) -> ! {
    super::init_fpu_sse();
    vmm::switch_to_kernel_space();
    gdt::init_cpu(cpu_idx);
    idt::load_for_ap();
    syscall::init_cpu(cpu_idx);
    apic::init_ap();
    crate::sched::init_ap_idle(cpu_idx);

    ONLINE_CPUS.fetch_add(1, Ordering::Release);

    while !SMP_READY.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }

    super::enable_interrupts();
    loop {
        super::halt();
    }
}
