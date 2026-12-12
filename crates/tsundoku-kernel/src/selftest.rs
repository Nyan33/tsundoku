//! Ring 0 self-test suite executed under `feature = "self-test"` for the QEMU oracle.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use x86_64::VirtAddr;
use x86_64::structures::paging::{PageTableFlags, PhysFrame, Size4KiB};

use crate::arch::current::{apic, idt};
use crate::hal::{self, QemuExitCode};
use crate::mm::{pmm, vmm};

pub fn run_all() -> ! {
    crate::klog!("TEST", "Starting M1 Ring 0 self-test suite...");

    test_pmm();
    test_vmm();
    test_idt_bp();
    test_heap_alloc();
    test_apic_timer();

    crate::kprintln!("[TEST] ALL PASSED");
    hal::exit_qemu(QemuExitCode::Success);
}

fn test_pmm() {
    const COUNT: usize = 1000;
    let mut frames: Vec<PhysFrame<Size4KiB>> = Vec::with_capacity(COUNT);
    let before = pmm::stats().expect("PMM initialized").free_frames;

    for _ in 0..COUNT {
        let frame = pmm::alloc_frame().expect("PMM alloc_frame failed during 1000-page test");
        let meta = pmm::meta(frame).expect("allocated frame has FrameMeta");
        assert_eq!(meta.flags, pmm::FRAME_KERNEL);
        assert_eq!(meta.pin_count, 0);
        for prev in &frames {
            assert_ne!(*prev, frame, "PMM allocated duplicate physical frame");
        }
        frames.push(frame);
    }

    let mid = pmm::stats().expect("PMM stats").free_frames;
    assert_eq!(mid, before - COUNT);

    for &frame in &frames {
        pmm::dealloc_frame(frame).expect("PMM dealloc_frame failed");
        let meta = pmm::meta(frame).expect("freed frame has FrameMeta");
        assert_eq!(meta.flags, pmm::FRAME_FREE);
    }

    let after = pmm::stats().expect("PMM stats").free_frames;
    assert_eq!(after, before);
    crate::kprintln!("[TEST] PASS: pmm");
}

fn test_vmm() {
    const TEST_VADDR: u64 = 0xffff_d000_0000_0000;
    const MAGIC: u64 = 0xDEAD_BEEF_CAFE_BABE;

    let virt = VirtAddr::new(TEST_VADDR);
    assert!(vmm::translate(virt).is_none(), "test address should start unmapped");

    let frame = pmm::alloc_frame().expect("PMM alloc_frame for VMM test");
    let flags =
        PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
    vmm::map_page(virt, frame, flags).expect("VMM map_page failed");

    assert_eq!(vmm::translate(virt), Some(frame.start_address()));

    let ptr = virt.as_mut_ptr::<u64>();
    // SAFETY: `virt` was just mapped exclusively to `frame` with PRESENT | WRITABLE.
    unsafe {
        ptr.write_volatile(MAGIC);
        let read_back = ptr.read_volatile();
        assert_eq!(read_back, MAGIC);
    }

    let unmapped = vmm::unmap_page(virt).expect("VMM unmap_page failed");
    assert_eq!(unmapped, frame);
    assert!(vmm::translate(virt).is_none(), "test address should be unmapped after unmap");

    pmm::dealloc_frame(frame).expect("PMM dealloc_frame for VMM test");
    crate::kprintln!("[TEST] PASS: vmm");
}

fn test_idt_bp() {
    idt::BREAKPOINT_HIT.store(false, Ordering::SeqCst);
    hal::breakpoint();
    assert!(
        idt::BREAKPOINT_HIT.load(Ordering::SeqCst),
        "IDT #BP handler was not triggered"
    );
    crate::kprintln!("[TEST] PASS: idt_bp");
}

fn test_heap_alloc() {
    let mut vec = Vec::with_capacity(512);
    for i in 0..512u64 {
        vec.push(i);
    }
    let sum: u64 = vec.iter().sum();
    assert_eq!(sum, 512 * 511 / 2);

    let mut map = BTreeMap::new();
    for i in 0..16u64 {
        map.insert(i, format!("hon-node-{i}"));
    }
    assert_eq!(map.get(&7).map(String::as_str), Some("hon-node-7"));
    crate::kprintln!("[TEST] PASS: heap_alloc");
}

fn test_apic_timer() {
    let start_ticks = apic::ticks();
    let tsc_deadline = hal::read_tsc().saturating_add(20_000_000_000);

    hal::enable_interrupts();
    while apic::ticks() < start_ticks.saturating_add(2) {
        if hal::read_tsc() > tsc_deadline {
            hal::disable_interrupts();
            panic!("LAPIC timer did not fire within TSC deadline");
        }
        hal::halt();
    }
    hal::disable_interrupts();

    crate::kprintln!("[TEST] PASS: apic_timer");
}
