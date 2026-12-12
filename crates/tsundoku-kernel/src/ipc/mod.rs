//! Kernel IPC: `PortRegistry`, shared `PortRing` mapping, IRQ1 event injection, and `sys_sync`.

use alloc::vec::Vec;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use spin::Mutex;
use tsundoku_abi::{
    AbiError, ControlPage, DEFAULT_RING_CAPACITY, IrqEventPayload, MAX_BOUND_PORTS, MsgSlot,
    NodeId, PAGE_SIZE, PortDirection, PortId, RING_SLOTS_OFFSET, RingHeader, SchemaId, SyncFlags,
    USER_RING_BASE_VADDR, USER_RING_STRIDE, schema,
};
use x86_64::structures::paging::{PageTableFlags, PhysFrame, Size4KiB};
use x86_64::{PhysAddr, VirtAddr};

use crate::arch::current::apic;
use crate::hal;
use crate::mm::{pmm, transfer};
use crate::sched;

/// 3 contiguous 4 KiB pages hold `RingHeader` (192 B) + 128 `MsgSlot`s (8192 B) = 8384 B.
const RING_PAGES: usize = 3;

struct PortRecord {
    id: PortId,
    #[allow(dead_code)]
    schema_id: SchemaId,
    ring_phys_base: u64,
    ring_hhdm_base: u64,
    transfer_tail: u32,
    producer: Option<(NodeId, u8)>,
    consumer: Option<(NodeId, u8)>,
    irq_gsi: Option<u32>,
    irq_seq: u32,
}

struct PortRegistry {
    next_port_id: u64,
    ports: Vec<PortRecord>,
}

impl PortRegistry {
    const fn new() -> Self {
        Self {
            next_port_id: 1,
            ports: Vec::new(),
        }
    }
}

static REGISTRY: Mutex<PortRegistry> = Mutex::new(PortRegistry::new());
static IRQ1_COUNT: AtomicU32 = AtomicU32::new(0);

// M2–M3 QEMU oracle telemetry flags observed from userspace debug logs & kernel hooks.
pub static ORACLE_TIMEOUT_VERIFIED: AtomicBool = AtomicBool::new(false);
pub static ORACLE_FB_LINE_VERIFIED: AtomicBool = AtomicBool::new(false);
pub static ORACLE_ZC_TRANSFER_VERIFIED: AtomicBool = AtomicBool::new(false);
pub static ORACLE_PINGPONG_VERIFIED: AtomicBool = AtomicBool::new(false);
pub static ORACLE_UAM_RECEIVER_INTACT: AtomicBool = AtomicBool::new(false);
pub static ORACLE_UAM_RECLAIMED_FRAMES: AtomicU32 = AtomicU32::new(0);
pub static TOTAL_PAGES_TRANSFERRED: AtomicU32 = AtomicU32::new(0);

/// Creates a new shared SPSC `PortRing` backed by contiguous zeroed physical frames.
pub fn create_port(schema_id: SchemaId, irq_gsi: Option<u32>) -> Result<PortId, &'static str> {
    let base_frame = pmm::alloc_contiguous_frames(RING_PAGES)
        .ok_or("out of contiguous physical frames for PortRing")?;
    let ring_phys_base = base_frame.start_address().as_u64();
    let ring_hhdm_base = pmm::hhdm_offset().wrapping_add(ring_phys_base);

    hal::without_interrupts(|| {
        let mut reg = REGISTRY.lock();
        let id = PortId(reg.next_port_id);
        reg.next_port_id += 1;

        // SAFETY: `ring_hhdm_base` points to freshly allocated `RING_PAGES * 4096` zeroed RAM.
        unsafe {
            let hdr_ptr = ring_hhdm_base as *mut RingHeader;
            ptr::write(
                hdr_ptr,
                RingHeader::new(schema_id, id, DEFAULT_RING_CAPACITY as u32),
            );
        }

        reg.ports.push(PortRecord {
            id,
            schema_id,
            ring_phys_base,
            ring_hhdm_base,
            transfer_tail: 0,
            producer: None,
            consumer: None,
            irq_gsi,
            irq_seq: 1,
        });
        Ok(id)
    })
}

/// Maps `port_id` into `node_id`'s address space at local slot `local_slot` as producer or consumer.
pub fn bind_port(
    port_id: PortId,
    node_id: NodeId,
    local_slot: u8,
    dir: PortDirection,
) -> Result<(), &'static str> {
    if local_slot as usize >= MAX_BOUND_PORTS || dir == PortDirection::Unused {
        return Err("invalid port slot or direction");
    }

    let ring_phys_base = hal::without_interrupts(|| {
        let mut reg = REGISTRY.lock();
        let port = reg
            .ports
            .iter_mut()
            .find(|p| p.id == port_id)
            .ok_or("port not found")?;
        match dir {
            PortDirection::Output => port.producer = Some((node_id, local_slot)),
            PortDirection::Input => port.consumer = Some((node_id, local_slot)),
            PortDirection::Unused => return Err("unused port direction"),
        }
        Ok(port.ring_phys_base)
    })?;

    let space = sched::node_address_space(node_id).ok_or("target node not found")?;
    let ring_vaddr = USER_RING_BASE_VADDR + u64::from(local_slot) * USER_RING_STRIDE;
    let flags = PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;

    for i in 0..RING_PAGES {
        let off = (i * PAGE_SIZE) as u64;
        let frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(ring_phys_base + off));
        space.map_user_page(VirtAddr::new(ring_vaddr + off), frame, flags)?;
    }

    let cp_ptr = sched::node_control_page(node_id).ok_or("node control page missing")?;
    // SAFETY: `cp_ptr` is the node's HHDM-mapped 4 KiB ControlPage.
    unsafe {
        let cp = &mut *cp_ptr;
        cp.bound_ports[local_slot as usize] = port_id;
        cp.port_vaddrs[local_slot as usize] = ring_vaddr;
        cp.port_dirs[local_slot as usize] = dir as u8;
    }

    Ok(())
}

/// Pushes an `IrqEventPayload` into the port bound to `gsi` and wakes its consumer node.
///
/// When `injected_byte` is `Some(scancode)`, embeds it in `IrqEventPayload` (used by M2 oracle);
/// when `None`, the Ring 3 `kbd-ps2` driver reads hardware port `0x60` via its `IoPortCap`.
pub fn deliver_irq(gsi: u32, injected_byte: Option<u8>) {
    let wake_target = hal::without_interrupts(|| {
        let mut reg = REGISTRY.lock();
        let Some(port) = reg.ports.iter_mut().find(|p| p.irq_gsi == Some(gsi)) else {
            return None;
        };
        let (consumer_node, consumer_slot) = port.consumer?;

        let count = IRQ1_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        let payload = IrqEventPayload {
            gsi,
            count,
            timestamp_ns: apic::monotonic_ns(),
            raw_byte: injected_byte.unwrap_or(0),
            has_raw_byte: u8::from(injected_byte.is_some()),
            _reserved: [0; 6],
        };
        let seq = port.irq_seq;
        port.irq_seq = port.irq_seq.wrapping_add(1);

        if let Ok(slot) = payload.to_msg_slot(seq) {
            let pushed = push_slot_kernel(port.ring_hhdm_base, slot);
            if pushed {
                return Some((consumer_node, consumer_slot));
            }
        }
        None
    });

    if let Some((consumer_node, consumer_slot)) = wake_target {
        if let Some(cp_ptr) = sched::node_control_page(consumer_node) {
            // SAFETY: Valid HHDM ControlPage pointer.
            unsafe {
                (*cp_ptr)
                    .ready_mask
                    .fetch_or(1u64 << consumer_slot, Ordering::Release);
            }
        }
        sched::wake_node(consumer_node);
    }
}

fn push_slot_kernel(ring_hhdm_base: u64, slot: MsgSlot) -> bool {
    // SAFETY: `ring_hhdm_base` points to a valid kernel-created `PortRing`.
    unsafe {
        let header = &*(ring_hhdm_base as *const RingHeader);
        let cap_mask = header.meta.capacity_mask;
        let capacity = cap_mask + 1;
        let tail = header.producer.tail.load(Ordering::Relaxed);
        let head = header.consumer.head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= capacity {
            return false;
        }
        let idx = (tail & cap_mask) as usize;
        let slots = (ring_hhdm_base as *mut u8).add(RING_SLOTS_OFFSET) as *mut MsgSlot;
        ptr::write_volatile(slots.add(idx), slot);
        header
            .producer
            .tail
            .store(tail.wrapping_add(1), Ordering::Release);
        true
    }
}

fn ring_has_unread(ring_hhdm_base: u64) -> bool {
    // SAFETY: `ring_hhdm_base` points to a valid kernel-created `PortRing`.
    unsafe {
        let header = &*(ring_hhdm_base as *const RingHeader);
        let head = header.consumer.head.load(Ordering::Acquire);
        let tail = header.producer.tail.load(Ordering::Acquire);
        head != tail
    }
}

/// Core `sys_sync(wait_mask, flags, timeout_ns)` Ring 0 handler.
pub fn handle_sys_sync(wait_mask: u64, raw_flags: u32, timeout_ns: u64) -> i64 {
    let flags = SyncFlags::from_bits_truncate(raw_flags);
    let current_node = sched::current_node_id();
    let Some(cp_ptr) = sched::node_control_page(current_node) else {
        return AbiError::InvalidArg.to_syscall_ret();
    };

    // Step 1: Process pending Zero-Copy PAGE_TRANSFER batches & flush notifications to peers.
    let notify_mask = unsafe { (*cp_ptr).notify_mask.swap(0, Ordering::AcqRel) };
    if notify_mask != 0
        && let Err(err) = flush_notifications(current_node, cp_ptr, notify_mask)
    {
        return err.to_syscall_ret();
    }

    if flags.contains(SyncFlags::NOTIFY_ONLY) {
        return 0;
    }

    let wait_all = flags.contains(SyncFlags::WAIT_ALL);
    let deadline_tick = if timeout_ns == 0 {
        Some(0)
    } else if timeout_ns == u64::MAX {
        None
    } else {
        let delta_ticks = timeout_ns.div_ceil(10_000_000).max(1);
        Some(apic::ticks().saturating_add(delta_ticks))
    };

    loop {
        let ready = collect_ready_bits(cp_ptr, wait_mask);
        let satisfied = if wait_mask == 0 {
            false
        } else if wait_all {
            (ready & wait_mask) == wait_mask
        } else {
            (ready & wait_mask) != 0
        };

        if satisfied {
            let returned = ready & wait_mask;
            // SAFETY: Valid HHDM ControlPage pointer.
            unsafe {
                (*cp_ptr)
                    .ready_mask
                    .fetch_and(!returned, Ordering::AcqRel);
            }
            return returned as i64;
        }

        if timeout_ns == 0 {
            return AbiError::WouldBlock.to_syscall_ret();
        }

        if let Some(deadline) = deadline_tick
            && apic::ticks() >= deadline
        {
            return AbiError::TimedOut.to_syscall_ret();
        }

        sched::block_current(wait_mask, wait_all, deadline_tick);
    }
}

fn flush_notifications(
    sender_node: NodeId,
    cp_ptr: *mut ControlPage,
    notify_mask: u64,
) -> Result<(), AbiError> {
    // Gather `(port_id, ring_hhdm, transfer_tail, consumer_node, consumer_slot)` without holding REGISTRY
    // across MMU transfer operations.
    let mut work: [(PortId, u64, u32, NodeId, u8); 16] =
        [(PortId(0), 0, 0, NodeId(0), 0); 16];
    let mut work_count = 0usize;

    hal::without_interrupts(|| {
        let reg = REGISTRY.lock();
        // SAFETY: Valid HHDM ControlPage pointer.
        let cp = unsafe { &*cp_ptr };

        for slot in 0..MAX_BOUND_PORTS {
            if (notify_mask & (1u64 << slot)) == 0 {
                continue;
            }
            let port_id = cp.bound_ports[slot];
            if port_id.0 == 0 {
                continue;
            }
            if let Some(port) = reg.ports.iter().find(|p| p.id == port_id)
                && let Some((consumer_node, consumer_slot)) = port.consumer
                && work_count < work.len()
            {
                work[work_count] = (
                    port_id,
                    port.ring_hhdm_base,
                    port.transfer_tail,
                    consumer_node,
                    consumer_slot,
                );
                work_count += 1;
            }
        }
    });

    for &(port_id, ring_hhdm, mut t_tail, consumer_node, consumer_slot) in &work[..work_count] {
        let batch = transfer::process_port_transfers(
            sender_node,
            consumer_node,
            ring_hhdm,
            &mut t_tail,
        )?;

        if batch.pages_moved > 0 {
            TOTAL_PAGES_TRANSFERRED.fetch_add(batch.pages_moved as u32, Ordering::Relaxed);
        }

        hal::without_interrupts(|| {
            let mut reg = REGISTRY.lock();
            if let Some(port) = reg.ports.iter_mut().find(|p| p.id == port_id) {
                port.transfer_tail = t_tail;
            }
        });

        if let Some(peer_cp) = sched::node_control_page(consumer_node) {
            // SAFETY: Valid HHDM ControlPage pointer.
            unsafe {
                (*peer_cp)
                    .ready_mask
                    .fetch_or(1u64 << consumer_slot, Ordering::Release);
            }
        }
        sched::wake_node(consumer_node);
    }

    Ok(())
}

fn collect_ready_bits(cp_ptr: *mut ControlPage, wait_mask: u64) -> u64 {
    if wait_mask == 0 {
        return 0;
    }

    // SAFETY: Valid HHDM ControlPage pointer.
    let mut ready = unsafe { (*cp_ptr).ready_mask.load(Ordering::Acquire) } & wait_mask;

    // Also inspect backing rings directly so unread messages never suffer lost-wakeup races.
    hal::without_interrupts(|| {
        let reg = REGISTRY.lock();
        let cp = unsafe { &*cp_ptr };
        for slot in 0..MAX_BOUND_PORTS {
            let bit = 1u64 << slot;
            if (wait_mask & bit) == 0 || (ready & bit) != 0 {
                continue;
            }
            if cp.port_dirs[slot] != PortDirection::Input as u8 {
                continue;
            }
            let port_id = cp.bound_ports[slot];
            if let Some(port) = reg.ports.iter().find(|p| p.id == port_id)
                && ring_has_unread(port.ring_hhdm_base)
            {
                ready |= bit;
            }
        }
    });

    ready
}

/// Observes diagnostic markers emitted by Ring 3 nodes during M2–M3 QEMU oracle testing.
pub fn observe_user_debug_log(node_name: &str, msg: &str) {
    if msg.contains("M2_SYNC_TIMEOUT_OK") {
        ORACLE_TIMEOUT_VERIFIED.store(true, Ordering::SeqCst);
    }
    if node_name == "fb-console" && msg.contains("M2_FB_RENDERED:tsundoku") {
        ORACLE_FB_LINE_VERIFIED.store(true, Ordering::SeqCst);
    }
    if node_name == "fb-console" && msg.contains("M3_ZC_TRANSFER_OK") {
        ORACLE_ZC_TRANSFER_VERIFIED.store(true, Ordering::SeqCst);
    }
    if node_name == "router-demo" && msg.contains("M3_PINGPONG_OK") {
        ORACLE_PINGPONG_VERIFIED.store(true, Ordering::SeqCst);
    }
    if node_name == "fb-console" && msg.contains("M3_UAM_RECEIVER_INTACT") {
        ORACLE_UAM_RECEIVER_INTACT.store(true, Ordering::SeqCst);
    }
}

/// Records reclaimed owned frames when a faulting node is terminated.
pub fn record_dead_node_reclaim(node_name: &str, reclaimed: usize) {
    if node_name == "uam-probe" {
        ORACLE_UAM_RECLAIMED_FRAMES.store(reclaimed as u32, Ordering::SeqCst);
    }
}

/// Convenience helper for creating the PS/2 IRQ1 input port.
pub fn create_irq1_port() -> Result<PortId, &'static str> {
    create_port(schema::IRQ_EVENT_V1, Some(1))
}
