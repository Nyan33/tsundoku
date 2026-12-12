//! Legacy 8259 PIC shutdown, Local APIC initialization, and PIT-calibrated timer.

use core::sync::atomic::{AtomicU64, Ordering};

use x86_64::PhysAddr;
use x86_64::instructions::port::Port;
use x86_64::registers::model_specific::Msr;

use super::idt::{IRQ1_VECTOR, LAPIC_SPURIOUS_VECTOR, LAPIC_TIMER_VECTOR, TIMER_TICKS};
use crate::hal;
use crate::mm::vmm;

const IA32_APIC_BASE_MSR: u32 = 0x1B;
const APIC_BASE_ENABLE: u64 = 1 << 11;
const APIC_BASE_ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;

const REG_ID: u32 = 0x020;
const REG_TPR: u32 = 0x080;
const REG_EOI: u32 = 0x0B0;
const REG_SVR: u32 = 0x0F0;
const REG_ICR_LOW: u32 = 0x300;
const REG_ICR_HIGH: u32 = 0x310;
const REG_LVT_TIMER: u32 = 0x320;
const REG_TIMER_INIT_CNT: u32 = 0x380;
const REG_TIMER_CURR_CNT: u32 = 0x390;
const REG_TIMER_DIVIDE: u32 = 0x3E0;

const SVR_ENABLE: u32 = 1 << 8;
const ICR_DELIVERY_PENDING: u32 = 1 << 12;
const ICR_LEVEL_ASSERT: u32 = 1 << 14;
const ICR_DEST_ALL_EXCL_SELF: u32 = 0b11 << 18;
const LVT_MASKED: u32 = 1 << 16;
const LVT_PERIODIC: u32 = 1 << 17;
const TIMER_DIV_16: u32 = 0x3;

const PIT_TICKS_10MS: u16 = 11_932; // 1.193182 MHz * 0.01s
const DEFAULT_FALLBACK_TICKS: u32 = 100_000;
const IOAPIC_DEFAULT_PHYS: u64 = 0xFEC0_0000;

static LAPIC_VIRT_BASE: AtomicU64 = AtomicU64::new(0);
static IOAPIC_VIRT_BASE: AtomicU64 = AtomicU64::new(0);
static CALIBRATED_TSC_MHZ: AtomicU64 = AtomicU64::new(0);
static CALIBRATED_TICKS_10MS: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(DEFAULT_FALLBACK_TICKS);

#[derive(Copy, Clone, Debug)]
pub struct ApicInfo {
    pub phys_base: u64,
    pub virt_base: u64,
    pub ticks_per_10ms: u32,
    pub timer_hz: u64,
    pub tsc_mhz: u64,
}

/// Disables the legacy 8259 PIC, maps Local APIC MMIO, and starts a 100 Hz periodic timer.
pub fn init() -> Result<ApicInfo, &'static str> {
    disable_legacy_pic();

    let mut msr = Msr::new(IA32_APIC_BASE_MSR);
    // SAFETY: Reading `IA32_APIC_BASE` MSR on x86_64.
    let mut apic_msr = unsafe { msr.read() };
    if (apic_msr & APIC_BASE_ENABLE) == 0 {
        apic_msr |= APIC_BASE_ENABLE;
        // SAFETY: Setting global APIC enable bit in `IA32_APIC_BASE`.
        unsafe {
            msr.write(apic_msr);
        }
    }

    let phys_base = apic_msr & APIC_BASE_ADDR_MASK;
    let virt_base = vmm::map_mmio_page(PhysAddr::new(phys_base))?.as_u64();
    LAPIC_VIRT_BASE.store(virt_base, Ordering::Release);

    // Accept all interrupt priorities and enable LAPIC with spurious vector.
    write_reg(REG_TPR, 0);
    write_reg(REG_SVR, SVR_ENABLE | u32::from(LAPIC_SPURIOUS_VECTOR));

    let (ticks_per_10ms, tsc_mhz) = calibrate_timer();
    CALIBRATED_TSC_MHZ.store(tsc_mhz, Ordering::Release);
    CALIBRATED_TICKS_10MS.store(ticks_per_10ms, Ordering::Release);

    // Configure periodic timer at 100 Hz (10 ms interval).
    write_reg(REG_TIMER_DIVIDE, TIMER_DIV_16);
    write_reg(REG_LVT_TIMER, LVT_PERIODIC | u32::from(LAPIC_TIMER_VECTOR));
    write_reg(REG_TIMER_INIT_CNT, ticks_per_10ms);

    Ok(ApicInfo {
        phys_base,
        virt_base,
        ticks_per_10ms,
        timer_hz: u64::from(ticks_per_10ms) * 100,
        tsc_mhz,
    })
}

/// Initializes an Application Processor's Local APIC and starts its 100 Hz periodic timer.
pub fn init_ap() {
    let mut msr = Msr::new(IA32_APIC_BASE_MSR);
    // SAFETY: Enabling AP's Local APIC via `IA32_APIC_BASE`.
    unsafe {
        let mut apic_msr = msr.read();
        if (apic_msr & APIC_BASE_ENABLE) == 0 {
            apic_msr |= APIC_BASE_ENABLE;
            msr.write(apic_msr);
        }
    }
    write_reg(REG_TPR, 0);
    write_reg(REG_SVR, SVR_ENABLE | u32::from(LAPIC_SPURIOUS_VECTOR));
    let ticks_per_10ms = CALIBRATED_TICKS_10MS.load(Ordering::Acquire);
    write_reg(REG_TIMER_DIVIDE, TIMER_DIV_16);
    write_reg(REG_LVT_TIMER, LVT_PERIODIC | u32::from(LAPIC_TIMER_VECTOR));
    write_reg(REG_TIMER_INIT_CNT, ticks_per_10ms);
}

/// Returns this CPU's hardware Local APIC ID (`0` before LAPIC MMIO is mapped).
#[inline]
pub fn current_lapic_id() -> u8 {
    if LAPIC_VIRT_BASE.load(Ordering::Acquire) == 0 {
        return 0;
    }
    (read_reg(REG_ID) >> 24) as u8
}

/// Broadcasts a fixed Inter-Processor Interrupt (`vector`) to all online CPUs except self.
pub fn send_ipi_all_excluding_self(vector: u8) {
    if LAPIC_VIRT_BASE.load(Ordering::Acquire) == 0 {
        return;
    }
    for _ in 0..100_000u32 {
        if (read_reg(REG_ICR_LOW) & ICR_DELIVERY_PENDING) == 0 {
            break;
        }
        core::hint::spin_loop();
    }
    write_reg(REG_ICR_HIGH, 0);
    write_reg(
        REG_ICR_LOW,
        ICR_DEST_ALL_EXCL_SELF | ICR_LEVEL_ASSERT | u32::from(vector),
    );
}

/// Signals End-of-Interrupt to the Local APIC.
#[inline]
pub fn eoi() {
    if LAPIC_VIRT_BASE.load(Ordering::Acquire) != 0 {
        write_reg(REG_EOI, 0);
    }
}

/// Returns the number of LAPIC timer ticks observed since boot (100 Hz = 10 ms per tick).
#[allow(dead_code)]
#[inline]
pub fn ticks() -> u64 {
    TIMER_TICKS.load(Ordering::Relaxed)
}

/// Returns approximate monotonic time in nanoseconds derived from the 100 Hz LAPIC timer.
#[inline]
pub fn monotonic_ns() -> u64 {
    ticks().saturating_mul(10_000_000)
}

/// Returns calibrated CPU TSC frequency in MHz.
#[inline]
pub fn tsc_mhz() -> u64 {
    CALIBRATED_TSC_MHZ.load(Ordering::Acquire)
}

/// Routes PS/2 Keyboard IRQ1 (GSI 1) through the IOAPIC to `IRQ1_VECTOR` on BSP LAPIC 0.
pub fn init_ioapic_irq1() -> Result<(), &'static str> {
    let virt = vmm::map_mmio_page(PhysAddr::new(IOAPIC_DEFAULT_PHYS))?.as_u64();
    IOAPIC_VIRT_BASE.store(virt, Ordering::Release);

    // Redirection table entry for GSI 1 lives at register indices 0x12 (low) and 0x13 (high).
    // Edge-triggered, active-high, physical destination = BSP LAPIC ID, unmasked.
    let bsp_lapic_id = u32::from(current_lapic_id());
    ioapic_write(0x13, bsp_lapic_id << 24);
    ioapic_write(0x12, u32::from(IRQ1_VECTOR));
    Ok(())
}

fn ioapic_write(reg: u32, value: u32) {
    let base = IOAPIC_VIRT_BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    let regsel = base as *mut u32;
    let iowin = (base + 0x10) as *mut u32;
    // SAFETY: `base` points to the mapped uncacheable 4 KiB IOAPIC MMIO page.
    unsafe {
        regsel.write_volatile(reg);
        iowin.write_volatile(value);
    }
}

fn disable_legacy_pic() {
    // SAFETY: Standard 8259 PIC remap (0x20/0x28) followed by full IRQ masking.
    unsafe {
        let mut master_cmd = Port::<u8>::new(0x20);
        let mut master_data = Port::<u8>::new(0x21);
        let mut slave_cmd = Port::<u8>::new(0xA0);
        let mut slave_data = Port::<u8>::new(0xA1);
        let mut wait_port = Port::<u8>::new(0x80);

        master_cmd.write(0x11);
        wait_port.write(0);
        slave_cmd.write(0x11);
        wait_port.write(0);

        master_data.write(0x20);
        wait_port.write(0);
        slave_data.write(0x28);
        wait_port.write(0);

        master_data.write(0x04);
        wait_port.write(0);
        slave_data.write(0x02);
        wait_port.write(0);

        master_data.write(0x01);
        wait_port.write(0);
        slave_data.write(0x01);
        wait_port.write(0);

        master_data.write(0xFF);
        slave_data.write(0xFF);
    }
}

fn calibrate_timer() -> (u32, u64) {
    // SAFETY: Port 0x61/0x43/0x42 PIT Channel 2 calibration gate.
    unsafe {
        let mut port61 = Port::<u8>::new(0x61);
        let mut pit_cmd = Port::<u8>::new(0x43);
        let mut pit_ch2 = Port::<u8>::new(0x42);

        // Disable speaker (bit 1) and reset gate (bit 0) before reprogramming mode 0.
        let gate = port61.read() & !0x03;
        port61.write(gate);

        // Channel 2, lobyte/hibyte, mode 0 (one-shot terminal count), binary.
        pit_cmd.write(0xB0);
        pit_ch2.write((PIT_TICKS_10MS & 0xFF) as u8);
        pit_ch2.write((PIT_TICKS_10MS >> 8) as u8);

        write_reg(REG_TIMER_DIVIDE, TIMER_DIV_16);
        write_reg(REG_LVT_TIMER, LVT_MASKED);
        write_reg(REG_TIMER_INIT_CNT, u32::MAX);

        let tsc_start = hal::read_tsc();
        // Start PIT channel 2 countdown by raising gate bit 0.
        port61.write(gate | 0x01);

        let mut spin_guard: u32 = 0;
        while (port61.read() & 0x20) == 0 {
            spin_guard = spin_guard.wrapping_add(1);
            if spin_guard > 100_000_000 {
                break;
            }
            core::hint::spin_loop();
        }
        let tsc_end = hal::read_tsc();

        // Stop LAPIC counter and read elapsed ticks.
        let remaining = read_reg(REG_TIMER_CURR_CNT);
        write_reg(REG_TIMER_INIT_CNT, 0);

        // Turn off PIT gate again.
        port61.write(gate);

        let elapsed = u32::MAX.saturating_sub(remaining);
        let calibrated = if elapsed == 0 {
            DEFAULT_FALLBACK_TICKS
        } else {
            elapsed
        };
        let tsc_mhz = tsc_end.saturating_sub(tsc_start) / 10_000;
        (calibrated, tsc_mhz)
    }
}

#[inline]
fn write_reg(offset: u32, value: u32) {
    let base = LAPIC_VIRT_BASE.load(Ordering::Acquire);
    let ptr = (base + u64::from(offset)) as *mut u32;
    // SAFETY: `base` points to the mapped uncacheable 4 KiB LAPIC MMIO page.
    unsafe {
        ptr.write_volatile(value);
    }
}

#[inline]
fn read_reg(offset: u32) -> u32 {
    let base = LAPIC_VIRT_BASE.load(Ordering::Acquire);
    let ptr = (base + u64::from(offset)) as *const u32;
    // SAFETY: `base` points to the mapped uncacheable 4 KiB LAPIC MMIO page.
    unsafe { ptr.read_volatile() }
}
