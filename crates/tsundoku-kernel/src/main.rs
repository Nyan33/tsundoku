#![no_std]
#![no_main]

//! Tsundoku OS Ring 0 Ownership-Dataflow Kernel (M0 Limine boot stub).

use core::panic::PanicInfo;

use limine::BaseRevision;
use limine::request::{
    FramebufferRequest, HhdmRequest, MemoryMapRequest, ModuleRequest, RequestsEndMarker,
    RequestsStartMarker,
};
use spin::Once;
use tsundoku_abi::{MsgSlot, SYS_SYNC_NR};
use x86_64::instructions::hlt;

#[allow(dead_code)]
struct BootSummary {
    hhdm_offset: u64,
    memmap_entries: usize,
    framebuffer_count: usize,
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

/// Kernel entry point invoked by the Limine bootloader in 64-bit higher-half Long Mode.
#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    if !BASE_REVISION.is_supported() {
        hcf();
    }

    let hhdm_offset = HHDM_REQUEST.get_response().map_or(0, |r| r.offset());
    let memmap_entries = MEMORY_MAP_REQUEST
        .get_response()
        .map_or(0, |r| r.entries().len());
    let framebuffer_count = FRAMEBUFFER_REQUEST
        .get_response()
        .map_or(0, |r| r.framebuffers().count());
    let module_count = MODULE_REQUEST
        .get_response()
        .map_or(0, |r| r.modules().len());
    let _abi_sanity = (SYS_SYNC_NR, core::mem::size_of::<MsgSlot>());

    BOOT_SUMMARY.call_once(|| BootSummary {
        hhdm_offset,
        memmap_entries,
        framebuffer_count,
        module_count,
    });

    hcf();
}

fn hcf() -> ! {
    x86_64::instructions::interrupts::disable();
    loop {
        hlt();
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    hcf();
}
