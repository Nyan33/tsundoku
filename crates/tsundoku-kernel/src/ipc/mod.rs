//! Kernel IPC: `PortRegistry`, shared `PortRing` mapping, IRQ1 event injection, and `sys_sync`.

use alloc::vec::Vec;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use spin::Mutex;
use tsundoku_abi::{
    AbiError, ControlOp, ControlPage, DEFAULT_RING_CAPACITY, IrqEventPayload, MAX_BOUND_PORTS,
    MsgSlot, NodeId, PAGE_SIZE, PortDirection, PortId, PortState, RING_SLOTS_OFFSET, RingHeader,
    SchemaId, ShishoControlCmd, ShishoControlReply, SpawnCapFlags, SyncFlags, USER_RING_BASE_VADDR,
    USER_RING_STRIDE, schema,
};
use x86_64::structures::paging::{PageTableFlags, PhysFrame, Size4KiB};
use x86_64::{PhysAddr, VirtAddr};

use crate::arch::current::{apic, ioport::IoPortCap};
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

struct ShishoChannel {
    shisho_node: NodeId,
    cmd_port: PortId,
    cmd_ring_hhdm: u64,
    reply_port: PortId,
    reply_ring_hhdm: u64,
    reply_seq: u32,
}

static REGISTRY: Mutex<PortRegistry> = Mutex::new(PortRegistry::new());
static SHISHO_CHANNEL: Mutex<Option<ShishoChannel>> = Mutex::new(None);
static IRQ1_COUNT: AtomicU32 = AtomicU32::new(0);

// M2–M4 QEMU oracle telemetry flags observed from userspace debug logs & kernel hooks.
pub static ORACLE_TIMEOUT_VERIFIED: AtomicBool = AtomicBool::new(false);
pub static ORACLE_FB_LINE_VERIFIED: AtomicBool = AtomicBool::new(false);
pub static ORACLE_ZC_TRANSFER_VERIFIED: AtomicBool = AtomicBool::new(false);
pub static ORACLE_PINGPONG_VERIFIED: AtomicBool = AtomicBool::new(false);
pub static ORACLE_UAM_RECEIVER_INTACT: AtomicBool = AtomicBool::new(false);
pub static ORACLE_UAM_RECLAIMED_FRAMES: AtomicU32 = AtomicU32::new(0);
pub static TOTAL_PAGES_TRANSFERRED: AtomicU32 = AtomicU32::new(0);
pub static ORACLE_SHISHO_READY: AtomicBool = AtomicBool::new(false);
pub static ORACLE_HOTSWAP_OK: AtomicBool = AtomicBool::new(false);
pub static ORACLE_KAGAMI_OK: AtomicBool = AtomicBool::new(false);
pub static ORACLE_M5_PCI_OK: AtomicBool = AtomicBool::new(false);
pub static ORACLE_M5_SUBTREE_DENIED_OK: AtomicBool = AtomicBool::new(false);
pub static ORACLE_M5_FSDELTA_OK: AtomicBool = AtomicBool::new(false);
pub static ORACLE_M5_BUNKOFS_256K_OK: AtomicBool = AtomicBool::new(false);
pub static ORACLE_M6_YOMI_SCRIPT_OK: AtomicBool = AtomicBool::new(false);
pub static ORACLE_M6_YOMI_PATCHBAY_OK: AtomicBool = AtomicBool::new(false);
pub static ORACLE_M7_FUDE_OK: AtomicBool = AtomicBool::new(false);
pub static ORACLE_M8_NET_DHCP_OK: AtomicBool = AtomicBool::new(false);
pub static ORACLE_M8_NET_PING_OK: AtomicBool = AtomicBool::new(false);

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

/// Sets up the privileged bidirectional `CONTROL_V1` command/reply rings for `Shisho` (slots 0 & 1).
pub fn setup_shisho_control_ports(shisho_node: NodeId) -> Result<(), &'static str> {
    let cmd_port = create_port(schema::CONTROL_V1, None)?;
    let reply_port = create_port(schema::CONTROL_V1, None)?;

    bind_port(cmd_port, shisho_node, 0, PortDirection::Output)?;
    bind_port(reply_port, shisho_node, 1, PortDirection::Input)?;

    let (cmd_ring_hhdm, reply_ring_hhdm) = hal::without_interrupts(|| {
        let reg = REGISTRY.lock();
        let c = reg.ports.iter().find(|p| p.id == cmd_port).map(|p| p.ring_hhdm_base);
        let r = reg.ports.iter().find(|p| p.id == reply_port).map(|p| p.ring_hhdm_base);
        (c.unwrap_or(0), r.unwrap_or(0))
    });

    hal::without_interrupts(|| {
        *SHISHO_CHANNEL.lock() = Some(ShishoChannel {
            shisho_node,
            cmd_port,
            cmd_ring_hhdm,
            reply_port,
            reply_ring_hhdm,
            reply_seq: 1,
        });
    });

    Ok(())
}

/// Updates `RingHeader.meta.state` (`Active` / `Paused` / `Draining` / `Closed`) on `port_id`.
pub fn set_port_state(port_id: PortId, new_state: PortState) -> Result<(), AbiError> {
    let peers = hal::without_interrupts(|| {
        let reg = REGISTRY.lock();
        let port = reg
            .ports
            .iter()
            .find(|p| p.id == port_id)
            .ok_or(AbiError::InvalidArg)?;
        // SAFETY: `ring_hhdm_base` points to a valid kernel-created `PortRing`.
        unsafe {
            let hdr = &*(port.ring_hhdm_base as *const RingHeader);
            hdr.meta.state.store(new_state as u32, Ordering::Release);
        }
        Ok((port.producer, port.consumer))
    })?;

    if new_state == PortState::Active {
        if let Some((prod_node, _)) = peers.0 {
            sched::wake_node(prod_node);
        }
        if let Some((cons_node, cons_slot)) = peers.1 {
            if let Some(cp_ptr) = sched::node_control_page(cons_node) {
                unsafe {
                    (*cp_ptr)
                        .ready_mask
                        .fetch_or(1u64 << cons_slot, Ordering::Release);
                }
            }
            sched::wake_node(cons_node);
        }
    }
    Ok(())
}

/// Atomically rewires either the producer or consumer endpoint of `port_id` to `new_node_id`,
/// preserving all queued messages and ring cursors (5-phase Hot-Swap phase 4).
pub fn rewire_port(
    port_id: PortId,
    new_node_id: NodeId,
    new_local_slot: u8,
    dir: PortDirection,
) -> Result<(), AbiError> {
    if new_local_slot as usize >= MAX_BOUND_PORTS || dir == PortDirection::Unused {
        return Err(AbiError::InvalidArg);
    }

    let ring_phys_base = hal::without_interrupts(|| {
        let mut reg = REGISTRY.lock();
        let port = reg
            .ports
            .iter_mut()
            .find(|p| p.id == port_id)
            .ok_or(AbiError::InvalidArg)?;
        match dir {
            PortDirection::Output => port.producer = Some((new_node_id, new_local_slot)),
            PortDirection::Input => port.consumer = Some((new_node_id, new_local_slot)),
            PortDirection::Unused => return Err(AbiError::InvalidArg),
        }
        Ok(port.ring_phys_base)
    })?;

    let space = sched::node_address_space(new_node_id).ok_or(AbiError::InvalidArg)?;
    let ring_vaddr = USER_RING_BASE_VADDR + u64::from(new_local_slot) * USER_RING_STRIDE;
    let flags = PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;

    for i in 0..RING_PAGES {
        let off = (i * PAGE_SIZE) as u64;
        let va = VirtAddr::new(ring_vaddr + off);
        if space.translate_user(va).is_some() {
            let _ = space.unmap_user_page(va);
        }
        let frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(ring_phys_base + off));
        space
            .map_user_page(va, frame, flags)
            .map_err(|_| AbiError::OutOfMemory)?;
    }

    let cp_ptr = sched::node_control_page(new_node_id).ok_or(AbiError::InvalidArg)?;
    // SAFETY: `cp_ptr` is the node's HHDM-mapped 4 KiB ControlPage.
    unsafe {
        let cp = &mut *cp_ptr;
        cp.bound_ports[new_local_slot as usize] = port_id;
        cp.port_vaddrs[new_local_slot as usize] = ring_vaddr;
        cp.port_dirs[new_local_slot as usize] = dir as u8;
    }

    Ok(())
}

fn pop_slot_kernel(ring_hhdm_base: u64) -> Option<MsgSlot> {
    // SAFETY: `ring_hhdm_base` points to a valid kernel-created `PortRing`.
    unsafe {
        let hdr = &*(ring_hhdm_base as *const RingHeader);
        let cap_mask = hdr.meta.capacity_mask;
        let head = hdr.consumer.head.load(Ordering::Relaxed);
        let tail = hdr.producer.tail.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let idx = (head & cap_mask) as usize;
        let slots = (ring_hhdm_base as *const u8).add(RING_SLOTS_OFFSET) as *const MsgSlot;
        let slot = ptr::read_volatile(slots.add(idx));
        hdr.consumer
            .head
            .store(head.wrapping_add(1), Ordering::Release);
        Some(slot)
    }
}

fn process_shisho_commands(cp_ptr: *mut ControlPage) {
    let channel_info = hal::without_interrupts(|| {
        let guard = SHISHO_CHANNEL.lock();
        guard.as_ref().map(|c| (c.cmd_ring_hhdm, c.reply_ring_hhdm, c.reply_port))
    });
    let Some((cmd_ring, reply_ring, _reply_port)) = channel_info else {
        return;
    };

    let mut pushed_reply = false;
    while let Some(slot) = pop_slot_kernel(cmd_ring) {
        let req_seq = slot.seq;
        let reply = match ShishoControlCmd::from_msg_slot(&slot) {
            Some(cmd) => execute_shisho_cmd(req_seq, &cmd),
            None => ShishoControlReply {
                req_seq,
                status: AbiError::InvalidArg.to_syscall_ret() as i32,
                value0: 0,
                value1: 0,
            },
        };

        let reply_seq = hal::without_interrupts(|| {
            let mut guard = SHISHO_CHANNEL.lock();
            if let Some(ch) = guard.as_mut() {
                let s = ch.reply_seq;
                ch.reply_seq = ch.reply_seq.wrapping_add(1);
                s
            } else {
                1
            }
        });

        if let Ok(reply_slot) = reply.to_msg_slot(reply_seq)
            && push_slot_kernel(reply_ring, reply_slot)
        {
            pushed_reply = true;
        }
    }

    if pushed_reply {
        // Mark reply slot 1 ready in Shisho's own ControlPage.
        // SAFETY: Valid HHDM ControlPage pointer for Shisho.
        unsafe {
            (*cp_ptr).ready_mask.fetch_or(1u64 << 1, Ordering::Release);
        }
    }
}

fn execute_shisho_cmd(req_seq: u32, cmd: &ShishoControlCmd) -> ShishoControlReply {
    let Some(op) = ControlOp::from_u16(cmd.op) else {
        return ShishoControlReply {
            req_seq,
            status: AbiError::InvalidArg.to_syscall_ret() as i32,
            value0: 0,
            value1: 0,
        };
    };

    match op {
        ControlOp::SpawnNode => {
            let Some(name) = cmd.name_str() else {
                return err_reply(req_seq, AbiError::InvalidArg);
            };
            let Some(bytes) = crate::find_boot_module_bytes(name) else {
                return err_reply(req_seq, AbiError::InvalidArg);
            };
            let caps = SpawnCapFlags::from_bits_truncate(cmd.flags);
            let mut io_caps = Vec::new();
            if caps.contains(SpawnCapFlags::PS2_IOPORTS) {
                io_caps.push(IoPortCap::single(0x60));
                io_caps.push(IoPortCap::single(0x64));
            }
            if caps.contains(SpawnCapFlags::PCI_CONFIG) {
                io_caps.push(IoPortCap::range(0x0CF8, 8));
            }
            let mut grant_dma = caps.contains(SpawnCapFlags::DMA_BUFFER);
            let mut pci_dev = None;
            if caps.contains(SpawnCapFlags::VIRTIO_BLK) {
                let Some(dev) = crate::arch::current::pci::find_virtio_blk_writable() else {
                    return err_reply(req_seq, AbiError::InvalidArg);
                };
                if dev.bar0_is_io != 0 && dev.bar0_addr > 0 && dev.bar0_size > 0 {
                    io_caps.push(IoPortCap::range(dev.bar0_addr as u16, dev.bar0_size as u16));
                }
                grant_dma = true;
                pci_dev = Some(dev);
            } else if caps.contains(SpawnCapFlags::VIRTIO_NET) {
                let Some(dev) = crate::arch::current::pci::find_virtio_net() else {
                    return err_reply(req_seq, AbiError::InvalidArg);
                };
                if dev.bar0_is_io != 0 && dev.bar0_addr > 0 && dev.bar0_size > 0 {
                    io_caps.push(IoPortCap::range(dev.bar0_addr as u16, dev.bar0_size as u16));
                }
                grant_dma = true;
                pci_dev = Some(dev);
            }
            let fb_mmio = if caps.contains(SpawnCapFlags::FRAMEBUFFER_MMIO) {
                crate::primary_framebuffer().map(|fb| {
                    (
                        fb.phys_base,
                        fb.size,
                        fb.width,
                        fb.height,
                        fb.pitch,
                        fb.bpp,
                    )
                })
            } else {
                None
            };
            match sched::spawn_user_node_ext(name, bytes, &io_caps, fb_mmio, grant_dma, pci_dev) {
                Ok(node_id) => ok_reply(req_seq, node_id.0, 0),
                Err(_) => err_reply(req_seq, AbiError::OutOfMemory),
            }
        }
        ControlOp::DestroyNode => match sched::destroy_node(NodeId(cmd.arg0)) {
            Ok(()) => ok_reply(req_seq, 0, 0),
            Err(e) => err_reply(req_seq, e),
        },
        ControlOp::CreatePort => {
            let irq_gsi = if cmd.arg_u32 == ShishoControlCmd::NO_IRQ_GSI {
                None
            } else {
                Some(cmd.arg_u32)
            };
            match create_port(SchemaId(cmd.arg0), irq_gsi) {
                Ok(port_id) => ok_reply(req_seq, port_id.0, 0),
                Err(_) => err_reply(req_seq, AbiError::OutOfMemory),
            }
        }
        ControlOp::BindPort => {
            let dir = PortDirection::from_u8(cmd.flags as u8);
            match bind_port(
                PortId(cmd.arg0),
                NodeId(cmd.arg1),
                cmd.arg_u32 as u8,
                dir,
            ) {
                Ok(()) => ok_reply(req_seq, 0, 0),
                Err(_) => err_reply(req_seq, AbiError::InvalidArg),
            }
        }
        ControlOp::SetPortState => {
            let Some(state) = PortState::from_u32(cmd.arg_u32) else {
                return err_reply(req_seq, AbiError::InvalidArg);
            };
            match set_port_state(PortId(cmd.arg0), state) {
                Ok(()) => ok_reply(req_seq, 0, 0),
                Err(e) => err_reply(req_seq, e),
            }
        }
        ControlOp::RewirePort => {
            let dir = PortDirection::from_u8(cmd.flags as u8);
            match rewire_port(
                PortId(cmd.arg0),
                NodeId(cmd.arg1),
                cmd.arg_u32 as u8,
                dir,
            ) {
                Ok(()) => ok_reply(req_seq, 0, 0),
                Err(e) => err_reply(req_seq, e),
            }
        }
        ControlOp::QueryNodeStatus => {
            let alive = u64::from(sched::is_node_alive(NodeId(cmd.arg0)));
            ok_reply(req_seq, alive, 0)
        }
        ControlOp::Shutdown => {
            crate::klog!("HON", "Shutdown requested by Shisho; powering off.");
            crate::arch::current::debug_exit::exit_qemu(
                crate::arch::current::debug_exit::QemuExitCode::Success,
            );
        }
        ControlOp::QuerySysInfo => match cmd.arg_u32 {
            0 => {
                let st = pmm::stats().unwrap_or(pmm::PmmStats {
                    total_frames: 0,
                    free_frames: 0,
                    kernel_frames: 0,
                    reclaimable_frames: 0,
                    reserved_frames: 0,
                });
                ok_reply(req_seq, st.total_frames as u64, st.free_frames as u64)
            }
            1 => ok_reply(
                req_seq,
                apic::monotonic_ns() / 1_000_000,
                apic::tsc_mhz(),
            ),
            2 => ok_reply(
                req_seq,
                u64::from(TOTAL_PAGES_TRANSFERRED.load(Ordering::Relaxed)),
                sched::active_user_node_count(),
            ),
            3 => {
                let kframes = pmm::stats().map_or(0, |s| s.kernel_frames as u64);
                let (w, h, bpp) = crate::primary_framebuffer()
                    .map_or((0u64, 0u64, 0u64), |fb| {
                        (u64::from(fb.width), u64::from(fb.height), u64::from(fb.bpp))
                    });
                ok_reply(req_seq, w | (h << 32), bpp | (kframes << 32))
            }
            4 => {
                let (unix_secs, sub_ms) = crate::arch::current::rtc::now_unix();
                ok_reply(req_seq, unix_secs, sub_ms)
            }
            5 => {
                let info = crate::arch::current::cpuid::probe();
                let (w0, w1) = crate::arch::current::cpuid::pack_16(&info.brand[0..16]);
                ok_reply(req_seq, w0, w1)
            }
            6 => {
                let info = crate::arch::current::cpuid::probe();
                let (w0, w1) = crate::arch::current::cpuid::pack_16(&info.brand[16..32]);
                ok_reply(req_seq, w0, w1)
            }
            7 => {
                let info = crate::arch::current::cpuid::probe();
                let (w0, w1) = crate::arch::current::cpuid::pack_16(&info.brand[32..48]);
                ok_reply(req_seq, w0, w1)
            }
            8 => {
                let info = crate::arch::current::cpuid::probe();
                let mut v = [0u8; 16];
                v[0..12].copy_from_slice(&info.vendor);
                v[12..16].copy_from_slice(&info.features.to_le_bytes());
                let (w0, w1) = crate::arch::current::cpuid::pack_16(&v);
                ok_reply(req_seq, w0, w1)
            }
            9 => {
                let info = crate::arch::current::cpuid::probe();
                let mut v = [0u8; 16];
                v[0..12].copy_from_slice(&info.hypervisor);
                let online = crate::arch::current::smp::online_cpus() as u16;
                let cpus = online.max(info.logical_cpus);
                let meta = u32::from(cpus)
                    | (u32::from(info.family) << 16)
                    | (u32::from(info.model) << 24);
                v[12..16].copy_from_slice(&meta.to_le_bytes());
                let (w0, w1) = crate::arch::current::cpuid::pack_16(&v);
                ok_reply(req_seq, w0, w1)
            }
            10 => {
                let (reclaimable, kernel_f) = pmm::stats()
                    .map_or((0u64, 0u64), |s| {
                        (s.reclaimable_frames as u64, s.kernel_frames as u64)
                    });
                let is_release = if cfg!(debug_assertions) { 0u64 } else { 1u64 };
                ok_reply(req_seq, reclaimable | (is_release << 63), kernel_f)
            }
            _ => err_reply(req_seq, AbiError::InvalidArg),
        },
        ControlOp::ReadKernelLog => {
            let mut chunk = [0u8; 8];
            let (n, total) =
                crate::arch::current::serial::read_dmesg(cmd.arg_u32 as usize, &mut chunk);
            let packed = u64::from_le_bytes(chunk);
            ok_reply(req_seq, packed, (n as u64) | ((total as u64) << 32))
        }
        ControlOp::GetEntropy => {
            let w0 = crate::arch::current::rng::next_u64();
            let w1 = crate::arch::current::rng::next_u64();
            ok_reply(req_seq, w0, w1)
        }
        ControlOp::SetNodeQos => {
            let Some(qos) = tsundoku_abi::NodeQos::from_u8(cmd.arg_u32 as u8) else {
                return err_reply(req_seq, AbiError::InvalidArg);
            };
            match sched::set_node_qos(NodeId(cmd.arg0), qos) {
                Ok(()) => ok_reply(req_seq, 0, 0),
                Err(e) => err_reply(req_seq, e),
            }
        }
        ControlOp::SetNodePaused => {
            let paused = cmd.arg_u32 != 0;
            match sched::set_node_paused(NodeId(cmd.arg0), paused) {
                Ok(()) => ok_reply(req_seq, 0, 0),
                Err(e) => err_reply(req_seq, e),
            }
        }
        ControlOp::QueryNodeStats => match sched::query_node_stats(NodeId(cmd.arg0)) {
            Ok((cpu_ticks, syscalls, owned_pages, qos, state_code)) => {
                let v0 = (cpu_ticks & 0xFFFF_FFFF) | ((syscalls & 0xFFFF_FFFF) << 32);
                let v1 = (owned_pages & 0xFFFF_FFFF)
                    | (u64::from(qos) << 32)
                    | (u64::from(state_code) << 40);
                ok_reply(req_seq, v0, v1)
            }
            Err(e) => err_reply(req_seq, e),
        },
    }
}

#[inline]
const fn ok_reply(req_seq: u32, value0: u64, value1: u64) -> ShishoControlReply {
    ShishoControlReply {
        req_seq,
        status: 0,
        value0,
        value1,
    }
}

#[inline]
const fn err_reply(req_seq: u32, err: AbiError) -> ShishoControlReply {
    ShishoControlReply {
        req_seq,
        status: err.to_syscall_ret() as i32,
        value0: 0,
        value1: 0,
    }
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
    sched::record_current_syscall();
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
    let shisho_cmd_match = hal::without_interrupts(|| {
        let guard = SHISHO_CHANNEL.lock();
        guard
            .as_ref()
            .filter(|c| c.shisho_node == sender_node)
            .map(|c| c.cmd_port)
    });

    // Gather `(port_id, ring_hhdm, transfer_tail, consumer_node, consumer_slot)` without holding REGISTRY
    // across MMU transfer operations.
    let mut work: [(PortId, u64, u32, NodeId, u8); 16] =
        [(PortId(0), 0, 0, NodeId(0), 0); 16];
    let mut work_count = 0usize;
    let mut run_shisho_cmds = false;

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
            if shisho_cmd_match == Some(port_id) {
                run_shisho_cmds = true;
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

    if run_shisho_cmds {
        process_shisho_commands(cp_ptr);
    }

    for &(port_id, ring_hhdm, mut t_tail, consumer_node, consumer_slot) in &work[..work_count] {
        let batch = match transfer::process_port_transfers(
            sender_node,
            consumer_node,
            ring_hhdm,
            &mut t_tail,
        ) {
            Ok(b) => b,
            Err(e) => {
                crate::klog!(
                    "XFER",
                    "port {} ({} -> {}) transfer error: {:?}",
                    port_id.0,
                    sender_node.0,
                    consumer_node.0,
                    e
                );
                return Err(e);
            }
        };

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

/// Observes diagnostic markers emitted by Ring 3 nodes during M2–M4 QEMU oracle testing.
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
    if node_name == "shisho" && msg.contains("SHISHO_BOOT_GRAPH_READY") {
        ORACLE_SHISHO_READY.store(true, Ordering::SeqCst);
    }
    if node_name == "shisho" && msg.contains("M4_HOTSWAP_100_OK") {
        ORACLE_HOTSWAP_OK.store(true, Ordering::SeqCst);
    }
    if node_name == "shisho" && msg.contains("M4_KAGAMI_REPLAY_20_OK") {
        ORACLE_KAGAMI_OK.store(true, Ordering::SeqCst);
    }
    if node_name == "shisho" && msg.contains("M5_PCI_SCAN_OK") {
        ORACLE_M5_PCI_OK.store(true, Ordering::SeqCst);
    }
    if node_name == "shisho" && msg.contains("M5_SUBTREE_DENIED_OK") {
        ORACLE_M5_SUBTREE_DENIED_OK.store(true, Ordering::SeqCst);
    }
    if node_name == "shisho" && msg.contains("M5_FSDELTA_OK") {
        ORACLE_M5_FSDELTA_OK.store(true, Ordering::SeqCst);
    }
    if node_name == "shisho" && msg.contains("M5_BUNKOFS_256K_OK") {
        ORACLE_M5_BUNKOFS_256K_OK.store(true, Ordering::SeqCst);
    }
    if node_name == "yomi" && msg.contains("M6_YOMI_SCRIPT_OK") {
        ORACLE_M6_YOMI_SCRIPT_OK.store(true, Ordering::SeqCst);
    }
    if node_name == "yomi" && msg.contains("M6_YOMI_PATCHBAY_OK") {
        ORACLE_M6_YOMI_PATCHBAY_OK.store(true, Ordering::SeqCst);
    }
    if node_name == "fude" && msg.contains("M7_FUDE_EXITED_OK") {
        ORACLE_M7_FUDE_OK.store(true, Ordering::SeqCst);
    }
    if node_name == "net-stack" && msg.contains("M8_NET_DHCP_OK") {
        ORACLE_M8_NET_DHCP_OK.store(true, Ordering::SeqCst);
    }
    if node_name == "shisho" && msg.contains("M8_NET_PING_OK") {
        ORACLE_M8_NET_PING_OK.store(true, Ordering::SeqCst);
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
