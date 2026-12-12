//! Virtual Memory Manager (VMM): 4-level paging over Limine HHDM, PCID, and Ring 3 AddressSpace.

use core::sync::atomic::{AtomicU16, Ordering};

use spin::Mutex;
use tsundoku_abi::PAGE_SIZE;
use x86_64::instructions::tlb::Pcid;
use x86_64::registers::control::{Cr3, Cr3Flags, Cr4, Cr4Flags};
use x86_64::structures::paging::{
    Mapper, OffsetPageTable, Page, PageTable, PageTableFlags, PhysFrame, Size4KiB, Translate,
};
use x86_64::{PhysAddr, VirtAddr};

use super::pmm::{self, PmmFrameAllocator};
use crate::hal;

const MMIO_WINDOW_BASE: u64 = 0xffff_b000_0000_0000;

#[allow(dead_code)]
struct VmmState {
    mapper: OffsetPageTable<'static>,
    kernel_pml4: PhysFrame<Size4KiB>,
    hhdm_offset: u64,
    mmio_next_virt: u64,
    pcid_enabled: bool,
}

static VMM: Mutex<Option<VmmState>> = Mutex::new(None);
static NEXT_PCID: AtomicU16 = AtomicU16::new(1);

/// Isolated 64-bit Ring 3 address space (own lower-half PML4[0..256], shared kernel upper-half).
#[derive(Copy, Clone, Debug)]
pub struct AddressSpace {
    pml4_frame: PhysFrame<Size4KiB>,
    pcid: u16,
}

impl AddressSpace {
    /// Allocates a new user PML4 sharing the kernel higher-half (`256..512`) with clean lower-half.
    pub fn new_user() -> Result<Self, &'static str> {
        let pml4_frame = pmm::alloc_zeroed_frame().ok_or("out of memory for user PML4")?;
        let raw_pcid = NEXT_PCID.fetch_add(1, Ordering::Relaxed);
        let pcid = ((raw_pcid - 1) % 4095) + 1;
        hal::without_interrupts(|| {
            let guard = VMM.lock();
            let state = guard.as_ref().ok_or("VMM not initialized")?;
            let hhdm = state.hhdm_offset;

            // SAFETY: Both `kernel_pml4` and `pml4_frame` are valid 4 KiB page tables mapped via HHDM.
            unsafe {
                let src = table_from_frame(hhdm, state.kernel_pml4);
                let dst = table_mut_from_frame(hhdm, pml4_frame);
                for idx in 256..512 {
                    dst[idx] = src[idx].clone();
                }
            }
            Ok(Self { pml4_frame, pcid })
        })
    }

    #[inline]
    #[allow(dead_code)]
    pub fn pml4_frame(&self) -> PhysFrame<Size4KiB> {
        self.pml4_frame
    }

    #[inline]
    pub fn pcid(&self) -> u16 {
        self.pcid
    }

    /// Unmaps a 4 KiB lower-half user page without issuing an immediate TLB flush
    /// (caller performs a single batched flush via `mm::tlb::flush_batch`).
    pub fn unmap_user_page(&self, vaddr: VirtAddr) -> Result<PhysFrame<Size4KiB>, &'static str> {
        if vaddr.as_u64() >= 0x0000_8000_0000_0000 {
            return Err("unmap_user_page requires lower-half address");
        }
        let page = Page::<Size4KiB>::from_start_address(vaddr)
            .map_err(|_| "unaligned user virtual address")?;
        let hhdm = pmm::hhdm_offset();
        hal::without_interrupts(|| {
            // SAFETY: `self.pml4_frame` is a valid PML4 mapped via HHDM.
            let mut mapper = unsafe {
                let p4 = table_mut_from_frame(hhdm, self.pml4_frame);
                OffsetPageTable::new(p4, VirtAddr::new(hhdm))
            };
            let (frame, flush) = mapper
                .unmap(page)
                .map_err(|_| "AddressSpace::unmap_user_page failed")?;
            flush.ignore();
            Ok(frame)
        })
    }

    /// Translates a lower-half user virtual address inside this `AddressSpace`.
    pub fn translate_user(&self, vaddr: VirtAddr) -> Option<PhysAddr> {
        if vaddr.as_u64() >= 0x0000_8000_0000_0000 {
            return None;
        }
        let hhdm = pmm::hhdm_offset();
        hal::without_interrupts(|| {
            // SAFETY: `self.pml4_frame` is a valid PML4 mapped via HHDM.
            let mapper = unsafe {
                let p4 = table_mut_from_frame(hhdm, self.pml4_frame);
                OffsetPageTable::new(p4, VirtAddr::new(hhdm))
            };
            mapper.translate_addr(vaddr)
        })
    }

    /// Maps a 4 KiB physical frame into lower-half Ring 3 virtual address `vaddr`.
    pub fn map_user_page(
        &self,
        vaddr: VirtAddr,
        frame: PhysFrame<Size4KiB>,
        leaf_flags: PageTableFlags,
    ) -> Result<(), &'static str> {
        if vaddr.as_u64() >= 0x0000_8000_0000_0000 {
            return Err("user mapping virtual address must be in lower half");
        }
        let page = Page::<Size4KiB>::from_start_address(vaddr)
            .map_err(|_| "unaligned user virtual address")?;
        let flags = leaf_flags | PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
        let parent_flags =
            PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;

        let hhdm = pmm::hhdm_offset();
        hal::without_interrupts(|| {
            // SAFETY: `self.pml4_frame` is a valid PML4 mapped via HHDM.
            let mut mapper = unsafe {
                let p4 = table_mut_from_frame(hhdm, self.pml4_frame);
                OffsetPageTable::new(p4, VirtAddr::new(hhdm))
            };
            let mut alloc = PmmFrameAllocator;
            // SAFETY: Page is in user lower half and caller supplies valid frame & W^X flags.
            let flush = unsafe {
                mapper.map_to_with_table_flags(page, frame, flags, parent_flags, &mut alloc)
            }
            .map_err(|_| "AddressSpace::map_user_page failed")?;
            if Cr3::read_raw().0 == self.pml4_frame {
                flush.flush();
            } else {
                flush.ignore();
            }
            Ok(())
        })
    }

    /// Maps a contiguous physical MMIO region (e.g. framebuffer) into Ring 3 with `WRITE_THROUGH`.
    pub fn map_user_mmio_range(
        &self,
        vaddr_base: u64,
        phys_base: u64,
        size: usize,
    ) -> Result<(), &'static str> {
        let aligned_phys = phys_base & !(PAGE_SIZE as u64 - 1);
        let page_count = size.div_ceil(PAGE_SIZE);
        let flags = PageTableFlags::WRITABLE
            | PageTableFlags::WRITE_THROUGH
            | PageTableFlags::NO_EXECUTE;

        for i in 0..page_count {
            let offset = (i * PAGE_SIZE) as u64;
            let frame = PhysFrame::containing_address(PhysAddr::new(aligned_phys + offset));
            self.map_user_page(VirtAddr::new(vaddr_base + offset), frame, flags)?;
        }
        Ok(())
    }

    /// Loads this address space's PML4 into `CR3` (using hardware PCID when enabled).
    #[inline]
    pub fn switch_to(&self) {
        let (cur, _) = Cr3::read_raw();
        if cur != self.pml4_frame {
            if pcid_enabled() {
                if let Ok(pcid) = Pcid::new(self.pcid) {
                    // SAFETY: `self.pml4_frame` shares kernel higher-half mappings identically.
                    unsafe {
                        Cr3::write_pcid(self.pml4_frame, pcid);
                    }
                    return;
                }
            }
            // SAFETY: `self.pml4_frame` shares kernel higher-half mappings identically.
            unsafe {
                Cr3::write(self.pml4_frame, Cr3Flags::empty());
            }
        }
    }
}

/// Switches `CR3` back to the primary kernel PML4.
#[inline]
pub fn switch_to_kernel_space() {
    let kernel_pml4 = hal::without_interrupts(|| VMM.lock().as_ref().map(|s| s.kernel_pml4));
    if let Some(frame) = kernel_pml4 {
        let (cur, _) = Cr3::read_raw();
        if cur != frame {
            if pcid_enabled() {
                if let Ok(pcid) = Pcid::new(0) {
                    // SAFETY: `kernel_pml4` is the canonical Ring 0 page table root.
                    unsafe {
                        Cr3::write_pcid(frame, pcid);
                    }
                    return;
                }
            }
            // SAFETY: `kernel_pml4` is the canonical Ring 0 page table root.
            unsafe {
                Cr3::write(frame, Cr3Flags::empty());
            }
        }
    }
}

/// Initializes the VMM over the active CR3 hierarchy and enables PCID if supported.
pub fn init(hhdm_offset: u64) -> bool {
    let (l4_frame, cr3_low) = Cr3::read_raw();
    let l4_virt = VirtAddr::new(hhdm_offset.wrapping_add(l4_frame.start_address().as_u64()));

    // SAFETY: `hhdm_offset` maps all physical memory; `l4_frame` is the active PML4 table.
    let l4_table: &'static mut PageTable = unsafe { &mut *l4_virt.as_mut_ptr() };
    // SAFETY: `l4_table` is valid and `hhdm_offset` is the physical-to-virtual linear offset.
    let mapper = unsafe { OffsetPageTable::new(l4_table, VirtAddr::new(hhdm_offset)) };

    let pcid_enabled = if hal::cpuid_has_pcid() && (cr3_low & 0xFFF) == 0 {
        // SAFETY: CPUID.1:ECX[17] == 1 and CR3[11:0] == 0 satisfy CR4.PCIDE hardware preconditions.
        unsafe {
            Cr4::update(|flags| flags.insert(Cr4Flags::PCID));
        }
        Cr4::read().contains(Cr4Flags::PCID)
    } else {
        false
    };

    hal::without_interrupts(|| {
        *VMM.lock() = Some(VmmState {
            mapper,
            kernel_pml4: l4_frame,
            hhdm_offset,
            mmio_next_virt: MMIO_WINDOW_BASE,
            pcid_enabled,
        });
    });

    pcid_enabled
}

/// Pins all active page-table frames (PML4/PDPT/PD/PT) and active boot stack pages in PMM.
///
/// MUST be called before `pmm::reclaim_bootloader_memory()` so Limine's initial
/// page tables and stack in `BOOTLOADER_RECLAIMABLE` memory are never reused.
pub fn mark_active_page_tables_pinned() -> usize {
    let rsp = hal::read_rsp();
    hal::without_interrupts(|| {
        let guard = VMM.lock();
        let Some(state) = guard.as_ref() else {
            return 0;
        };

        let mut pinned = 0usize;
        let (p4_frame, _) = Cr3::read_raw();
        pmm::mark_kernel_pinned(p4_frame);
        pinned += 1;

        let p4 = state.mapper.level_4_table();
        for e4 in p4.iter() {
            if !e4.flags().contains(PageTableFlags::PRESENT) {
                continue;
            }
            let Ok(p3_frame) = e4.frame() else {
                continue;
            };
            pmm::mark_kernel_pinned(p3_frame);
            pinned += 1;

            let p3 = unsafe { table_from_frame(state.hhdm_offset, p3_frame) };
            for e3 in p3.iter() {
                if !e3.flags().contains(PageTableFlags::PRESENT)
                    || e3.flags().contains(PageTableFlags::HUGE_PAGE)
                {
                    continue;
                }
                let Ok(p2_frame) = e3.frame() else {
                    continue;
                };
                pmm::mark_kernel_pinned(p2_frame);
                pinned += 1;

                let p2 = unsafe { table_from_frame(state.hhdm_offset, p2_frame) };
                for e2 in p2.iter() {
                    if !e2.flags().contains(PageTableFlags::PRESENT)
                        || e2.flags().contains(PageTableFlags::HUGE_PAGE)
                    {
                        continue;
                    }
                    let Ok(p1_frame) = e2.frame() else {
                        continue;
                    };
                    pmm::mark_kernel_pinned(p1_frame);
                    pinned += 1;
                }
            }
        }

        // Pin active kernel stack region around RSP (256 KiB below .. 8 KiB above).
        let stack_start = rsp.saturating_sub(256 * 1024) & !(PAGE_SIZE as u64 - 1);
        let stack_end =
            (rsp.saturating_add(8 * 1024) + PAGE_SIZE as u64 - 1) & !(PAGE_SIZE as u64 - 1);
        let mut vaddr = stack_start;
        while vaddr < stack_end {
            if let Some(paddr) = state.mapper.translate_addr(VirtAddr::new(vaddr)) {
                pmm::mark_kernel_pinned(PhysFrame::containing_address(paddr));
                pinned += 1;
            }
            vaddr = vaddr.saturating_add(PAGE_SIZE as u64);
        }

        pinned
    })
}

/// Maps a 4 KiB virtual page into the kernel PML4 and flushes TLB.
pub fn map_page(
    vaddr: VirtAddr,
    frame: PhysFrame<Size4KiB>,
    flags: PageTableFlags,
) -> Result<(), &'static str> {
    let page = Page::<Size4KiB>::from_start_address(vaddr).map_err(|_| "unaligned virtual addr")?;
    hal::without_interrupts(|| {
        let mut guard = VMM.lock();
        let state = guard.as_mut().ok_or("VMM not initialized")?;
        let mut alloc = PmmFrameAllocator;
        // SAFETY: Caller provides valid page, physical frame, and flags.
        let flush = unsafe { state.mapper.map_to(page, frame, flags, &mut alloc) }
            .map_err(|_| "VMM map_to failed")?;
        flush.flush();
        Ok(())
    })
}

/// Unmaps a 4 KiB virtual page from the kernel PML4, flushes TLB, and returns its physical frame.
#[allow(dead_code)]
pub fn unmap_page(vaddr: VirtAddr) -> Result<PhysFrame<Size4KiB>, &'static str> {
    let page = Page::<Size4KiB>::from_start_address(vaddr).map_err(|_| "unaligned virtual addr")?;
    hal::without_interrupts(|| {
        let mut guard = VMM.lock();
        let state = guard.as_mut().ok_or("VMM not initialized")?;
        let (frame, flush) = state.mapper.unmap(page).map_err(|_| "VMM unmap failed")?;
        flush.flush();
        Ok(frame)
    })
}

/// Translates a virtual address in the kernel PML4 to its mapped physical address.
#[allow(dead_code)]
pub fn translate(vaddr: VirtAddr) -> Option<PhysAddr> {
    hal::without_interrupts(|| {
        let guard = VMM.lock();
        let state = guard.as_ref()?;
        state.mapper.translate_addr(vaddr)
    })
}

/// Maps a 4 KiB physical MMIO page into the dedicated kernel MMIO window (`NO_CACHE`).
pub fn map_mmio_page(phys: PhysAddr) -> Result<VirtAddr, &'static str> {
    let aligned_phys = phys.as_u64() & !(PAGE_SIZE as u64 - 1);
    let offset = phys.as_u64() & (PAGE_SIZE as u64 - 1);
    let frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(aligned_phys));
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::NO_CACHE
        | PageTableFlags::NO_EXECUTE;

    hal::without_interrupts(|| {
        let mut guard = VMM.lock();
        let state = guard.as_mut().ok_or("VMM not initialized")?;
        let virt = VirtAddr::new(state.mmio_next_virt);
        state.mmio_next_virt = state.mmio_next_virt.wrapping_add(PAGE_SIZE as u64);

        let page = Page::<Size4KiB>::containing_address(virt);
        let mut alloc = PmmFrameAllocator;
        // SAFETY: Dedicated MMIO window virtual address, uncacheable device page.
        let flush = unsafe { state.mapper.map_to(page, frame, flags, &mut alloc) }
            .map_err(|_| "MMIO map_to failed")?;
        flush.flush();

        Ok(VirtAddr::new(virt.as_u64() + offset))
    })
}

/// Returns `true` if `CR4.PCIDE` was successfully enabled.
#[allow(dead_code)]
pub fn pcid_enabled() -> bool {
    hal::without_interrupts(|| VMM.lock().as_ref().is_some_and(|state| state.pcid_enabled))
}

/// # Safety
/// `frame` must point to a valid 4 KiB page-table frame accessible via HHDM.
unsafe fn table_from_frame<'a>(hhdm_offset: u64, frame: PhysFrame<Size4KiB>) -> &'a PageTable {
    let ptr = (hhdm_offset.wrapping_add(frame.start_address().as_u64())) as *const PageTable;
    unsafe { &*ptr }
}

/// # Safety
/// `frame` must point to a valid exclusively owned 4 KiB page-table frame accessible via HHDM.
unsafe fn table_mut_from_frame<'a>(
    hhdm_offset: u64,
    frame: PhysFrame<Size4KiB>,
) -> &'a mut PageTable {
    let ptr = (hhdm_offset.wrapping_add(frame.start_address().as_u64())) as *mut PageTable;
    unsafe { &mut *ptr }
}
