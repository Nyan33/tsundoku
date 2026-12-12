#![no_std]

//! Userspace runtime primitives (`Shiori`) for Tsundoku OS Patchbay graph nodes.

use core::ptr;
use core::sync::atomic::Ordering;

pub use tsundoku_abi as abi;
pub use tsundoku_abi::{
    AbiError, ConsoleTextChunk, ControlPage, FramebufferMeta, IrqEventPayload, KeyEventPayload,
    KeyModifiers, MAX_BOUND_PORTS, MsgFlags, MsgSlot, NodeId, PortDirection, PortId, PortState,
    RING_SLOTS_OFFSET, RingHeader, SYS_DEBUG_LOG_NR, SYS_SYNC_NR, SchemaId, SyncFlags, WaitMask,
    schema,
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

    pub fn open_reader(&self, slot: u8) -> Option<RingReader> {
        let idx = slot as usize;
        if idx >= MAX_BOUND_PORTS {
            return None;
        }
        let page = self.page();
        if PortDirection::from_u8(page.port_dirs[idx]) != PortDirection::Input {
            return None;
        }
        let vaddr = page.port_vaddrs[idx];
        if vaddr == 0 {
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
        if PortDirection::from_u8(page.port_dirs[idx]) != PortDirection::Output {
            return None;
        }
        let vaddr = page.port_vaddrs[idx];
        if vaddr == 0 {
            return None;
        }
        // SAFETY: Kernel populated `port_vaddrs[idx]` with a writable shared `PortRing`.
        unsafe { RingWriter::from_raw(vaddr as *mut u8) }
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
}
