//! Ring 0 (M1) and Ring 3 3-node graph (M2) self-test suite for the QEMU oracle.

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
use crate::{BootFramebuffer, BootGraph, ipc, sched};

pub fn run_all(graph: Option<BootGraph>, primary_fb: Option<BootFramebuffer>) -> ! {
    crate::klog!("TEST", "Starting Ring 0 (M1) self-test suite...");

    test_pmm();
    test_vmm();
    test_idt_bp();
    test_heap_alloc();
    test_apic_timer();

    if let Some(graph) = graph {
        crate::klog!("TEST", "Starting M2 Ring 3 3-node graph integration tests...");
        test_m2_ring3_graph(graph, primary_fb);
    }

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
    assert!(
        vmm::translate(virt).is_none(),
        "test address should start unmapped"
    );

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
    assert!(
        vmm::translate(virt).is_none(),
        "test address should be unmapped after unmap"
    );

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

fn wait_ticks(delta: u64) {
    let target = apic::ticks().saturating_add(delta);
    while apic::ticks() < target {
        sched::yield_now();
        hal::halt();
    }
}

fn test_m2_ring3_graph(graph: BootGraph, primary_fb: Option<BootFramebuffer>) {
    // Enable preemptive Ring 3 scheduling and let Shisho / all nodes initialize.
    sched::set_active(true);
    hal::enable_interrupts();

    if graph.shisho_managed {
        let shisho_start = apic::ticks();
        while !ipc::ORACLE_SHISHO_READY.load(Ordering::SeqCst) {
            if apic::ticks() - shisho_start > 400 {
                panic!("Timed out waiting for Shisho to parse boot.satsu.toml and wire boot graph");
            }
            sched::yield_now();
            hal::halt();
        }
        crate::kprintln!("[TEST] PASS: m4_shisho_boot_satsu");
    }

    // Wait up to 300 ticks (3 seconds) for `router-demo` to verify `sys_sync` TimedOut
    // and for `fault-probe` (if loaded) to be killed on unauthorized I/O port `#GP`.
    let start = apic::ticks();
    while !ipc::ORACLE_TIMEOUT_VERIFIED.load(Ordering::SeqCst) {
        if apic::ticks() - start > 400 {
            panic!("Timed out waiting for Ring 3 sys_sync TimedOut verification");
        }
        sched::yield_now();
        hal::halt();
    }
    crate::kprintln!("[TEST] PASS: m2_sys_sync_timeout");

    let fault_probe_node = graph
        .fault_probe_node
        .or_else(|| sched::find_node_by_name("fault-probe"));
    if let Some(fault_node) = fault_probe_node {
        let fault_start = apic::ticks();
        while !sched::is_node_dead(fault_node) || idt::USER_FAULT_KILLS.load(Ordering::SeqCst) == 0
        {
            if apic::ticks() - fault_start > 200 {
                panic!("fault-probe was not killed on unauthorized Ring 3 I/O port access");
            }
            sched::yield_now();
            hal::halt();
        }
        crate::kprintln!("[TEST] PASS: m2_ioport_isolation");
    }

    // Inject PS/2 Set 1 scancodes for "tsundoku\n" via IRQ1 PortRing into Ring 3 `kbd-ps2`.
    // t=0x14, s=0x1F, u=0x16, n=0x31, d=0x20, o=0x18, k=0x25, u=0x16, Enter=0x1C
    const SCANCODES: &[u8] = &[0x14, 0x1F, 0x16, 0x31, 0x20, 0x18, 0x25, 0x16, 0x1C];
    for &sc in SCANCODES {
        ipc::deliver_irq(1, Some(sc));
        // Release scancode (`sc | 0x80`)
        ipc::deliver_irq(1, Some(sc | 0x80));
        wait_ticks(1);
    }

    // Wait up to 300 ticks (3 seconds) for `kbd-ps2` -> `router-demo` -> `fb-console` pipeline.
    let pipe_start = apic::ticks();
    while !ipc::ORACLE_FB_LINE_VERIFIED.load(Ordering::SeqCst) {
        if apic::ticks() - pipe_start > 300 {
            panic!("Timed out waiting for Ring 3 3-node pipeline to render 'tsundoku'");
        }
        sched::yield_now();
        hal::halt();
    }

    // Verify linear framebuffer actually contains non-zero rendered pixels from `fb-console`.
    if let Some(fb) = primary_fb {
        let fb_ptr = fb.hhdm_vaddr as *const u32;
        let sample_pixels = ((fb.width as usize) * (fb.height as usize).min(64)).min(1280 * 64);
        let mut non_zero = 0usize;
        for i in 0..sample_pixels {
            // SAFETY: Limine LFB is mapped in HHDM for `fb.size` bytes.
            if unsafe { fb_ptr.add(i).read_volatile() } != 0 {
                non_zero += 1;
            }
        }
        assert!(
            non_zero > 100,
            "fb-console did not draw visible pixels into Limine framebuffer (non_zero={non_zero})"
        );
        crate::klog!(
            "TEST",
            "Verified Limine LFB non-zero glyph pixels in top band: {}",
            non_zero
        );
    }

    // M3 Zero-Copy 64 KiB banner transfer + ping-pong ownership return verification.
    let zc_start = apic::ticks();
    while !ipc::ORACLE_ZC_TRANSFER_VERIFIED.load(Ordering::SeqCst)
        || !ipc::ORACLE_PINGPONG_VERIFIED.load(Ordering::SeqCst)
    {
        if apic::ticks() - zc_start > 300 {
            panic!("Timed out waiting for M3 Zero-Copy PAGE_TRANSFER ping-pong");
        }
        sched::yield_now();
        hal::halt();
    }
    let pages_moved = ipc::TOTAL_PAGES_TRANSFERRED.load(Ordering::Relaxed);
    assert!(
        pages_moved >= 32,
        "Expected >= 32 moved pages (16 fwd + 16 return), got {pages_moved}"
    );
    crate::klog!(
        "TEST",
        "Zero-Copy MMU Move verified ({} total 4 KiB pages moved with 0 kernel memcpy)",
        pages_moved
    );
    crate::kprintln!("[TEST] PASS: m3_zerocopy_pingpong");

    // M3 fail-fast negative test: `uam-probe` must be killed on #PF on sender use-after-move,
    // its remaining 16 unmoved pages reclaimed, and all 16 moved pages intact at `fb-console`.
    let uam_probe_node = graph
        .uam_probe_node
        .or_else(|| sched::find_node_by_name("uam-probe"));
    if let Some(uam_node) = uam_probe_node {
        let uam_start = apic::ticks();
        while !sched::is_node_dead(uam_node)
            || !ipc::ORACLE_UAM_RECEIVER_INTACT.load(Ordering::SeqCst)
        {
            if apic::ticks() - uam_start > 300 {
                panic!(
                    "Timed out waiting for M3 uam-probe #PF kill (dead={}) and receiver integrity (intact={})",
                    sched::is_node_dead(uam_node),
                    ipc::ORACLE_UAM_RECEIVER_INTACT.load(Ordering::SeqCst)
                );
            }
            sched::yield_now();
            hal::halt();
        }
        let reclaimed = ipc::ORACLE_UAM_RECLAIMED_FRAMES.load(Ordering::SeqCst);
        let expected_reclaimed = (tsundoku_abi::DEFAULT_USER_ARENA_PAGES - 16) as u32;
        assert_eq!(
            reclaimed, expected_reclaimed,
            "Expected exactly {expected_reclaimed} remaining owned frames reclaimed from dead uam-probe, got {reclaimed}"
        );
        crate::kprintln!("[TEST] PASS: m3_use_after_move_pf");
    }

    if graph.shisho_managed {
        let m4_start = apic::ticks();
        while !ipc::ORACLE_HOTSWAP_OK.load(Ordering::SeqCst)
            || !ipc::ORACLE_KAGAMI_OK.load(Ordering::SeqCst)
        {
            if apic::ticks() - m4_start > 500 {
                panic!(
                    "Timed out waiting for M4 Shisho tests (hotswap={}, kagami={})",
                    ipc::ORACLE_HOTSWAP_OK.load(Ordering::SeqCst),
                    ipc::ORACLE_KAGAMI_OK.load(Ordering::SeqCst)
                );
            }
            sched::yield_now();
            hal::halt();
        }
        crate::kprintln!("[TEST] PASS: m4_hotswap_5phase");
        crate::kprintln!("[TEST] PASS: m4_kagami_wiretap_replay");

        let m5_start = apic::ticks();
        while !ipc::ORACLE_M5_PCI_OK.load(Ordering::SeqCst)
            || !ipc::ORACLE_M5_SUBTREE_DENIED_OK.load(Ordering::SeqCst)
            || !ipc::ORACLE_M5_FSDELTA_OK.load(Ordering::SeqCst)
            || !ipc::ORACLE_M5_BUNKOFS_256K_OK.load(Ordering::SeqCst)
        {
            if apic::ticks() - m5_start > 1000 {
                panic!(
                    "Timed out waiting for M5 storage tests (pci={}, subtree={}, fsdelta={}, persist256k={})",
                    ipc::ORACLE_M5_PCI_OK.load(Ordering::SeqCst),
                    ipc::ORACLE_M5_SUBTREE_DENIED_OK.load(Ordering::SeqCst),
                    ipc::ORACLE_M5_FSDELTA_OK.load(Ordering::SeqCst),
                    ipc::ORACLE_M5_BUNKOFS_256K_OK.load(Ordering::SeqCst),
                );
            }
            sched::yield_now();
            hal::halt();
        }
        crate::kprintln!("[TEST] PASS: m5_pci_virtio_blk");
        crate::kprintln!("[TEST] PASS: m5_bunkofs_subtree_cap");
        crate::kprintln!("[TEST] PASS: m5_bunkofs_fsdelta");
        crate::kprintln!("[TEST] PASS: m5_bunkofs_256k_persist");

        let m6_start = apic::ticks();
        while !ipc::ORACLE_M6_YOMI_SCRIPT_OK.load(Ordering::SeqCst)
            || !ipc::ORACLE_M6_YOMI_PATCHBAY_OK.load(Ordering::SeqCst)
        {
            if apic::ticks() - m6_start > 800 {
                panic!(
                    "Timed out waiting for M6 Yomi tests (script={}, patchbay={})",
                    ipc::ORACLE_M6_YOMI_SCRIPT_OK.load(Ordering::SeqCst),
                    ipc::ORACLE_M6_YOMI_PATCHBAY_OK.load(Ordering::SeqCst),
                );
            }
            sched::yield_now();
            hal::halt();
        }
        crate::kprintln!("[TEST] PASS: m6_yomi_script");
        crate::kprintln!("[TEST] PASS: m6_yomi_patchbay");

        let m7_start = apic::ticks();
        while !ipc::ORACLE_M7_FUDE_OK.load(Ordering::SeqCst) {
            if apic::ticks() - m7_start > 800 {
                panic!("Timed out waiting for M7 Fude editor save/exit test");
            }
            sched::yield_now();
            hal::halt();
        }
        crate::kprintln!("[TEST] PASS: m7_fude_editor");

        let m8_start = apic::ticks();
        while !ipc::ORACLE_M8_NET_DHCP_OK.load(Ordering::SeqCst)
            || !ipc::ORACLE_M8_NET_PING_OK.load(Ordering::SeqCst)
        {
            if apic::ticks() - m8_start > 1000 {
                panic!(
                    "Timed out waiting for M8 VirtIO-Net + smoltcp tests (dhcp={}, ping={})",
                    ipc::ORACLE_M8_NET_DHCP_OK.load(Ordering::SeqCst),
                    ipc::ORACLE_M8_NET_PING_OK.load(Ordering::SeqCst),
                );
            }
            sched::yield_now();
            hal::halt();
        }
        crate::kprintln!("[TEST] PASS: m8_net_virtio_dhcp_ping");

        let online_cpus = crate::arch::current::smp::online_cpus();
        let ap_ticks = sched::ap_user_ticks();
        let ipi_flushes = crate::mm::tlb::ipi_shootdowns();
        assert!(
            online_cpus >= 2,
            "SMP expected >= 2 online CPUs, got {online_cpus}"
        );
        assert!(
            ap_ticks > 0,
            "SMP expected AP cores to execute Ring 3 nodes (ap_user_ticks={ap_ticks})"
        );
        crate::kprintln!(
            "[TEST] SMP verified: online_cpus={}, ap_user_ticks={}, ipi_tlb_shootdowns={}",
            online_cpus,
            ap_ticks,
            ipi_flushes
        );
        crate::kprintln!("[TEST] PASS: m7_5_smp_multicore");
    }

    sched::set_active(false);
    hal::disable_interrupts();
    crate::kprintln!("[TEST] PASS: m2_ring3_pipeline");
}
