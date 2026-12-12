//! Zero-Copy MMU Page Transfer Engine (`PAGE_TRANSFER` move semantics).
//!
//! Enforces single-owner physical page invariants (`FrameMeta.owner_node == sender`),
//! W^X mapping permissions, batch processing up to `MAX_TRANSFER_BATCH` slots per
//! `sys_sync`, and single-barrier TLB invalidation via `mm::tlb`.

use core::ptr;
use core::sync::atomic::Ordering;

use spin::Mutex;
use tsundoku_abi::{
    AbiError, MAX_TRANSFER_BATCH, MsgFlags, MsgSlot, NodeId, PAGE_SIZE, PagePerms,
    PageTransferDesc, RING_SLOTS_OFFSET, RingHeader,
};
use x86_64::VirtAddr;
use x86_64::structures::paging::{PageTableFlags, PhysFrame, Size4KiB};

use crate::mm::tlb::{self, TlbBatch};
use crate::mm::{pmm, vmm::AddressSpace};
use crate::sched;

const USER_ADDR_LIMIT: u64 = 0x0000_8000_0000_0000;
const MAX_PAGES_PER_DESC: usize = 64;

/// Serializes cross-address-space page-table mutations across SMP cores.
static TRANSFER_LOCK: Mutex<()> = Mutex::new(());

#[derive(Copy, Clone, Debug, Default)]
pub struct TransferBatchStats {
    pub slots_transferred: usize,
    pub pages_moved: usize,
}

/// Processes up to `MAX_TRANSFER_BATCH` pending `PAGE_TRANSFER` slots in `[transfer_tail .. tail)`
/// on an outbound port before issuing a single batched TLB flush for the sender.
pub fn process_port_transfers(
    sender: NodeId,
    receiver: NodeId,
    ring_hhdm_base: u64,
    transfer_tail: &mut u32,
) -> Result<TransferBatchStats, AbiError> {
    let _guard = TRANSFER_LOCK.lock();
    let sender_space = sched::node_address_space(sender).ok_or(AbiError::InvalidArg)?;
    let receiver_space = sched::node_address_space(receiver).ok_or(AbiError::InvalidArg)?;

    // SAFETY: `ring_hhdm_base` points to a valid kernel-allocated shared `PortRing`.
    let (cap_mask, producer_tail) = unsafe {
        let hdr = &*(ring_hhdm_base as *const RingHeader);
        (
            hdr.meta.capacity_mask,
            hdr.producer.tail.load(Ordering::Acquire),
        )
    };

    let mut stats = TransferBatchStats::default();
    let mut tlb_batch = TlbBatch::new();
    let mut processed = 0usize;

    while *transfer_tail != producer_tail && processed < MAX_TRANSFER_BATCH {
        let idx = (*transfer_tail & cap_mask) as usize;
        let slot_ptr = unsafe {
            ((ring_hhdm_base as *mut u8).add(RING_SLOTS_OFFSET) as *mut MsgSlot).add(idx)
        };
        // SAFETY: `idx < capacity` and producer already published slot up to `producer_tail`.
        let mut slot = unsafe { ptr::read_volatile(slot_ptr) };

        if slot.flags.contains(MsgFlags::PAGE_TRANSFER) {
            let desc = slot.as_page_transfer().ok_or(AbiError::InvalidArg)?;
            let assigned_dst = transfer_descriptor(
                sender,
                receiver,
                &sender_space,
                &receiver_space,
                &desc,
                &mut tlb_batch,
            )?;

            // Publish actual receiver virtual address with Release barrier so a concurrent SMP
            // consumer only observes `dst_hint_vaddr != 0` after all receiver PTEs are committed.
            let mut updated = desc;
            updated.dst_hint_vaddr = assigned_dst;
            slot.payload = updated.to_bytes();
            core::sync::atomic::fence(Ordering::Release);
            unsafe {
                ptr::write_volatile(slot_ptr, slot);
            }

            stats.slots_transferred += 1;
            stats.pages_moved += desc.page_count as usize;
        }

        *transfer_tail = transfer_tail.wrapping_add(1);
        processed += 1;
    }

    if !tlb_batch.is_empty() {
        let active_mask = sched::node_active_cpus_mask(sender);
        tlb::flush_batch(sender_space.pcid(), active_mask, &tlb_batch);
    }

    Ok(stats)
}

fn transfer_descriptor(
    sender: NodeId,
    receiver: NodeId,
    sender_space: &AddressSpace,
    receiver_space: &AddressSpace,
    desc: &PageTransferDesc,
    tlb_batch: &mut TlbBatch,
) -> Result<u64, AbiError> {
    if desc.page_order != 0 || desc.page_count == 0 || (desc.page_count as usize) > MAX_PAGES_PER_DESC
    {
        return Err(AbiError::InvalidArg);
    }
    if !desc.perms.is_wx_valid() {
        return Err(AbiError::PermissionDenied);
    }

    let page_u64 = PAGE_SIZE as u64;
    let count = desc.page_count as usize;
    let byte_len = (count as u64) * page_u64;

    if (desc.src_vaddr & (page_u64 - 1)) != 0
        || desc.src_vaddr == 0
        || desc.src_vaddr.saturating_add(byte_len) >= USER_ADDR_LIMIT
    {
        return Err(AbiError::BadAddress);
    }

    // Determine target virtual range in receiver's address space.
    let dst_vaddr = if desc.dst_hint_vaddr != 0 {
        if (desc.dst_hint_vaddr & (page_u64 - 1)) != 0
            || desc.dst_hint_vaddr.saturating_add(byte_len) >= USER_ADDR_LIMIT
        {
            return Err(AbiError::BadAddress);
        }
        desc.dst_hint_vaddr
    } else {
        sched::alloc_recv_vaddr(receiver, desc.page_count).ok_or(AbiError::OutOfMemory)?
    };

    // Phase 1: Validate every source frame ownership + unmapped destination slots before mutating PTEs.
    let mut frames = [PhysFrame::<Size4KiB>::containing_address(x86_64::PhysAddr::new(0));
        MAX_PAGES_PER_DESC];
    for (i, slot) in frames.iter_mut().take(count).enumerate() {
        let off = (i as u64) * page_u64;
        let src_va = VirtAddr::new(desc.src_vaddr + off);
        let dst_va = VirtAddr::new(dst_vaddr + off);

        let src_phys = sender_space.translate_user(src_va).ok_or(AbiError::BadAddress)?;
        let frame = PhysFrame::<Size4KiB>::containing_address(src_phys);
        pmm::verify_transferable(frame, sender)?;

        if receiver_space.translate_user(dst_va).is_some() {
            return Err(AbiError::BadAddress);
        }
        *slot = frame;
    }

    let mut dst_flags = PageTableFlags::empty();
    if desc.perms.contains(PagePerms::WRITE) {
        dst_flags |= PageTableFlags::WRITABLE;
    }
    if !desc.perms.contains(PagePerms::EXEC) {
        dst_flags |= PageTableFlags::NO_EXECUTE;
    }

    // Phase 2: Atomic MMU Move — unmap from sender, flip FrameMeta owner, map into receiver.
    for (i, &frame) in frames.iter().take(count).enumerate() {
        let off = (i as u64) * page_u64;
        let src_va = VirtAddr::new(desc.src_vaddr + off);
        let dst_va = VirtAddr::new(dst_vaddr + off);

        let unmapped = sender_space
            .unmap_user_page(src_va)
            .map_err(|_| AbiError::BadAddress)?;
        debug_assert_eq!(unmapped, frame);
        tlb_batch.push(src_va.as_u64());

        pmm::commit_frame_owner(frame, sender, receiver)?;
        receiver_space
            .map_user_page(dst_va, frame, dst_flags)
            .map_err(|_| AbiError::OutOfMemory)?;
    }

    Ok(dst_vaddr)
}
