//! Batch TLB invalidation engine with hardware `PCID`/`INVPCID` and `active_cpus_mask` tracking.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use spin::Mutex;
use x86_64::VirtAddr;
use x86_64::instructions::tlb;
use x86_64::registers::control::Cr3;

use crate::arch::current::{apic, idt, smp};
use crate::mm::vmm;

/// Maximum individual page addresses recorded before falling back to a single-context flush.
const MAX_BATCH_ADDRS: usize = 64;

static HAS_INVPCID: AtomicBool = AtomicBool::new(false);
static TOTAL_BATCH_FLUSHES: AtomicU64 = AtomicU64::new(0);
static TOTAL_PAGES_FLUSHED: AtomicU64 = AtomicU64::new(0);
static TOTAL_IPI_SHOOTDOWNS: AtomicU64 = AtomicU64::new(0);
static SHOOTDOWN_ACKS: AtomicUsize = AtomicUsize::new(0);
static SHOOTDOWN_LOCK: Mutex<()> = Mutex::new(());

#[repr(C)]
struct InvpcidDesc {
    pcid: u64,
    addr: u64,
}

/// Probes CPUID leaf 7, subleaf 0, EBX bit 10 for hardware `INVPCID` support.
pub fn init() -> bool {
    let max_leaf = core::arch::x86_64::__cpuid(0).eax;
    let supported = if max_leaf >= 7 {
        let leaf7 = core::arch::x86_64::__cpuid_count(7, 0);
        (leaf7.ebx & (1 << 10)) != 0
    } else {
        false
    };
    HAS_INVPCID.store(supported, Ordering::Release);
    supported
}

#[allow(dead_code)]
pub fn has_invpcid() -> bool {
    HAS_INVPCID.load(Ordering::Acquire)
}

#[allow(dead_code)]
pub fn stats() -> (u64, u64) {
    (
        TOTAL_BATCH_FLUSHES.load(Ordering::Relaxed),
        TOTAL_PAGES_FLUSHED.load(Ordering::Relaxed),
    )
}

/// Accumulates virtual page addresses modified during a batch of `PAGE_TRANSFER` operations.
pub struct TlbBatch {
    addrs: [u64; MAX_BATCH_ADDRS],
    len: usize,
    overflowed: bool,
}

impl TlbBatch {
    pub const fn new() -> Self {
        Self {
            addrs: [0u64; MAX_BATCH_ADDRS],
            len: 0,
            overflowed: false,
        }
    }

    pub fn push(&mut self, vaddr: u64) {
        if self.len < MAX_BATCH_ADDRS {
            self.addrs[self.len] = vaddr;
            self.len += 1;
        } else {
            self.overflowed = true;
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0 && !self.overflowed
    }
}

/// Invoked on remote CPUs by `TLB_SHOOTDOWN_VECTOR` IPI to flush stale non-global TLB entries.
pub fn handle_shootdown_ipi() {
    let (frame, flags) = Cr3::read();
    // SAFETY: Reloading current CR3 flushes all non-global user TLB entries on this core.
    unsafe {
        Cr3::write(frame, flags);
    }
    SHOOTDOWN_ACKS.fetch_add(1, Ordering::Release);
}

#[allow(dead_code)]
pub fn ipi_shootdowns() -> u64 {
    TOTAL_IPI_SHOOTDOWNS.load(Ordering::Relaxed)
}

/// Executes a single batched TLB invalidation for `pcid` if `active_cpus_mask != 0`,
/// issuing an SMP IPI shootdown whenever another online CPU has this address space active.
pub fn flush_batch(pcid: u16, active_cpus_mask: u64, batch: &TlbBatch) {
    if batch.is_empty() || active_cpus_mask == 0 {
        return;
    }

    TOTAL_BATCH_FLUSHES.fetch_add(1, Ordering::Relaxed);
    TOTAL_PAGES_FLUSHED.fetch_add(batch.len as u64, Ordering::Relaxed);

    let my_cpu = smp::current_cpu_idx();
    let remote_mask = active_cpus_mask & !(1u64 << my_cpu);
    let online = smp::online_cpus();

    let use_invpcid = HAS_INVPCID.load(Ordering::Acquire) && vmm::pcid_enabled() && pcid != 0;

    if (active_cpus_mask & (1u64 << my_cpu)) != 0 {
        if use_invpcid {
            if batch.overflowed || batch.len > 16 {
                // Type 1: Single-context invalidation for `pcid`.
                invpcid(1, pcid, 0);
            } else {
                // Type 0: Individual-address invalidation scoped to `pcid`.
                for &addr in &batch.addrs[..batch.len] {
                    invpcid(0, pcid, addr);
                }
            }
        } else if batch.overflowed || batch.len > 32 {
            // Reload CR3 to flush non-global TLB entries on this CPU.
            let (frame, flags) = Cr3::read();
            // SAFETY: Reloading the currently active CR3 value only flushes TLB.
            unsafe {
                Cr3::write(frame, flags);
            }
        } else {
            for &addr in &batch.addrs[..batch.len] {
                tlb::flush(VirtAddr::new(addr));
            }
        }
    }

    if remote_mask != 0 && online > 1 {
        if let Some(_guard) = SHOOTDOWN_LOCK.try_lock() {
            let expected = online.saturating_sub(1);
            SHOOTDOWN_ACKS.store(0, Ordering::Release);
            apic::send_ipi_all_excluding_self(idt::TLB_SHOOTDOWN_VECTOR);
            TOTAL_IPI_SHOOTDOWNS.fetch_add(1, Ordering::Relaxed);
            for _ in 0..500_000u32 {
                if SHOOTDOWN_ACKS.load(Ordering::Acquire) >= expected {
                    break;
                }
                core::hint::spin_loop();
            }
        }
    }
}

#[inline]
fn invpcid(inv_type: u64, pcid: u16, addr: u64) {
    let desc = InvpcidDesc {
        pcid: u64::from(pcid & 0x0FFF),
        addr,
    };
    // SAFETY: Caller verified CPUID `INVPCID` support and valid 12-bit PCID.
    unsafe {
        core::arch::asm!(
            "invpcid {ty}, [{desc}]",
            ty = in(reg) inv_type,
            desc = in(reg) &desc,
            options(nostack, preserves_flags),
        );
    }
}
