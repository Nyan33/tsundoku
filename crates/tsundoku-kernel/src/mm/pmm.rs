//! Physical Memory Manager (PMM) with per-frame ownership metadata (`FrameMeta`).

use core::mem::size_of;
use core::slice;

use limine::memory_map::{Entry, EntryType};
use spin::Mutex;
use tsundoku_abi::{AbiError, NodeId, PAGE_SIZE};
use x86_64::PhysAddr;
use x86_64::structures::paging::{FrameAllocator, PhysFrame, Size4KiB};

use crate::hal;

pub const FRAME_FREE: u16 = 0;
pub const FRAME_KERNEL: u16 = 1 << 0;
pub const FRAME_BOOT_RECLAIMABLE: u16 = 1 << 1;
pub const FRAME_RESERVED: u16 = 1 << 2;
#[allow(dead_code)]
pub const FRAME_MMIO: u16 = 1 << 3;
pub const FRAME_USER_OWNED: u16 = 1 << 4;
pub const FRAME_DMA_PINNED: u16 = 1 << 5;

/// Per-4KiB physical frame metadata required for MMU Move ownership tracking.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FrameMeta {
    pub owner_node: u64,
    pub generation: u32,
    pub pin_count: u16,
    pub flags: u16,
}

impl FrameMeta {
    const RESERVED: Self = Self {
        owner_node: 0,
        generation: 0,
        pin_count: 0,
        flags: FRAME_RESERVED,
    };
}

/// Snapshot of PMM frame counts.
#[allow(dead_code)]
#[derive(Copy, Clone, Debug)]
pub struct PmmStats {
    pub total_frames: usize,
    pub free_frames: usize,
    pub kernel_frames: usize,
    pub reclaimable_frames: usize,
    pub reserved_frames: usize,
}

struct PmmState {
    frames: &'static mut [FrameMeta],
    hhdm_offset: u64,
    next_hint: usize,
    free_frames: usize,
    kernel_frames: usize,
    reclaimable_frames: usize,
    reserved_frames: usize,
}

static PMM: Mutex<Option<PmmState>> = Mutex::new(None);

/// Zero-state ZST implementing `x86_64::structures::paging::FrameAllocator`.
pub struct PmmFrameAllocator;

// SAFETY: `alloc_frame` only yields unique `FRAME_FREE` 4 KiB frames and marks them `FRAME_KERNEL`.
unsafe impl FrameAllocator<Size4KiB> for PmmFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame<Size4KiB>> {
        alloc_frame()
    }
}

#[inline]
const fn align_up(value: u64, align: u64) -> u64 {
    (value + align - 1) & !(align - 1)
}

#[inline]
const fn align_down(value: u64, align: u64) -> u64 {
    value & !(align - 1)
}

/// Initializes the PMM from the Limine physical memory map and HHDM offset.
pub fn init(entries: &[&Entry], hhdm_offset: u64) -> Result<PmmStats, &'static str> {
    let page_u64 = PAGE_SIZE as u64;
    let mut max_phys: u64 = 0;

    for entry in entries {
        if entry.entry_type == EntryType::USABLE
            || entry.entry_type == EntryType::BOOTLOADER_RECLAIMABLE
        {
            let end = entry.base.saturating_add(entry.length);
            if end > max_phys {
                max_phys = end;
            }
        }
    }

    if max_phys < page_u64 {
        return Err("no usable physical memory reported by Limine");
    }

    let total_frames = (align_up(max_phys, page_u64) / page_u64) as usize;
    let meta_bytes = total_frames
        .checked_mul(size_of::<FrameMeta>())
        .ok_or("FrameMeta table size overflow")?;
    let meta_bytes_aligned = align_up(meta_bytes as u64, page_u64);
    let meta_frames = (meta_bytes_aligned / page_u64) as usize;

    let mut meta_phys_base: Option<u64> = None;
    for entry in entries {
        if entry.entry_type != EntryType::USABLE {
            continue;
        }
        let start = align_up(entry.base.max(page_u64), page_u64);
        let end = align_down(entry.base.saturating_add(entry.length), page_u64);
        if end > start && (end - start) >= meta_bytes_aligned {
            meta_phys_base = Some(start);
            break;
        }
    }

    let meta_phys_base = meta_phys_base.ok_or("no contiguous USABLE region for FrameMeta table")?;
    let meta_virt_ptr = (hhdm_offset.wrapping_add(meta_phys_base)) as *mut FrameMeta;

    // SAFETY: `meta_virt_ptr` points to a contiguous `meta_bytes_aligned` USABLE region mapped via HHDM.
    let frames = unsafe { slice::from_raw_parts_mut(meta_virt_ptr, total_frames) };
    for slot in frames.iter_mut() {
        *slot = FrameMeta::RESERVED;
    }

    // Pass 1: mark USABLE and BOOTLOADER_RECLAIMABLE frames.
    for entry in entries {
        let start = align_up(entry.base, page_u64);
        let end = align_down(entry.base.saturating_add(entry.length), page_u64);
        if end <= start {
            continue;
        }

        let target_flag = if entry.entry_type == EntryType::USABLE {
            Some(FRAME_FREE)
        } else if entry.entry_type == EntryType::BOOTLOADER_RECLAIMABLE {
            Some(FRAME_BOOT_RECLAIMABLE)
        } else {
            None
        };

        if let Some(flag) = target_flag {
            let first_idx = (start / page_u64) as usize;
            let last_idx = ((end / page_u64) as usize).min(total_frames);
            for idx in first_idx.max(1)..last_idx {
                frames[idx].flags = flag;
            }
        }
    }

    // Pass 2: protect any non-usable/non-reclaimable overlapping regions.
    for entry in entries {
        if entry.entry_type == EntryType::USABLE
            || entry.entry_type == EntryType::BOOTLOADER_RECLAIMABLE
        {
            continue;
        }
        let start = align_down(entry.base, page_u64);
        let end = align_up(entry.base.saturating_add(entry.length), page_u64);
        let first_idx = (start / page_u64) as usize;
        let last_idx = ((end / page_u64) as usize).min(total_frames);
        for slot in &mut frames[first_idx.min(total_frames)..last_idx] {
            slot.flags = FRAME_RESERVED;
        }
    }

    // Pass 3: protect frame 0 and the FrameMeta backing region itself.
    frames[0].flags = FRAME_KERNEL;
    frames[0].pin_count = 1;

    let meta_first = (meta_phys_base / page_u64) as usize;
    let meta_last = (meta_first + meta_frames).min(total_frames);
    for slot in &mut frames[meta_first..meta_last] {
        slot.flags = FRAME_KERNEL;
        slot.pin_count = 1;
    }

    let mut free_frames = 0usize;
    let mut kernel_frames = 0usize;
    let mut reclaimable_frames = 0usize;
    let mut reserved_frames = 0usize;

    for slot in frames.iter() {
        match slot.flags {
            FRAME_FREE => free_frames += 1,
            FRAME_KERNEL => kernel_frames += 1,
            FRAME_BOOT_RECLAIMABLE => reclaimable_frames += 1,
            _ => reserved_frames += 1,
        }
    }

    let stats = PmmStats {
        total_frames,
        free_frames,
        kernel_frames,
        reclaimable_frames,
        reserved_frames,
    };

    hal::without_interrupts(|| {
        *PMM.lock() = Some(PmmState {
            frames,
            hhdm_offset,
            next_hint: 1,
            free_frames,
            kernel_frames,
            reclaimable_frames,
            reserved_frames,
        });
    });

    Ok(stats)
}

/// Allocates a single 4 KiB physical frame and marks it as owned by the kernel.
pub fn alloc_frame() -> Option<PhysFrame<Size4KiB>> {
    hal::without_interrupts(|| {
        let mut guard = PMM.lock();
        let state = guard.as_mut()?;
        if state.free_frames == 0 {
            return None;
        }

        let len = state.frames.len();
        let start = state.next_hint % len;
        for offset in 0..len {
            let idx = (start + offset) % len;
            let meta = &mut state.frames[idx];
            if meta.flags == FRAME_FREE {
                meta.flags = FRAME_KERNEL;
                meta.owner_node = 0;
                meta.pin_count = 0;
                meta.generation = meta.generation.wrapping_add(1);
                state.free_frames -= 1;
                state.kernel_frames += 1;
                state.next_hint = (idx + 1) % len;

                let phys = PhysAddr::new((idx * PAGE_SIZE) as u64);
                return Some(PhysFrame::containing_address(phys));
            }
        }
        None
    })
}

/// Allocates `count` physically contiguous 4 KiB frames and zeroes them via HHDM.
pub fn alloc_contiguous_frames(count: usize) -> Option<PhysFrame<Size4KiB>> {
    if count == 0 {
        return None;
    }
    hal::without_interrupts(|| {
        let mut guard = PMM.lock();
        let state = guard.as_mut()?;
        if state.free_frames < count || count >= state.frames.len() {
            return None;
        }

        let len = state.frames.len();
        let mut run_start = 1usize;
        let mut run_len = 0usize;

        for idx in 1..len {
            if state.frames[idx].flags == FRAME_FREE {
                if run_len == 0 {
                    run_start = idx;
                }
                run_len += 1;
                if run_len == count {
                    for meta in &mut state.frames[run_start..run_start + count] {
                        meta.flags = FRAME_KERNEL;
                        meta.owner_node = 0;
                        meta.pin_count = 0;
                        meta.generation = meta.generation.wrapping_add(1);
                    }
                    state.free_frames -= count;
                    state.kernel_frames += count;
                    let phys_base = (run_start * PAGE_SIZE) as u64;
                    let ptr = (state.hhdm_offset.wrapping_add(phys_base)) as *mut u8;
                    // SAFETY: Newly exclusively allocated contiguous frames mapped via HHDM.
                    unsafe {
                        core::ptr::write_bytes(ptr, 0, count * PAGE_SIZE);
                    }
                    return Some(PhysFrame::containing_address(PhysAddr::new(phys_base)));
                }
            } else {
                run_len = 0;
            }
        }
        None
    })
}

/// Allocates a single zeroed 4 KiB physical frame.
pub fn alloc_zeroed_frame() -> Option<PhysFrame<Size4KiB>> {
    let frame = alloc_frame()?;
    let hhdm = hhdm_offset();
    let ptr = (hhdm.wrapping_add(frame.start_address().as_u64())) as *mut u8;
    // SAFETY: Newly allocated exclusive frame mapped via HHDM.
    unsafe {
        core::ptr::write_bytes(ptr, 0, PAGE_SIZE);
    }
    Some(frame)
}

/// Allocates a single zeroed 4 KiB physical frame owned by a Ring 3 node (`FRAME_USER_OWNED`).
pub fn alloc_user_owned_frame(owner: NodeId) -> Option<PhysFrame<Size4KiB>> {
    let frame = alloc_zeroed_frame()?;
    let idx = (frame.start_address().as_u64() as usize) / PAGE_SIZE;
    hal::without_interrupts(|| {
        let mut guard = PMM.lock();
        if let Some(state) = guard.as_mut()
            && let Some(meta) = state.frames.get_mut(idx)
        {
            meta.flags = FRAME_USER_OWNED;
            meta.owner_node = owner.0;
            meta.pin_count = 0;
        }
    });
    Some(frame)
}

/// Allocates `count` physically contiguous zeroed frames pinned for Ring 3 DMA (`FRAME_DMA_PINNED`).
pub fn alloc_dma_frames(owner: NodeId, count: usize) -> Option<PhysFrame<Size4KiB>> {
    let base = alloc_contiguous_frames(count)?;
    let start_idx = (base.start_address().as_u64() as usize) / PAGE_SIZE;
    hal::without_interrupts(|| {
        let mut guard = PMM.lock();
        if let Some(state) = guard.as_mut() {
            for idx in start_idx..start_idx + count {
                if let Some(meta) = state.frames.get_mut(idx) {
                    meta.flags = FRAME_DMA_PINNED;
                    meta.owner_node = owner.0;
                    meta.pin_count = 1;
                }
            }
        }
    });
    Some(base)
}

/// Validates that `frame` is a transferable user-owned page belonging to `expected_owner` with `pin_count == 0`.
pub fn verify_transferable(
    frame: PhysFrame<Size4KiB>,
    expected_owner: NodeId,
) -> Result<(), AbiError> {
    let idx = (frame.start_address().as_u64() as usize) / PAGE_SIZE;
    hal::without_interrupts(|| {
        let guard = PMM.lock();
        let state = guard.as_ref().ok_or(AbiError::InvalidArg)?;
        let meta = state.frames.get(idx).ok_or(AbiError::BadAddress)?;
        if meta.flags != FRAME_USER_OWNED {
            return Err(AbiError::PermissionDenied);
        }
        if meta.owner_node != expected_owner.0 {
            return Err(AbiError::NotOwner);
        }
        if meta.pin_count > 0 {
            return Err(AbiError::PinnedByDma);
        }
        Ok(())
    })
}

/// Atomically transfers ownership of `frame` from `from` to `to` and increments its generation.
pub fn commit_frame_owner(
    frame: PhysFrame<Size4KiB>,
    from: NodeId,
    to: NodeId,
) -> Result<u32, AbiError> {
    let idx = (frame.start_address().as_u64() as usize) / PAGE_SIZE;
    hal::without_interrupts(|| {
        let mut guard = PMM.lock();
        let state = guard.as_mut().ok_or(AbiError::InvalidArg)?;
        let meta = state.frames.get_mut(idx).ok_or(AbiError::BadAddress)?;
        if meta.flags != FRAME_USER_OWNED {
            return Err(AbiError::PermissionDenied);
        }
        if meta.owner_node != from.0 {
            return Err(AbiError::NotOwner);
        }
        if meta.pin_count > 0 {
            return Err(AbiError::PinnedByDma);
        }
        meta.owner_node = to.0;
        meta.generation = meta.generation.wrapping_add(1);
        Ok(meta.generation)
    })
}

/// Counts physical 4 KiB frames currently owned (`FRAME_USER_OWNED` or `FRAME_DMA_PINNED`) by `owner`.
pub fn count_node_owned_frames(owner: NodeId) -> usize {
    if owner.0 == 0 {
        return 0;
    }
    hal::without_interrupts(|| {
        let guard = PMM.lock();
        let Some(state) = guard.as_ref() else {
            return 0;
        };
        state
            .frames
            .iter()
            .filter(|m| {
                m.owner_node == owner.0
                    && (m.flags == FRAME_USER_OWNED || m.flags == FRAME_DMA_PINNED)
            })
            .count()
    })
}

/// Reclaims all unpinned `FRAME_USER_OWNED` frames owned by a terminated/dead node.
pub fn reclaim_node_frames(dead_owner: NodeId) -> usize {
    if dead_owner.0 == 0 {
        return 0;
    }
    hal::without_interrupts(|| {
        let mut guard = PMM.lock();
        let Some(state) = guard.as_mut() else {
            return 0;
        };
        let mut reclaimed = 0usize;
        for (idx, meta) in state.frames.iter_mut().enumerate() {
            let reclaimable_owned = meta.flags == FRAME_USER_OWNED
                && meta.owner_node == dead_owner.0
                && meta.pin_count == 0;
            let reclaimable_dma =
                meta.flags == FRAME_DMA_PINNED && meta.owner_node == dead_owner.0;
            if reclaimable_owned || reclaimable_dma {
                meta.flags = FRAME_FREE;
                meta.owner_node = 0;
                meta.pin_count = 0;
                meta.generation = meta.generation.wrapping_add(1);
                state.kernel_frames = state.kernel_frames.saturating_sub(1);
                state.free_frames += 1;
                if idx > 0 && idx < state.next_hint {
                    state.next_hint = idx;
                }
                if reclaimable_owned {
                    reclaimed += 1;
                }
            }
        }
        reclaimed
    })
}

/// Returns the Limine Higher-Half Direct Map offset.
pub fn hhdm_offset() -> u64 {
    hal::without_interrupts(|| PMM.lock().as_ref().map_or(0, |s| s.hhdm_offset))
}

/// Releases a previously allocated unpinned kernel physical frame back to `FRAME_FREE`.
#[allow(dead_code)]
pub fn dealloc_frame(frame: PhysFrame<Size4KiB>) -> Result<(), &'static str> {
    let idx = (frame.start_address().as_u64() as usize) / PAGE_SIZE;
    hal::without_interrupts(|| {
        let mut guard = PMM.lock();
        let state = guard.as_mut().ok_or("PMM not initialized")?;
        if idx == 0 || idx >= state.frames.len() {
            return Err("frame index out of bounds");
        }
        let meta = &mut state.frames[idx];
        if meta.flags == FRAME_FREE {
            return Err("double free on physical frame");
        }
        if meta.pin_count > 0 {
            return Err("cannot free pinned physical frame");
        }
        if meta.flags == FRAME_KERNEL {
            state.kernel_frames -= 1;
        } else if meta.flags == FRAME_BOOT_RECLAIMABLE {
            state.reclaimable_frames -= 1;
        } else {
            state.reserved_frames -= 1;
        }
        meta.flags = FRAME_FREE;
        meta.owner_node = 0;
        meta.generation = meta.generation.wrapping_add(1);
        state.free_frames += 1;
        if idx < state.next_hint {
            state.next_hint = idx;
        }
        Ok(())
    })
}

/// Pins a physical frame so it cannot be reclaimed or freed (used for active page tables/stack).
pub fn mark_kernel_pinned(frame: PhysFrame<Size4KiB>) {
    let idx = (frame.start_address().as_u64() as usize) / PAGE_SIZE;
    hal::without_interrupts(|| {
        let mut guard = PMM.lock();
        let Some(state) = guard.as_mut() else {
            return;
        };
        if idx >= state.frames.len() {
            return;
        }
        let meta = &mut state.frames[idx];
        match meta.flags {
            FRAME_FREE => {
                state.free_frames -= 1;
                state.kernel_frames += 1;
            }
            FRAME_BOOT_RECLAIMABLE => {
                state.reclaimable_frames -= 1;
                state.kernel_frames += 1;
            }
            FRAME_KERNEL => {}
            _ => {
                state.reserved_frames -= 1;
                state.kernel_frames += 1;
            }
        }
        meta.flags = FRAME_KERNEL;
        meta.owner_node = 0;
        meta.pin_count = meta.pin_count.saturating_add(1);
    });
}

/// Reclaims unpinned `BOOTLOADER_RECLAIMABLE` frames into `FRAME_FREE`.
///
/// Caller MUST invoke `vmm::mark_active_page_tables_pinned()` and copy all needed
/// Limine boot responses before calling this function.
pub fn reclaim_bootloader_memory() -> usize {
    hal::without_interrupts(|| {
        let mut guard = PMM.lock();
        let Some(state) = guard.as_mut() else {
            return 0;
        };
        let mut reclaimed = 0usize;
        for meta in state.frames.iter_mut() {
            if meta.flags == FRAME_BOOT_RECLAIMABLE && meta.pin_count == 0 {
                meta.flags = FRAME_FREE;
                meta.owner_node = 0;
                state.reclaimable_frames -= 1;
                state.free_frames += 1;
                reclaimed += 1;
            }
        }
        reclaimed
    })
}

/// Returns a copy of `FrameMeta` for a tracked physical frame.
#[allow(dead_code)]
pub fn meta(frame: PhysFrame<Size4KiB>) -> Option<FrameMeta> {
    let idx = (frame.start_address().as_u64() as usize) / PAGE_SIZE;
    hal::without_interrupts(|| {
        let guard = PMM.lock();
        let state = guard.as_ref()?;
        state.frames.get(idx).copied()
    })
}

/// Returns current PMM frame statistics.
pub fn stats() -> Option<PmmStats> {
    hal::without_interrupts(|| {
        let guard = PMM.lock();
        let state = guard.as_ref()?;
        Some(PmmStats {
            total_frames: state.frames.len(),
            free_frames: state.free_frames,
            kernel_frames: state.kernel_frames,
            reclaimable_frames: state.reclaimable_frames,
            reserved_frames: state.reserved_frames,
        })
    })
}
