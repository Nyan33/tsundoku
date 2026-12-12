#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

//! Tsundoku OS Ring 0 Ownership-Dataflow Kernel (`Hon`, M1 Bootstrap & HAL).

extern crate alloc;

mod arch;
mod hal;
mod mm;
#[cfg(feature = "self-test")]
mod selftest;

use core::panic::PanicInfo;

use limine::BaseRevision;
use limine::request::{
    FramebufferRequest, HhdmRequest, MemoryMapRequest, ModuleRequest, RequestsEndMarker,
    RequestsStartMarker, StackSizeRequest,
};
use spin::Once;
use tsundoku_abi::{MsgSlot, PAGE_SIZE, SYS_SYNC_NR};

#[allow(dead_code)]
struct BootSummary {
    hhdm_offset: u64,
    memmap_entries: usize,
    framebuffer_count: usize,
    primary_fb: Option<(u64, u64, u64, u16)>,
    module_count: usize,
}

static BOOT_SUMMARY: Once<BootSummary> = Once::new();

#[used]
#[unsafe(link_section = ".limine_requests_start")]
static _LIMINE_START_MARKER: RequestsStartMarker = RequestsStartMarker::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static BASE_REVISION: BaseRevision = BaseRevision::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static STACK_SIZE_REQUEST: StackSizeRequest = StackSizeRequest::new().with_size(256 * 1024);

#[used]
#[unsafe(link_section = ".limine_requests")]
static FRAMEBUFFER_REQUEST: FramebufferRequest = FramebufferRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static HHDM_REQUEST: HhdmRequest = HhdmRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static MEMORY_MAP_REQUEST: MemoryMapRequest = MemoryMapRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static MODULE_REQUEST: ModuleRequest = ModuleRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests_end")]
static _LIMINE_END_MARKER: RequestsEndMarker = RequestsEndMarker::new();

/// Kernel entry point invoked by Limine in 64-bit higher-half Long Mode.
#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    hal::disable_interrupts();
    hal::serial::init();

    klog!("HON", "Tsundoku OS (Hon) M1 booting...");

    if !BASE_REVISION.is_supported() {
        panic!("Unsupported Limine base revision");
    }

    arch::current::gdt::init();
    klog!("HAL", "64-bit GDT & TSS (IST #DF/#PF) initialized");

    arch::current::idt::init();
    klog!("HAL", "64-bit IDT loaded");

    let hhdm_offset = HHDM_REQUEST
        .get_response()
        .expect("Missing Limine HHDM response")
        .offset();
    let memmap_resp = MEMORY_MAP_REQUEST
        .get_response()
        .expect("Missing Limine MemoryMap response");
    let memmap_entries = memmap_resp.entries();

    let mut fb_count = 0usize;
    let mut primary_fb = None;
    if let Some(fb_resp) = FRAMEBUFFER_REQUEST.get_response() {
        for fb in fb_resp.framebuffers() {
            if primary_fb.is_none() {
                primary_fb = Some((fb.width(), fb.height(), fb.pitch(), fb.bpp()));
            }
            fb_count += 1;
        }
    }

    let module_count = MODULE_REQUEST
        .get_response()
        .map_or(0, |r| r.modules().len());

    BOOT_SUMMARY.call_once(|| BootSummary {
        hhdm_offset,
        memmap_entries: memmap_entries.len(),
        framebuffer_count: fb_count,
        primary_fb,
        module_count,
    });

    let pmm_initial = mm::pmm::init(memmap_entries, hhdm_offset).expect("PMM init failed");
    let pcid_enabled = mm::vmm::init(hhdm_offset);
    let pinned_pt_pages = mm::vmm::mark_active_page_tables_pinned();
    let reclaimed_frames = mm::pmm::reclaim_bootloader_memory();
    let pmm_after = mm::pmm::stats().expect("PMM stats after reclaim");

    mm::heap::init().expect("Kernel heap init failed");
    let apic_info = arch::current::apic::init().expect("Local APIC init failed");

    let abi_sanity = (SYS_SYNC_NR, core::mem::size_of::<MsgSlot>());
    klog!(
        "BOOT",
        "HHDM={:#x}, memmap_entries={}, modules={}, ABI=(sys_sync:{}, slot:{}B)",
        hhdm_offset,
        memmap_entries.len(),
        module_count,
        abi_sanity.0,
        abi_sanity.1
    );
    klog!(
        "PMM",
        "total={} ({} MiB), free={} (reclaimed {} pages / {} KiB, initial_reclaimable={}), kernel_pinned={}",
        pmm_after.total_frames,
        (pmm_after.total_frames * PAGE_SIZE) / (1024 * 1024),
        pmm_after.free_frames,
        reclaimed_frames,
        (reclaimed_frames * PAGE_SIZE) / 1024,
        pmm_initial.reclaimable_frames,
        pinned_pt_pages
    );
    klog!(
        "VMM",
        "4-level paging active, PCID={}, heap={} KiB @ {:#x}",
        pcid_enabled,
        mm::heap::HEAP_SIZE / 1024,
        mm::heap::HEAP_START
    );
    if let Some((w, h, pitch, bpp)) = primary_fb {
        klog!("GFX", "Limine LFB {}x{} {}bpp (pitch={}, count={})", w, h, bpp, pitch, fb_count);
    } else {
        klog!("GFX", "No framebuffer attached");
    }
    klog!(
        "APIC",
        "LAPIC phys={:#x} virt={:#x}, 10ms_ticks={}, timer_hz={}, tsc_mhz={}",
        apic_info.phys_base,
        apic_info.virt_base,
        apic_info.ticks_per_10ms,
        apic_info.timer_hz,
        apic_info.tsc_mhz
    );

    #[cfg(feature = "self-test")]
    selftest::run_all();

    #[cfg(not(feature = "self-test"))]
    {
        hal::enable_interrupts();
        klog!("HON", "M1 bootstrap complete; idling.");
        loop {
            hal::halt();
        }
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    hal::disable_interrupts();
    kpanic_println!("\n[PANIC] {}", info);

    #[cfg(feature = "self-test")]
    hal::exit_qemu(hal::QemuExitCode::Failed);

    #[cfg(not(feature = "self-test"))]
    hal::hcf();
}
