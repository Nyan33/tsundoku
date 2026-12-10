#![no_std]
#![deny(unsafe_code)]

//! Shared `#![no_std]` ABI contracts between the Tsundoku OS Ring 0 kernel
//! and Ring 3 Patchbay nodes.

use core::mem::{align_of, size_of};
use core::sync::atomic::{AtomicU32, AtomicU64};

use bitflags::bitflags;

/// Syscall number for the single synchronization / wakeup syscall (`sys_sync`).
pub const SYS_SYNC_NR: u64 = 0;

/// Base MMU page size in bytes (4 KiB).
pub const PAGE_SIZE: usize = 4096;

/// Hardware cache line size on x86_64 in bytes.
pub const CACHE_LINE_SIZE: usize = 64;

/// Maximum inline payload size embedded inside a single 64-byte [`MsgSlot`].
pub const MAX_INLINE_PAYLOAD: usize = 48;

/// Maximum number of local port slots indexed by [`WaitMask`] in a [`ControlPage`].
pub const MAX_BOUND_PORTS: usize = 64;

/// Unique identifier of a graph node (userspace process / capability domain).
#[repr(transparent)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub u64);

/// Unique identifier of a typed ring-buffer port connecting two nodes.
#[repr(transparent)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PortId(pub u64);

/// Capability token identifying a physical memory frame or transfer batch.
#[repr(transparent)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FrameCapId(pub u64);

/// Bitmask of local port slots (0..64) passed to and returned from `sys_sync`.
#[repr(transparent)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct WaitMask(pub u64);

impl WaitMask {
    /// Empty mask (wait on no ports).
    pub const EMPTY: Self = Self(0);

    /// Creates a mask with a single local port index (`0..64`) set.
    pub const fn bit(port_slot: u8) -> Option<Self> {
        if port_slot < 64 {
            Some(Self(1u64 << port_slot))
        } else {
            None
        }
    }

    /// Returns `true` if no bits are set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Stable 64-bit typed stream contract identifier for Patchbay port compatibility.
#[repr(transparent)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SchemaId(pub u64);

impl SchemaId {
    /// Derives a deterministic 64-bit FNV-1a identifier from a canonical schema name.
    pub const fn from_name(name: &str) -> Self {
        const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
        const FNV_PRIME: u64 = 0x0100_0000_01b3;

        let bytes = name.as_bytes();
        let mut hash = FNV_OFFSET_BASIS;
        let mut i = 0;
        while i < bytes.len() {
            hash ^= bytes[i] as u64;
            hash = hash.wrapping_mul(FNV_PRIME);
            i += 1;
        }
        Self(hash)
    }
}

/// Canonical built-in Patchbay stream schema identifiers.
pub mod schema {
    use super::SchemaId;

    pub const ANY: SchemaId = SchemaId(0);
    pub const IRQ_EVENT_V1: SchemaId = SchemaId::from_name("tsundoku.hw.irq.v1");
    pub const KEY_EVENT_V1: SchemaId = SchemaId::from_name("tsundoku.input.key.v1");
    pub const CONSOLE_TEXT_V1: SchemaId = SchemaId::from_name("tsundoku.console.text.v1");
    pub const FRAMEBUFFER_V1: SchemaId = SchemaId::from_name("tsundoku.gfx.framebuffer.v1");
    pub const FS_DELTA_V1: SchemaId = SchemaId::from_name("tsundoku.fs.delta.v1");
    pub const NET_PACKET_V1: SchemaId = SchemaId::from_name("tsundoku.net.packet.v1");
    pub const FOREIGN_SYSCALL_V1: SchemaId = SchemaId::from_name("tsundoku.compat.syscall.v1");
}

/// Negative error codes returned by `sys_sync` (encoded as `-(err as i64)`).
#[repr(i32)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AbiError {
    InvalidArg = 1,
    BadAddress = 2,
    WouldBlock = 3,
    TimedOut = 4,
    PortPaused = 5,
    PortClosed = 6,
    PermissionDenied = 7,
    NotOwner = 8,
    BufferFull = 9,
    SchemaMismatch = 10,
    OutOfMemory = 11,
    PinnedByDma = 12,
}

impl AbiError {
    /// Encodes the error into the negative `sys_sync` return convention.
    pub const fn to_syscall_ret(self) -> i64 {
        -(self as i64)
    }

    /// Decodes a raw `sys_sync` `i64` return value into a ready [`WaitMask`] or [`AbiError`].
    pub const fn decode_syscall_ret(raw: i64) -> Result<WaitMask, Self> {
        if raw >= 0 {
            return Ok(WaitMask(raw as u64));
        }
        let code = -raw;
        match code {
            1 => Err(Self::InvalidArg),
            2 => Err(Self::BadAddress),
            3 => Err(Self::WouldBlock),
            4 => Err(Self::TimedOut),
            5 => Err(Self::PortPaused),
            6 => Err(Self::PortClosed),
            7 => Err(Self::PermissionDenied),
            8 => Err(Self::NotOwner),
            9 => Err(Self::BufferFull),
            10 => Err(Self::SchemaMismatch),
            11 => Err(Self::OutOfMemory),
            12 => Err(Self::PinnedByDma),
            _ => Err(Self::InvalidArg),
        }
    }
}

bitflags! {
    /// Flags controlling `sys_sync` blocking and notification behavior.
    #[repr(transparent)]
    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
    pub struct SyncFlags: u32 {
        /// Wake as soon as any bit in `wait_mask` becomes ready.
        const WAIT_ANY = 1 << 0;
        /// Wake only when all bits in `wait_mask` become ready.
        const WAIT_ALL = 1 << 1;
        /// Flush pending notifications in `ControlPage` without sleeping.
        const NOTIFY_ONLY = 1 << 2;
        /// Hint to scheduler that the caller prefers polling before blocking.
        const BUSY_POLL_HINT = 1 << 3;
    }
}

bitflags! {
    /// Flags describing a 64-byte [`MsgSlot`] in a [`PortRing`].
    #[repr(transparent)]
    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
    pub struct MsgFlags: u16 {
        /// Payload bytes (up to 48 B) are stored inline inside `MsgSlot::payload`.
        const INLINE = 1 << 0;
        /// Payload contains a [`PageTransferDesc`] for MMU zero-copy move semantics.
        const PAGE_TRANSFER = 1 << 1;
        /// Marks the end of a logical message stream / draining boundary.
        const END_OF_STREAM = 1 << 2;
        /// High-priority message that triggers immediate consumer notification.
        const URGENT = 1 << 3;
    }
}

bitflags! {
    /// Memory mapping permissions requested for a zero-copy page transfer.
    #[repr(transparent)]
    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
    pub struct PagePerms: u8 {
        const READ = 1 << 0;
        const WRITE = 1 << 1;
        const EXEC = 1 << 2;
    }
}

impl PagePerms {
    /// Enforces W^X invariant: a transferred mapping cannot be both writable and executable.
    pub const fn is_wx_valid(self) -> bool {
        !(self.contains(Self::WRITE) && self.contains(Self::EXEC))
    }
}

/// Lifecycle state of a shared [`PortRing`], mutated by the kernel during wiring and hot-swap.
#[repr(u32)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PortState {
    Active = 0,
    Paused = 1,
    Draining = 2,
    Closed = 3,
}

impl PortState {
    /// Converts a raw atomic `u32` value into a [`PortState`].
    pub const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Active),
            1 => Some(Self::Paused),
            2 => Some(Self::Draining),
            3 => Some(Self::Closed),
            _ => None,
        }
    }
}

/// 48-byte descriptor for zero-copy MMU ownership transfer packed inside [`MsgSlot::payload`].
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct PageTransferDesc {
    /// Capability or batch identifier associated with this transfer.
    pub cap_or_batch_id: FrameCapId,
    /// Page-aligned source virtual address in the sender's address space.
    pub src_vaddr: u64,
    /// Optional target virtual address hint in the receiver's address space (`0` = kernel picks).
    pub dst_hint_vaddr: u64,
    /// Number of contiguous 4 KiB pages to move.
    pub page_count: u32,
    /// Page order (`0` = 4 KiB, `9` = 2 MiB huge page).
    pub page_order: u8,
    /// Requested W^X-compliant mapping permissions (`READ`/`WRITE`/`EXEC`).
    pub perms: PagePerms,
    /// Valid byte length inside `inline_meta` (`0..=16`).
    pub meta_len: u16,
    /// Optional schema-specific inline metadata (e.g. framebuffer dimensions/stride).
    pub inline_meta: [u8; 16],
}

impl PageTransferDesc {
    /// Serializes this descriptor into a 48-byte little-endian buffer without `unsafe`.
    pub fn to_bytes(&self) -> [u8; MAX_INLINE_PAYLOAD] {
        let mut buf = [0u8; MAX_INLINE_PAYLOAD];
        buf[0..8].copy_from_slice(&self.cap_or_batch_id.0.to_le_bytes());
        buf[8..16].copy_from_slice(&self.src_vaddr.to_le_bytes());
        buf[16..24].copy_from_slice(&self.dst_hint_vaddr.to_le_bytes());
        buf[24..28].copy_from_slice(&self.page_count.to_le_bytes());
        buf[28] = self.page_order;
        buf[29] = self.perms.bits();
        buf[30..32].copy_from_slice(&self.meta_len.to_le_bytes());
        buf[32..48].copy_from_slice(&self.inline_meta);
        buf
    }

    /// Deserializes a 48-byte little-endian buffer into a [`PageTransferDesc`].
    pub fn from_bytes(buf: &[u8; MAX_INLINE_PAYLOAD]) -> Self {
        let mut u64_buf = [0u8; 8];
        let mut u32_buf = [0u8; 4];
        let mut u16_buf = [0u8; 2];
        let mut meta = [0u8; 16];

        u64_buf.copy_from_slice(&buf[0..8]);
        let cap_or_batch_id = FrameCapId(u64::from_le_bytes(u64_buf));

        u64_buf.copy_from_slice(&buf[8..16]);
        let src_vaddr = u64::from_le_bytes(u64_buf);

        u64_buf.copy_from_slice(&buf[16..24]);
        let dst_hint_vaddr = u64::from_le_bytes(u64_buf);

        u32_buf.copy_from_slice(&buf[24..28]);
        let page_count = u32::from_le_bytes(u32_buf);

        let page_order = buf[28];
        let perms = PagePerms::from_bits_truncate(buf[29]);

        u16_buf.copy_from_slice(&buf[30..32]);
        let meta_len = u16::from_le_bytes(u16_buf);

        meta.copy_from_slice(&buf[32..48]);

        Self {
            cap_or_batch_id,
            src_vaddr,
            dst_hint_vaddr,
            page_count,
            page_order,
            perms,
            meta_len,
            inline_meta: meta,
        }
    }
}

/// Fixed 64-byte (one cache line) slot stored in a shared [`PortRing`].
#[repr(C, align(64))]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MsgSlot {
    pub schema_id: SchemaId,
    pub flags: MsgFlags,
    pub len: u16,
    pub seq: u32,
    pub payload: [u8; MAX_INLINE_PAYLOAD],
}

impl MsgSlot {
    /// Zeroed empty slot.
    pub const ZEROED: Self = Self {
        schema_id: SchemaId(0),
        flags: MsgFlags::empty(),
        len: 0,
        seq: 0,
        payload: [0u8; MAX_INLINE_PAYLOAD],
    };

    /// Builds an inline message slot if `data.len() <= MAX_INLINE_PAYLOAD`.
    pub fn inline(schema_id: SchemaId, seq: u32, data: &[u8]) -> Result<Self, AbiError> {
        if data.len() > MAX_INLINE_PAYLOAD {
            return Err(AbiError::InvalidArg);
        }
        let mut payload = [0u8; MAX_INLINE_PAYLOAD];
        payload[..data.len()].copy_from_slice(data);
        Ok(Self {
            schema_id,
            flags: MsgFlags::INLINE,
            len: data.len() as u16,
            seq,
            payload,
        })
    }

    /// Builds a zero-copy MMU page-transfer message slot.
    pub fn page_transfer(
        schema_id: SchemaId,
        seq: u32,
        desc: &PageTransferDesc,
    ) -> Result<Self, AbiError> {
        if !desc.perms.is_wx_valid() || desc.meta_len as usize > 16 {
            return Err(AbiError::InvalidArg);
        }
        Ok(Self {
            schema_id,
            flags: MsgFlags::PAGE_TRANSFER,
            len: desc.page_count.min(u16::MAX as u32) as u16,
            seq,
            payload: desc.to_bytes(),
        })
    }

    /// Extracts [`PageTransferDesc`] if [`MsgFlags::PAGE_TRANSFER`] is set.
    pub fn as_page_transfer(&self) -> Option<PageTransferDesc> {
        if self.flags.contains(MsgFlags::PAGE_TRANSFER) {
            Some(PageTransferDesc::from_bytes(&self.payload))
        } else {
            None
        }
    }
}

/// Cache-line-isolated consumer cursor inside [`RingHeader`].
#[repr(C, align(64))]
#[derive(Debug)]
pub struct ConsumerCursor {
    pub head: AtomicU32,
    pub _pad: [u8; CACHE_LINE_SIZE - size_of::<AtomicU32>()],
}

/// Cache-line-isolated producer cursor inside [`RingHeader`].
#[repr(C, align(64))]
#[derive(Debug)]
pub struct ProducerCursor {
    pub tail: AtomicU32,
    pub pending_notify: AtomicU32,
    pub _pad: [u8; CACHE_LINE_SIZE - 2 * size_of::<AtomicU32>()],
}

/// Cache-line-isolated port metadata inside [`RingHeader`].
#[repr(C, align(64))]
#[derive(Debug)]
pub struct RingMeta {
    pub schema_id: SchemaId,
    pub port_id: PortId,
    pub capacity_mask: u32,
    pub state: AtomicU32,
    pub flags: u32,
    pub _reserved: [u8; CACHE_LINE_SIZE - 28],
}

/// Shared SPSC ring header placed at the start of a shared memory port region.
#[repr(C, align(64))]
#[derive(Debug)]
pub struct RingHeader {
    pub consumer: ConsumerCursor,
    pub producer: ProducerCursor,
    pub meta: RingMeta,
}

/// Per-node 4 KiB control page shared between a Ring 3 node and the Ring 0 kernel.
#[repr(C, align(4096))]
#[derive(Debug)]
pub struct ControlPage {
    pub node_id: NodeId,
    pub notify_mask: AtomicU64,
    pub ready_mask: AtomicU64,
    pub bound_ports: [PortId; MAX_BOUND_PORTS],
    pub _reserved: [u8; PAGE_SIZE - 24 - MAX_BOUND_PORTS * size_of::<PortId>()],
}

const _: () = {
    assert!(size_of::<PageTransferDesc>() == MAX_INLINE_PAYLOAD);
    assert!(size_of::<MsgSlot>() == CACHE_LINE_SIZE);
    assert!(align_of::<MsgSlot>() == CACHE_LINE_SIZE);
    assert!(size_of::<ConsumerCursor>() == CACHE_LINE_SIZE);
    assert!(size_of::<ProducerCursor>() == CACHE_LINE_SIZE);
    assert!(size_of::<RingMeta>() == CACHE_LINE_SIZE);
    assert!(size_of::<RingHeader>() == 3 * CACHE_LINE_SIZE);
    assert!(size_of::<ControlPage>() == PAGE_SIZE);
    assert!(align_of::<ControlPage>() == PAGE_SIZE);
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_sizes_and_alignments_match_spec() {
        assert_eq!(size_of::<PageTransferDesc>(), 48);
        assert_eq!(size_of::<MsgSlot>(), 64);
        assert_eq!(align_of::<MsgSlot>(), 64);
        assert_eq!(size_of::<RingHeader>(), 192);
        assert_eq!(align_of::<RingHeader>(), 64);
        assert_eq!(size_of::<ControlPage>(), 4096);
        assert_eq!(align_of::<ControlPage>(), 4096);
    }

    #[test]
    fn inline_msg_slot_roundtrip_and_bounds() {
        let slot = MsgSlot::inline(schema::KEY_EVENT_V1, 42, b"key:A").unwrap();
        assert_eq!(slot.schema_id, schema::KEY_EVENT_V1);
        assert_eq!(slot.seq, 42);
        assert_eq!(slot.len, 5);
        assert!(slot.flags.contains(MsgFlags::INLINE));
        assert_eq!(&slot.payload[..5], b"key:A");

        let oversized = [0u8; MAX_INLINE_PAYLOAD + 1];
        assert_eq!(
            MsgSlot::inline(schema::CONSOLE_TEXT_V1, 1, &oversized),
            Err(AbiError::InvalidArg)
        );
    }

    #[test]
    fn page_transfer_desc_roundtrip_and_wx_guard() {
        let desc = PageTransferDesc {
            cap_or_batch_id: FrameCapId(99),
            src_vaddr: 0x1000_0000,
            dst_hint_vaddr: 0x2000_0000,
            page_count: 16,
            page_order: 0,
            perms: PagePerms::READ | PagePerms::WRITE,
            meta_len: 4,
            inline_meta: [1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        };
        let slot = MsgSlot::page_transfer(schema::FRAMEBUFFER_V1, 7, &desc).unwrap();
        assert!(slot.flags.contains(MsgFlags::PAGE_TRANSFER));
        assert_eq!(slot.as_page_transfer(), Some(desc));

        let wx_bad = PageTransferDesc {
            perms: PagePerms::WRITE | PagePerms::EXEC,
            ..desc
        };
        assert_eq!(
            MsgSlot::page_transfer(schema::FRAMEBUFFER_V1, 8, &wx_bad),
            Err(AbiError::InvalidArg)
        );
    }

    #[test]
    fn syscall_return_decoding_preserves_masks_and_errors() {
        assert_eq!(
            AbiError::decode_syscall_ret(0b1010),
            Ok(WaitMask(0b1010))
        );
        assert_eq!(
            AbiError::decode_syscall_ret(AbiError::PortPaused.to_syscall_ret()),
            Err(AbiError::PortPaused)
        );
        assert_eq!(
            AbiError::decode_syscall_ret(AbiError::TimedOut.to_syscall_ret()),
            Err(AbiError::TimedOut)
        );
    }

    #[test]
    fn schema_ids_are_distinct_and_deterministic() {
        assert_ne!(schema::KEY_EVENT_V1, schema::CONSOLE_TEXT_V1);
        assert_ne!(schema::FRAMEBUFFER_V1, schema::NET_PACKET_V1);
        assert_eq!(
            schema::KEY_EVENT_V1,
            SchemaId::from_name("tsundoku.input.key.v1")
        );
    }
}
