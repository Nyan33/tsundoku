//! Kernel Ring 0 global allocator (`#[global_allocator]`).

use linked_list_allocator::LockedHeap;
use tsundoku_abi::PAGE_SIZE;
use x86_64::VirtAddr;
use x86_64::structures::paging::PageTableFlags;

use super::{pmm, vmm};

pub const HEAP_START: u64 = 0xffff_c000_0000_0000;
pub const HEAP_SIZE: usize = 4 * 1024 * 1024; // 4 MiB (1024 x 4 KiB pages)

#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

/// Allocates physical frames and maps the kernel heap region, then initializes `ALLOCATOR`.
pub fn init() -> Result<(), &'static str> {
    let page_count = HEAP_SIZE / PAGE_SIZE;
    let flags =
        PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;

    for i in 0..page_count {
        let frame = pmm::alloc_frame().ok_or("out of physical memory initializing kernel heap")?;
        let vaddr = VirtAddr::new(HEAP_START + (i * PAGE_SIZE) as u64);
        vmm::map_page(vaddr, frame, flags)?;
    }

    // SAFETY: `[HEAP_START, HEAP_START + HEAP_SIZE)` was just exclusively mapped and is valid `'static`.
    unsafe {
        ALLOCATOR.lock().init(HEAP_START as *mut u8, HEAP_SIZE);
    }

    Ok(())
}
