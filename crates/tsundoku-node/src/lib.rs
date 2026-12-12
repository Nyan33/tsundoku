#![no_std]

//! Userspace runtime primitives (`Shiori`) for Tsundoku OS Patchbay graph nodes.

use core::ptr;
use core::sync::atomic::Ordering;

pub use tsundoku_abi as abi;
pub use tsundoku_abi::{
    AbiError, BannerFrameMeta, BlkIoOp, BlkIoPageMeta, BlkIoReply, BlkIoRequest, ConsoleTextChunk,
    ControlOp, ControlPage, DmaRegionMeta, FrameCapId, FramebufferMeta, FsDeltaEvent, FsDeltaKind,
    FsRpcOp, FsRpcPageMeta, FsRpcReply, FsRpcRequest, IrqEventPayload, KeyEventPayload,
    KeyModifiers, MAX_BOUND_PORTS, MsgFlags, MsgSlot, NetPacketMeta, NodeId, NodeQos, PAGE_SIZE,
    PagePerms, PageTransferDesc, PciDeviceMeta, PortDirection, PortId, PortState, RING_SLOTS_OFFSET,
    RingHeader, SYS_DEBUG_LOG_NR, SYS_SYNC_NR, SchemaId, ShishoControlCmd, ShishoControlReply,
    SpawnCapFlags, SyncFlags, WaitMask, schema,
};

/// Invokes the single Tsundoku OS synchronization syscall (`sys_sync`).
///
/// On bare-metal `x86_64` (`target_os = "none"`), executes `syscall`:
/// - `rax` = `SYS_SYNC_NR` (0)
/// - `rdi` = `wait_mask`
/// - `rsi` = `flags`
/// - `rdx` = `timeout_ns`
#[inline]
pub fn sys_sync(
    wait_mask: WaitMask,
    flags: SyncFlags,
    timeout_ns: u64,
) -> Result<WaitMask, AbiError> {
    #[cfg(all(target_arch = "x86_64", target_os = "none"))]
    {
        let raw_ret: i64;
        // SAFETY: `syscall` enters Ring 0 `sys_sync` handler preserving callee-saved registers.
        unsafe {
            core::arch::asm!(
                "syscall",
                in("rax") SYS_SYNC_NR,
                in("rdi") wait_mask.0,
                in("rsi") flags.bits() as u64,
                in("rdx") timeout_ns,
                lateout("rax") raw_ret,
                out("rcx") _,
                out("r11") _,
                options(nostack),
            );
        }
        AbiError::decode_syscall_ret(raw_ret)
    }

    #[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
    {
        let _ = (wait_mask, timeout_ns);
        if flags.contains(SyncFlags::NOTIFY_ONLY) {
            Ok(WaitMask::EMPTY)
        } else {
            Err(AbiError::WouldBlock)
        }
    }
}

/// Temporary M2 bootstrap diagnostic log helper (writes a short UTF-8 message to kernel COM1).
#[inline]
pub fn sys_debug_log(msg: &str) {
    #[cfg(all(target_arch = "x86_64", target_os = "none"))]
    {
        let _raw_ret: i64;
        // SAFETY: `msg` points to valid readable memory for `msg.len()` bytes.
        unsafe {
            core::arch::asm!(
                "syscall",
                in("rax") SYS_DEBUG_LOG_NR,
                in("rdi") msg.as_ptr() as u64,
                in("rsi") msg.len() as u64,
                in("rdx") 0u64,
                lateout("rax") _raw_ret,
                out("rcx") _,
                out("r11") _,
                options(nostack),
            );
        }
    }

    #[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
    {
        let _ = msg;
    }
}

/// Lock-free SPSC consumer endpoint over a shared `PortRing`.
pub struct RingReader {
    header: *const RingHeader,
    slots: *const MsgSlot,
    capacity_mask: u32,
}

impl RingReader {
    /// Creates a [`RingReader`] from the base address of a mapped `PortRing` memory region.
    ///
    /// # Safety
    /// `ring_base` must point to a valid, shared-memory `PortRing` (`RingHeader` followed by
    /// `capacity_mask + 1` contiguous `MsgSlot` entries) that outlives this reader.
    pub unsafe fn from_raw(ring_base: *const u8) -> Option<Self> {
        if ring_base.is_null() {
            return None;
        }
        let header = ring_base as *const RingHeader;
        let capacity_mask = unsafe { (*header).meta.capacity_mask };
        let capacity = (capacity_mask as usize).checked_add(1)?;
        if !capacity.is_power_of_two() || capacity == 0 {
            return None;
        }
        let slots = unsafe { ring_base.add(RING_SLOTS_OFFSET) as *const MsgSlot };
        Some(Self {
            header,
            slots,
            capacity_mask,
        })
    }

    #[inline]
    pub fn header(&self) -> &RingHeader {
        // SAFETY: Validated in `from_raw`.
        unsafe { &*self.header }
    }

    #[inline]
    pub fn state(&self) -> PortState {
        PortState::from_u32(self.header().meta.state.load(Ordering::Acquire))
            .unwrap_or(PortState::Closed)
    }

    #[inline]
    pub fn available(&self) -> u32 {
        let head = self.header().consumer.head.load(Ordering::Relaxed);
        let tail = self.header().producer.tail.load(Ordering::Acquire);
        tail.wrapping_sub(head)
    }

    /// Pops the next [`MsgSlot`] from the ring without blocking.
    pub fn try_pop(&mut self) -> Result<MsgSlot, AbiError> {
        let state = self.state();
        if state == PortState::Closed {
            return Err(AbiError::PortClosed);
        }
        if state == PortState::Paused {
            return Err(AbiError::PortPaused);
        }

        let header = self.header();
        let head = header.consumer.head.load(Ordering::Relaxed);
        let tail = header.producer.tail.load(Ordering::Acquire);
        if head == tail {
            return if state == PortState::Draining {
                Err(AbiError::PortClosed)
            } else {
                Err(AbiError::WouldBlock)
            };
        }

        let idx = (head & self.capacity_mask) as usize;
        // SAFETY: `idx < capacity` because `capacity` is power-of-two and `capacity_mask == capacity - 1`.
        // Producer published slot contents with Release before incrementing `tail` (observed with Acquire).
        let slot = unsafe { ptr::read_volatile(self.slots.add(idx)) };
        // On multi-core SMP, the consumer on another CPU may observe `producer.tail` before the
        // sender's `sys_sync` finishes MMU-moving a `PAGE_TRANSFER` slot and publishing `dst_hint_vaddr`.
        if slot.flags.contains(MsgFlags::PAGE_TRANSFER)
            && slot
                .as_page_transfer()
                .is_some_and(|d| d.dst_hint_vaddr == 0)
        {
            return Err(AbiError::WouldBlock);
        }
        core::sync::atomic::fence(Ordering::Acquire);
        header
            .consumer
            .head
            .store(head.wrapping_add(1), Ordering::Release);
        Ok(slot)
    }
}

/// Lock-free SPSC producer endpoint over a shared `PortRing`.
pub struct RingWriter {
    header: *const RingHeader,
    slots: *mut MsgSlot,
    capacity_mask: u32,
    capacity: u32,
    next_seq: u32,
}

impl RingWriter {
    /// Creates a [`RingWriter`] from the base address of a mapped `PortRing` memory region.
    ///
    /// # Safety
    /// `ring_base` must point to a valid, writable shared-memory `PortRing` that outlives this writer.
    pub unsafe fn from_raw(ring_base: *mut u8) -> Option<Self> {
        if ring_base.is_null() {
            return None;
        }
        let header = ring_base as *const RingHeader;
        let capacity_mask = unsafe { (*header).meta.capacity_mask };
        let capacity = capacity_mask.checked_add(1)?;
        if !capacity.is_power_of_two() || capacity == 0 {
            return None;
        }
        let slots = unsafe { ring_base.add(RING_SLOTS_OFFSET) as *mut MsgSlot };
        Some(Self {
            header,
            slots,
            capacity_mask,
            capacity,
            next_seq: 1,
        })
    }

    #[inline]
    pub fn header(&self) -> &RingHeader {
        // SAFETY: Validated in `from_raw`.
        unsafe { &*self.header }
    }

    #[inline]
    pub fn state(&self) -> PortState {
        PortState::from_u32(self.header().meta.state.load(Ordering::Acquire))
            .unwrap_or(PortState::Closed)
    }

    #[inline]
    pub fn next_seq(&mut self) -> u32 {
        let s = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        s
    }

    /// Pushes a [`MsgSlot`] into the ring without blocking.
    ///
    /// Enforces finite-ring backpressure (`AbiError::BufferFull`) and port lifecycle state.
    pub fn try_push(&mut self, slot: MsgSlot) -> Result<(), AbiError> {
        match self.state() {
            PortState::Active => {}
            PortState::Paused => return Err(AbiError::PortPaused),
            PortState::Draining | PortState::Closed => return Err(AbiError::PortClosed),
        }

        let header = self.header();
        let tail = header.producer.tail.load(Ordering::Relaxed);
        let head = header.consumer.head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= self.capacity {
            return Err(AbiError::BufferFull);
        }

        let idx = (tail & self.capacity_mask) as usize;
        // SAFETY: `idx < capacity` and consumer has already advanced `head` past this slot.
        unsafe {
            ptr::write_volatile(self.slots.add(idx), slot);
        }
        header
            .producer
            .tail
            .store(tail.wrapping_add(1), Ordering::Release);
        header.producer.pending_notify.store(1, Ordering::Release);
        Ok(())
    }
}

/// Safe ergonomic client around a Ring 3 node's [`ControlPage`].
pub struct ControlPageClient {
    page: *const ControlPage,
}

impl ControlPageClient {
    /// Wraps a mapped [`ControlPage`] pointer received at node entry (`rdi`).
    ///
    /// # Safety
    /// `page` must point to this node's valid mapped 4 KiB [`ControlPage`].
    pub unsafe fn from_raw(page: *const ControlPage) -> Option<Self> {
        if page.is_null() {
            return None;
        }
        Some(Self { page })
    }

    #[inline]
    pub fn page(&self) -> &ControlPage {
        // SAFETY: Validated in `from_raw`.
        unsafe { &*self.page }
    }

    #[inline]
    pub fn node_id(&self) -> NodeId {
        self.page().node_id
    }

    #[inline]
    pub fn framebuffer(&self) -> Option<FramebufferMeta> {
        let fb = self.page().fb;
        if fb.vaddr != 0 && fb.width > 0 && fb.height > 0 {
            Some(fb)
        } else {
            None
        }
    }

    /// Returns `(arena_vaddr, arena_pages)` for this node's initial Zero-Copy owned page arena.
    #[inline]
    pub fn owned_arena(&self) -> Option<(u64, u32)> {
        let p = self.page();
        if p.arena_vaddr != 0 && p.arena_pages > 0 {
            Some((p.arena_vaddr, p.arena_pages))
        } else {
            None
        }
    }

    /// Returns the read-only boot `Satsu` config slice mapped for `Shisho` (if present).
    #[inline]
    pub fn boot_config_str(&self) -> Option<&str> {
        let p = self.page();
        if p.config_vaddr == 0 || p.config_len == 0 {
            return None;
        }
        // SAFETY: Kernel mapped read-only boot config bytes at `config_vaddr` for `config_len`.
        let bytes =
            unsafe { core::slice::from_raw_parts(p.config_vaddr as *const u8, p.config_len as usize) };
        core::str::from_utf8(bytes).ok()
    }

    /// Returns `true` when the kernel booted in QEMU self-test oracle mode.
    #[inline]
    pub fn is_self_test_mode(&self) -> bool {
        (self.page().boot_flags & ControlPage::BOOT_FLAG_SELF_TEST) != 0
    }

    /// Returns the node's pinned physically contiguous DMA buffer metadata (if granted via `DmaCap`).
    #[inline]
    pub fn dma_region(&self) -> Option<DmaRegionMeta> {
        let dma = self.page().dma;
        if dma.vaddr != 0 && dma.size > 0 {
            Some(dma)
        } else {
            None
        }
    }

    /// Returns the node's granted PCI device descriptor (if spawned with a PCI capability).
    #[inline]
    pub fn pci_device(&self) -> Option<PciDeviceMeta> {
        let pci = self.page().pci_dev;
        if pci.vendor_id != 0 && pci.vendor_id != 0xFFFF {
            Some(pci)
        } else {
            None
        }
    }

    pub fn open_reader(&self, slot: u8) -> Option<RingReader> {
        let idx = slot as usize;
        if idx >= MAX_BOUND_PORTS {
            return None;
        }
        let page = self.page();
        // SAFETY: `ControlPage` may be updated dynamically by `Hon` on `BindPort`/`RewirePort`.
        let dir = unsafe { core::ptr::read_volatile(&page.port_dirs[idx]) };
        let vaddr = unsafe { core::ptr::read_volatile(&page.port_vaddrs[idx]) };
        core::sync::atomic::fence(Ordering::Acquire);
        if PortDirection::from_u8(dir) != PortDirection::Input || vaddr == 0 {
            return None;
        }
        // SAFETY: Kernel populated `port_vaddrs[idx]` with a mapped shared `PortRing`.
        unsafe { RingReader::from_raw(vaddr as *const u8) }
    }

    pub fn open_writer(&self, slot: u8) -> Option<RingWriter> {
        let idx = slot as usize;
        if idx >= MAX_BOUND_PORTS {
            return None;
        }
        let page = self.page();
        // SAFETY: `ControlPage` may be updated dynamically by `Hon` on `BindPort`/`RewirePort`.
        let dir = unsafe { core::ptr::read_volatile(&page.port_dirs[idx]) };
        let vaddr = unsafe { core::ptr::read_volatile(&page.port_vaddrs[idx]) };
        core::sync::atomic::fence(Ordering::Acquire);
        if PortDirection::from_u8(dir) != PortDirection::Output || vaddr == 0 {
            return None;
        }
        // SAFETY: Kernel populated `port_vaddrs[idx]` with a writable shared `PortRing`.
        unsafe { RingWriter::from_raw(vaddr as *mut u8) }
    }

    /// Waits until `Shisho` dynamically binds an input port to `slot`, then opens it.
    pub fn wait_open_reader(&self, slot: u8) -> RingReader {
        loop {
            if let Some(reader) = self.open_reader(slot) {
                return reader;
            }
            let _ = sys_sync(WaitMask::EMPTY, SyncFlags::empty(), 2_000_000);
        }
    }

    /// Waits until `Shisho` dynamically binds an output port to `slot`, then opens it.
    pub fn wait_open_writer(&self, slot: u8) -> RingWriter {
        loop {
            if let Some(writer) = self.open_writer(slot) {
                return writer;
            }
            let _ = sys_sync(WaitMask::EMPTY, SyncFlags::empty(), 2_000_000);
        }
    }

    /// Marks local output `slot` as having new messages ready for its peer.
    #[inline]
    pub fn mark_notify(&self, slot: u8) {
        if slot < 64 {
            self.page()
                .notify_mask
                .fetch_or(1u64 << slot, Ordering::Release);
        }
    }

    /// Flushes pending outbound notifications without blocking.
    #[inline]
    pub fn flush_notifications(&self) -> Result<WaitMask, AbiError> {
        sys_sync(WaitMask::EMPTY, SyncFlags::NOTIFY_ONLY, 0)
    }

    /// Synchronizes outbound notifications and waits on `wait_mask`.
    #[inline]
    pub fn sync(
        &self,
        wait_mask: WaitMask,
        flags: SyncFlags,
        timeout_ns: u64,
    ) -> Result<WaitMask, AbiError> {
        sys_sync(wait_mask, flags, timeout_ns)
    }
}

/// Cooperative event-loop helper supporting `BUSY_POLL_HINT` before blocking in `sys_sync`.
pub struct NodeLoop {
    busy_poll_iters: u32,
}

impl NodeLoop {
    pub const fn new(busy_poll_iters: u32) -> Self {
        Self { busy_poll_iters }
    }

    /// Spins briefly checking `has_work` before sleeping via `sys_sync`.
    pub fn wait_or_poll<F>(
        &self,
        client: &ControlPageClient,
        wait_mask: WaitMask,
        timeout_ns: u64,
        mut has_work: F,
    ) -> Result<WaitMask, AbiError>
    where
        F: FnMut() -> bool,
    {
        for _ in 0..self.busy_poll_iters {
            if has_work() {
                return Ok(wait_mask);
            }
            core::hint::spin_loop();
        }
        let flags = if self.busy_poll_iters > 0 {
            SyncFlags::WAIT_ANY | SyncFlags::BUSY_POLL_HINT
        } else {
            SyncFlags::WAIT_ANY
        };
        client.sync(wait_mask, flags, timeout_ns)
    }
}

/// Represents a contiguous region of 4 KiB pages exclusively owned by this node.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct OwnedPageSpan {
    pub vaddr: u64,
    pub page_count: u32,
}

impl OwnedPageSpan {
    #[inline]
    pub const fn byte_len(&self) -> usize {
        (self.page_count as usize) * PAGE_SIZE
    }

    /// Returns a read-only byte slice of this owned page span.
    ///
    /// # Safety
    /// Caller must still own the mapped span (i.e., before moving it via `send_pages`).
    pub unsafe fn as_slice(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.vaddr as *const u8, self.byte_len()) }
    }

    /// Returns a mutable byte slice of this owned page span.
    ///
    /// # Safety
    /// Caller must still own the writable mapped span (i.e., before moving it via `send_pages`).
    pub unsafe fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.vaddr as *mut u8, self.byte_len()) }
    }
}

/// Simple userspace tracker for fixed-size Zero-Copy page spans carved from a node's owned arena.
pub struct OwnedPagePool {
    base_vaddr: u64,
    total_pages: u32,
    next_page: u32,
}

impl OwnedPagePool {
    pub const fn new(base_vaddr: u64, total_pages: u32) -> Self {
        Self {
            base_vaddr,
            total_pages,
            next_page: 0,
        }
    }

    pub fn from_control_page(client: &ControlPageClient) -> Option<Self> {
        let (vaddr, pages) = client.owned_arena()?;
        Some(Self::new(vaddr, pages))
    }

    /// Carves a contiguous span of `page_count` owned 4 KiB pages from the initial arena.
    pub fn take_span(&mut self, page_count: u32) -> Option<OwnedPageSpan> {
        let end = self.next_page.checked_add(page_count)?;
        if end > self.total_pages || page_count == 0 {
            return None;
        }
        let vaddr = self.base_vaddr + (self.next_page as u64) * (PAGE_SIZE as u64);
        self.next_page = end;
        Some(OwnedPageSpan { vaddr, page_count })
    }
}

/// Enqueues a zero-copy `PAGE_TRANSFER` slot moving ownership of `span` to the peer node,
/// marks the output port for notification, and flushes via `sys_sync`.
///
/// After this call succeeds, `span` is unmapped from the sender's MMU (use-after-move traps `#PF`).
#[allow(clippy::too_many_arguments)]
pub fn send_pages(
    client: &ControlPageClient,
    writer: &mut RingWriter,
    out_slot: u8,
    schema_id: SchemaId,
    span: OwnedPageSpan,
    dst_hint_vaddr: u64,
    perms: PagePerms,
    meta: &[u8],
) -> Result<(), AbiError> {
    if meta.len() > 16 || !perms.is_wx_valid() {
        return Err(AbiError::InvalidArg);
    }
    let mut inline_meta = [0u8; 16];
    inline_meta[..meta.len()].copy_from_slice(meta);

    let seq = writer.next_seq();
    let desc = PageTransferDesc {
        cap_or_batch_id: FrameCapId(u64::from(seq)),
        src_vaddr: span.vaddr,
        dst_hint_vaddr,
        page_count: span.page_count,
        page_order: 0,
        perms,
        meta_len: meta.len() as u16,
        inline_meta,
    };
    let slot = MsgSlot::page_transfer(schema_id, seq, &desc)?;
    writer.try_push(slot)?;
    client.mark_notify(out_slot);
    client.flush_notifications().map(|_| ())
}

/// Pops a zero-copy `PAGE_TRANSFER` message from `reader`, returning the received [`OwnedPageSpan`]
/// (mapped at the kernel-assigned `dst_hint_vaddr`) along with its full [`PageTransferDesc`].
pub fn recv_pages(reader: &mut RingReader) -> Result<(OwnedPageSpan, PageTransferDesc), AbiError> {
    let slot = reader.try_pop()?;
    let desc = slot.as_page_transfer().ok_or(AbiError::SchemaMismatch)?;
    if desc.dst_hint_vaddr == 0 || desc.page_count == 0 {
        return Err(AbiError::BadAddress);
    }
    Ok((
        OwnedPageSpan {
            vaddr: desc.dst_hint_vaddr,
            page_count: desc.page_count,
        },
        desc,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(C, align(64))]
    struct TestRingMem<const N: usize> {
        header: RingHeader,
        slots: [MsgSlot; N],
    }

    #[test]
    fn host_stub_respects_notify_only_vs_wait() {
        assert_eq!(
            sys_sync(WaitMask::EMPTY, SyncFlags::NOTIFY_ONLY, 0),
            Ok(WaitMask::EMPTY)
        );
        assert_eq!(
            sys_sync(WaitMask::bit(0).unwrap(), SyncFlags::WAIT_ANY, 1000),
            Err(AbiError::WouldBlock)
        );
    }

    #[test]
    fn spsc_ring_wraparound_backpressure_and_states() {
        let mut mem = TestRingMem::<4> {
            header: RingHeader::new(schema::KEY_EVENT_V1, PortId(1), 4),
            slots: [MsgSlot::ZEROED; 4],
        };
        let ptr = (&raw mut mem) as *mut u8;
        let mut writer = unsafe { RingWriter::from_raw(ptr) }.unwrap();
        let mut reader = unsafe { RingReader::from_raw(ptr) }.unwrap();

        assert_eq!(reader.try_pop(), Err(AbiError::WouldBlock));

        // Fill all 4 slots and verify backpressure on 5th.
        for i in 0..4u32 {
            let seq = writer.next_seq();
            let slot = MsgSlot::inline(schema::KEY_EVENT_V1, seq, &[i as u8]).unwrap();
            assert_eq!(writer.try_push(slot), Ok(()));
        }
        let overflow = MsgSlot::inline(schema::KEY_EVENT_V1, 99, &[0xFF]).unwrap();
        assert_eq!(writer.try_push(overflow), Err(AbiError::BufferFull));

        // Pop 2, push 2 more (wrap-around), then drain all 4.
        for expected in 0..2u8 {
            let s = reader.try_pop().unwrap();
            assert_eq!(s.payload[0], expected);
        }
        for v in 4..6u8 {
            let seq = writer.next_seq();
            let slot = MsgSlot::inline(schema::KEY_EVENT_V1, seq, &[v]).unwrap();
            assert_eq!(writer.try_push(slot), Ok(()));
        }
        for expected in 2..6u8 {
            let s = reader.try_pop().unwrap();
            assert_eq!(s.payload[0], expected);
        }
        assert_eq!(reader.try_pop(), Err(AbiError::WouldBlock));

        // Paused & Closed states.
        mem.header
            .meta
            .state
            .store(PortState::Paused as u32, Ordering::Release);
        assert_eq!(writer.try_push(overflow), Err(AbiError::PortPaused));
        assert_eq!(reader.try_pop(), Err(AbiError::PortPaused));

        mem.header
            .meta
            .state
            .store(PortState::Closed as u32, Ordering::Release);
        assert_eq!(writer.try_push(overflow), Err(AbiError::PortClosed));
        assert_eq!(reader.try_pop(), Err(AbiError::PortClosed));
    }

    #[test]
    fn control_page_client_opens_bound_ports_and_marks_notify() {
        let mut mem = TestRingMem::<8> {
            header: RingHeader::new(schema::CONSOLE_TEXT_V1, PortId(7), 8),
            slots: [MsgSlot::ZEROED; 8],
        };
        let ring_addr = (&raw mut mem) as usize as u64;

        let mut cp = ControlPage::new(NodeId(42));
        cp.bound_ports[0] = PortId(7);
        cp.port_vaddrs[0] = ring_addr;
        cp.port_dirs[0] = PortDirection::Output as u8;
        cp.bound_ports[1] = PortId(7);
        cp.port_vaddrs[1] = ring_addr;
        cp.port_dirs[1] = PortDirection::Input as u8;

        let client = unsafe { ControlPageClient::from_raw(&raw const cp) }.unwrap();
        assert_eq!(client.node_id(), NodeId(42));
        assert!(client.open_reader(0).is_none());
        assert!(client.open_writer(1).is_none());

        let mut writer = client.open_writer(0).unwrap();
        let mut reader = client.open_reader(1).unwrap();

        let chunk =
            ConsoleTextChunk::from_bytes_slice(b"hello hon", ConsoleTextChunk::FLAG_FLUSH).unwrap();
        let seq = writer.next_seq();
        writer.try_push(chunk.to_msg_slot(seq).unwrap()).unwrap();
        client.mark_notify(0);
        assert_eq!(cp.notify_mask.load(Ordering::Acquire), 1);

        let popped = reader.try_pop().unwrap();
        let decoded = ConsoleTextChunk::from_msg_slot(&popped).unwrap();
        assert_eq!(decoded.as_str(), Some("hello hon"));
    }

    #[test]
    fn owned_page_pool_and_page_transfer_helpers_work() {
        let mut mem = TestRingMem::<8> {
            header: RingHeader::new(schema::FRAMEBUFFER_V1, PortId(9), 8),
            slots: [MsgSlot::ZEROED; 8],
        };
        let ring_addr = (&raw mut mem) as usize as u64;

        let mut cp = ControlPage::new(NodeId(5));
        cp.arena_vaddr = 0x5000_0000;
        cp.arena_pages = 32;
        cp.bound_ports[0] = PortId(9);
        cp.port_vaddrs[0] = ring_addr;
        cp.port_dirs[0] = PortDirection::Output as u8;
        cp.bound_ports[1] = PortId(9);
        cp.port_vaddrs[1] = ring_addr;
        cp.port_dirs[1] = PortDirection::Input as u8;

        let client = unsafe { ControlPageClient::from_raw(&raw const cp) }.unwrap();
        let mut pool = OwnedPagePool::from_control_page(&client).unwrap();
        let s1 = pool.take_span(16).unwrap();
        let s2 = pool.take_span(16).unwrap();
        assert!(pool.take_span(1).is_none());
        assert_eq!(s1.vaddr, 0x5000_0000);
        assert_eq!(s2.vaddr, 0x5001_0000);

        let mut writer = client.open_writer(0).unwrap();
        let mut reader = client.open_reader(1).unwrap();
        let meta = BannerFrameMeta {
            width: 256,
            height: 64,
            frame_id: 1,
            checksum: 0xABCD_1234,
        };
        send_pages(
            &client,
            &mut writer,
            0,
            schema::FRAMEBUFFER_V1,
            s1,
            0x6000_0000,
            PagePerms::READ | PagePerms::WRITE,
            &meta.to_bytes(),
        )
        .unwrap();

        let (recv_span, desc) = recv_pages(&mut reader).unwrap();
        assert_eq!(recv_span.vaddr, 0x6000_0000);
        assert_eq!(recv_span.page_count, 16);
        assert_eq!(BannerFrameMeta::from_bytes(&desc.inline_meta), meta);
    }
}
