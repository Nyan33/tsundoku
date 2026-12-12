#![no_std]
#![deny(unsafe_code)]

//! Shared `#![no_std]` ABI contracts (`Shiori`) between the Tsundoku OS Ring 0
//! kernel (`Hon`) and Ring 3 Patchbay nodes.

use core::mem::{align_of, size_of};
use core::sync::atomic::{AtomicU32, AtomicU64};

use bitflags::bitflags;

/// Syscall number for the single data-plane synchronization syscall (`sys_sync`).
pub const SYS_SYNC_NR: u64 = 0;

/// Temporary M2 bootstrap diagnostic syscall (`sys_debug_log(ptr, len)`) until `Shisho`/`Kagami`.
pub const SYS_DEBUG_LOG_NR: u64 = 1;

/// Base MMU page size in bytes (4 KiB).
pub const PAGE_SIZE: usize = 4096;

/// Hardware cache line size on x86_64 in bytes.
pub const CACHE_LINE_SIZE: usize = 64;

/// Maximum inline payload size embedded inside a single 64-byte [`MsgSlot`].
pub const MAX_INLINE_PAYLOAD: usize = 48;

/// Maximum UTF-8 bytes packed inside a single inline [`ConsoleTextChunk`].
pub const MAX_CONSOLE_TEXT_BYTES: usize = 46;

/// Maximum number of local port slots indexed by [`WaitMask`] in a [`ControlPage`].
pub const MAX_BOUND_PORTS: usize = 64;

/// Default number of 64-byte [`MsgSlot`] entries per [`PortRing`] (power of two).
pub const DEFAULT_RING_CAPACITY: usize = 128;

/// Byte offset from the start of a shared ring region to slot 0 (`MsgSlot[0]`).
pub const RING_SLOTS_OFFSET: usize = size_of::<RingHeader>();

/// Fixed lower-half virtual address of a node's 4 KiB [`ControlPage`].
pub const USER_CONTROL_PAGE_VADDR: u64 = 0x0000_0000_1000_0000;

/// Base lower-half virtual address for mapped [`PortRing`] regions (slot `i` at `base + i * stride`).
pub const USER_RING_BASE_VADDR: u64 = 0x0000_0000_2000_0000;

/// Virtual address stride between consecutive local port ring mappings (64 KiB).
pub const USER_RING_STRIDE: u64 = 0x0001_0000;

/// Base lower-half virtual address for device MMIO mappings (e.g., linear framebuffer).
pub const USER_MMIO_BASE_VADDR: u64 = 0x0000_0000_4000_0000;

/// Base lower-half virtual address for a node's initial owned Zero-Copy page arena.
pub const USER_ARENA_BASE_VADDR: u64 = 0x0000_0000_5000_0000;

/// Base lower-half virtual address for kernel-assigned `PAGE_TRANSFER` receive mappings.
pub const USER_RECV_ARENA_BASE_VADDR: u64 = 0x0000_0000_6000_0000;

/// Lower-half virtual address where `Hon` maps read-only `boot.satsu.toml` for `Shisho`.
pub const USER_BOOT_CONFIG_VADDR: u64 = 0x0000_0000_3000_0000;

/// Base lower-half virtual address for physically contiguous pinned DMA buffers (`DmaCap`).
pub const USER_DMA_BASE_VADDR: u64 = 0x0000_0000_9000_0000;

/// Default number of initial 4 KiB owned pages mapped into each Ring 3 node's arena (256 KiB).
pub const DEFAULT_USER_ARENA_PAGES: usize = 64;

/// Default number of physically contiguous 4 KiB pages granted to a `DmaCap` node (128 KiB).
pub const DEFAULT_DMA_PAGES: usize = 32;

/// Maximum `PAGE_TRANSFER` slots processed per single `sys_sync` batch before TLB barrier.
pub const MAX_TRANSFER_BATCH: usize = 64;

/// Top of initial Ring 3 user stack (exclusive).
pub const USER_STACK_TOP: u64 = 0x0000_7FFF_F000_0000;

/// Initial Ring 3 user stack size in bytes (256 KiB).
pub const USER_STACK_SIZE: usize = 256 * 1024;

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

    /// Returns the union of two masks.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns `true` if the bit for `port_slot` is set.
    pub const fn contains_slot(self, port_slot: u8) -> bool {
        port_slot < 64 && (self.0 & (1u64 << port_slot)) != 0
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
    pub const BLK_IO_V1: SchemaId = SchemaId::from_name("tsundoku.blk.io.v1");
    pub const FS_RPC_V1: SchemaId = SchemaId::from_name("tsundoku.fs.rpc.v1");
    pub const PCI_BUS_V1: SchemaId = SchemaId::from_name("tsundoku.pci.bus.v1");
    pub const NET_PACKET_V1: SchemaId = SchemaId::from_name("tsundoku.net.packet.v1");
    pub const NET_RPC_V1: SchemaId = SchemaId::from_name("tsundoku.net.rpc.v1");
    pub const FOREIGN_SYSCALL_V1: SchemaId = SchemaId::from_name("tsundoku.compat.syscall.v1");
    pub const CONTROL_V1: SchemaId = SchemaId::from_name("tsundoku.control.v1");
    pub const SHISHO_SHELL_V1: SchemaId = SchemaId::from_name("tsundoku.shisho.shell.v1");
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

bitflags! {
    /// Keyboard modifier bitmask carried in [`KeyEventPayload`].
    #[repr(transparent)]
    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
    pub struct KeyModifiers: u16 {
        const SHIFT = 1 << 0;
        const CTRL = 1 << 1;
        const ALT = 1 << 2;
        const CAPS_LOCK = 1 << 3;
        const EXTENDED = 1 << 4;
    }
}

/// Direction of a local port slot mapped into a node's [`ControlPage`].
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PortDirection {
    Unused = 0,
    Input = 1,
    Output = 2,
}

impl PortDirection {
    pub const fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::Input,
            2 => Self::Output,
            _ => Self::Unused,
        }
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

/// 24-byte inline payload for `tsundoku.hw.irq.v1` hardware IRQ notifications.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct IrqEventPayload {
    pub gsi: u32,
    pub count: u32,
    pub timestamp_ns: u64,
    pub raw_byte: u8,
    pub has_raw_byte: u8,
    pub _reserved: [u8; 6],
}

impl IrqEventPayload {
    pub const BYTE_LEN: usize = 24;

    pub fn to_bytes(&self) -> [u8; Self::BYTE_LEN] {
        let mut buf = [0u8; Self::BYTE_LEN];
        buf[0..4].copy_from_slice(&self.gsi.to_le_bytes());
        buf[4..8].copy_from_slice(&self.count.to_le_bytes());
        buf[8..16].copy_from_slice(&self.timestamp_ns.to_le_bytes());
        buf[16] = self.raw_byte;
        buf[17] = self.has_raw_byte;
        buf[18..24].copy_from_slice(&self._reserved);
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::BYTE_LEN {
            return None;
        }
        let mut u32_buf = [0u8; 4];
        let mut u64_buf = [0u8; 8];
        let mut reserved = [0u8; 6];

        u32_buf.copy_from_slice(&buf[0..4]);
        let gsi = u32::from_le_bytes(u32_buf);
        u32_buf.copy_from_slice(&buf[4..8]);
        let count = u32::from_le_bytes(u32_buf);
        u64_buf.copy_from_slice(&buf[8..16]);
        let timestamp_ns = u64::from_le_bytes(u64_buf);
        reserved.copy_from_slice(&buf[18..24]);

        Some(Self {
            gsi,
            count,
            timestamp_ns,
            raw_byte: buf[16],
            has_raw_byte: buf[17],
            _reserved: reserved,
        })
    }

    pub fn to_msg_slot(&self, seq: u32) -> Result<MsgSlot, AbiError> {
        MsgSlot::inline(schema::IRQ_EVENT_V1, seq, &self.to_bytes())
    }

    pub fn from_msg_slot(slot: &MsgSlot) -> Option<Self> {
        if slot.schema_id != schema::IRQ_EVENT_V1
            || !slot.flags.contains(MsgFlags::INLINE)
            || (slot.len as usize) < Self::BYTE_LEN
        {
            return None;
        }
        Self::from_bytes(&slot.payload[..Self::BYTE_LEN])
    }
}

/// 16-byte inline payload for `tsundoku.input.key.v1` decoded keyboard events.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyEventPayload {
    pub scancode: u16,
    pub modifiers: KeyModifiers,
    pub codepoint: u32,
    pub pressed: u8,
    pub _reserved: [u8; 7],
}

impl KeyEventPayload {
    pub const BYTE_LEN: usize = 16;

    pub fn to_bytes(&self) -> [u8; Self::BYTE_LEN] {
        let mut buf = [0u8; Self::BYTE_LEN];
        buf[0..2].copy_from_slice(&self.scancode.to_le_bytes());
        buf[2..4].copy_from_slice(&self.modifiers.bits().to_le_bytes());
        buf[4..8].copy_from_slice(&self.codepoint.to_le_bytes());
        buf[8] = self.pressed;
        buf[9..16].copy_from_slice(&self._reserved);
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::BYTE_LEN {
            return None;
        }
        let mut u16_buf = [0u8; 2];
        let mut u32_buf = [0u8; 4];
        let mut reserved = [0u8; 7];

        u16_buf.copy_from_slice(&buf[0..2]);
        let scancode = u16::from_le_bytes(u16_buf);
        u16_buf.copy_from_slice(&buf[2..4]);
        let modifiers = KeyModifiers::from_bits_truncate(u16::from_le_bytes(u16_buf));
        u32_buf.copy_from_slice(&buf[4..8]);
        let codepoint = u32::from_le_bytes(u32_buf);
        reserved.copy_from_slice(&buf[9..16]);

        Some(Self {
            scancode,
            modifiers,
            codepoint,
            pressed: buf[8],
            _reserved: reserved,
        })
    }

    pub fn to_msg_slot(&self, seq: u32) -> Result<MsgSlot, AbiError> {
        MsgSlot::inline(schema::KEY_EVENT_V1, seq, &self.to_bytes())
    }

    pub fn from_msg_slot(slot: &MsgSlot) -> Option<Self> {
        if slot.schema_id != schema::KEY_EVENT_V1
            || !slot.flags.contains(MsgFlags::INLINE)
            || (slot.len as usize) < Self::BYTE_LEN
        {
            return None;
        }
        Self::from_bytes(&slot.payload[..Self::BYTE_LEN])
    }
}

/// 48-byte inline payload for `tsundoku.console.text.v1` console text chunks.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ConsoleTextChunk {
    pub len: u8,
    pub flags: u8,
    pub bytes: [u8; MAX_CONSOLE_TEXT_BYTES],
}

impl ConsoleTextChunk {
    pub const BYTE_LEN: usize = MAX_INLINE_PAYLOAD;
    pub const FLAG_FLUSH: u8 = 1 << 0;
    pub const FLAG_CLEAR: u8 = 1 << 1;

    pub fn from_bytes_slice(data: &[u8], flags: u8) -> Result<Self, AbiError> {
        if data.len() > MAX_CONSOLE_TEXT_BYTES {
            return Err(AbiError::InvalidArg);
        }
        let mut bytes = [0u8; MAX_CONSOLE_TEXT_BYTES];
        bytes[..data.len()].copy_from_slice(data);
        Ok(Self {
            len: data.len() as u8,
            flags,
            bytes,
        })
    }

    pub fn as_bytes(&self) -> &[u8] {
        let len = (self.len as usize).min(MAX_CONSOLE_TEXT_BYTES);
        &self.bytes[..len]
    }

    pub fn as_str(&self) -> Option<&str> {
        core::str::from_utf8(self.as_bytes()).ok()
    }

    pub fn to_bytes(&self) -> [u8; Self::BYTE_LEN] {
        let mut buf = [0u8; Self::BYTE_LEN];
        buf[0] = self.len;
        buf[1] = self.flags;
        buf[2..48].copy_from_slice(&self.bytes);
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < 2 {
            return None;
        }
        let len = buf[0] as usize;
        if len > MAX_CONSOLE_TEXT_BYTES || buf.len() < 2 + len {
            return None;
        }
        let mut bytes = [0u8; MAX_CONSOLE_TEXT_BYTES];
        bytes[..len].copy_from_slice(&buf[2..2 + len]);
        Some(Self {
            len: buf[0],
            flags: buf[1],
            bytes,
        })
    }

    pub fn to_msg_slot(&self, seq: u32) -> Result<MsgSlot, AbiError> {
        let wire_len = 2 + (self.len as usize).min(MAX_CONSOLE_TEXT_BYTES);
        let raw = self.to_bytes();
        MsgSlot::inline(schema::CONSOLE_TEXT_V1, seq, &raw[..wire_len])
    }

    pub fn from_msg_slot(slot: &MsgSlot) -> Option<Self> {
        if slot.schema_id != schema::CONSOLE_TEXT_V1 || !slot.flags.contains(MsgFlags::INLINE) {
            return None;
        }
        let valid_len = (slot.len as usize).min(MAX_INLINE_PAYLOAD);
        Self::from_bytes(&slot.payload[..valid_len])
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

impl ConsumerCursor {
    pub const fn new() -> Self {
        Self {
            head: AtomicU32::new(0),
            _pad: [0u8; CACHE_LINE_SIZE - size_of::<AtomicU32>()],
        }
    }
}

impl Default for ConsumerCursor {
    fn default() -> Self {
        Self::new()
    }
}

/// Cache-line-isolated producer cursor inside [`RingHeader`].
#[repr(C, align(64))]
#[derive(Debug)]
pub struct ProducerCursor {
    pub tail: AtomicU32,
    pub pending_notify: AtomicU32,
    pub _pad: [u8; CACHE_LINE_SIZE - 2 * size_of::<AtomicU32>()],
}

impl ProducerCursor {
    pub const fn new() -> Self {
        Self {
            tail: AtomicU32::new(0),
            pending_notify: AtomicU32::new(0),
            _pad: [0u8; CACHE_LINE_SIZE - 2 * size_of::<AtomicU32>()],
        }
    }
}

impl Default for ProducerCursor {
    fn default() -> Self {
        Self::new()
    }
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

impl RingMeta {
    pub const fn new(schema_id: SchemaId, port_id: PortId, capacity: u32) -> Self {
        Self {
            schema_id,
            port_id,
            capacity_mask: capacity.saturating_sub(1),
            state: AtomicU32::new(PortState::Active as u32),
            flags: 0,
            _reserved: [0u8; CACHE_LINE_SIZE - 28],
        }
    }
}

/// Shared SPSC ring header placed at the start of a shared memory port region.
#[repr(C, align(64))]
#[derive(Debug)]
pub struct RingHeader {
    pub consumer: ConsumerCursor,
    pub producer: ProducerCursor,
    pub meta: RingMeta,
}

impl RingHeader {
    pub const fn new(schema_id: SchemaId, port_id: PortId, capacity: u32) -> Self {
        Self {
            consumer: ConsumerCursor::new(),
            producer: ProducerCursor::new(),
            meta: RingMeta::new(schema_id, port_id, capacity),
        }
    }

    /// Returns the number of slots in this ring (`capacity_mask + 1`).
    pub const fn capacity(&self) -> usize {
        (self.meta.capacity_mask as usize) + 1
    }
}

/// Optional linear framebuffer capability metadata passed to display nodes in [`ControlPage`].
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct FramebufferMeta {
    pub vaddr: u64,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub bpp: u16,
    pub pixel_format: u16,
}

impl FramebufferMeta {
    pub const ZEROED: Self = Self {
        vaddr: 0,
        size: 0,
        width: 0,
        height: 0,
        pitch: 0,
        bpp: 0,
        pixel_format: 0,
    };
}

/// 16-byte inline metadata stored in [`PageTransferDesc::inline_meta`] for `FRAMEBUFFER_V1` banners.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct BannerFrameMeta {
    pub width: u32,
    pub height: u32,
    pub frame_id: u32,
    pub checksum: u32,
}

impl BannerFrameMeta {
    pub fn to_bytes(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&self.width.to_le_bytes());
        out[4..8].copy_from_slice(&self.height.to_le_bytes());
        out[8..12].copy_from_slice(&self.frame_id.to_le_bytes());
        out[12..16].copy_from_slice(&self.checksum.to_le_bytes());
        out
    }

    pub fn from_bytes(buf: &[u8; 16]) -> Self {
        let mut u32_buf = [0u8; 4];
        u32_buf.copy_from_slice(&buf[0..4]);
        let width = u32::from_le_bytes(u32_buf);
        u32_buf.copy_from_slice(&buf[4..8]);
        let height = u32::from_le_bytes(u32_buf);
        u32_buf.copy_from_slice(&buf[8..12]);
        let frame_id = u32::from_le_bytes(u32_buf);
        u32_buf.copy_from_slice(&buf[12..16]);
        let checksum = u32::from_le_bytes(u32_buf);
        Self {
            width,
            height,
            frame_id,
            checksum,
        }
    }
}

/// Scheduler Quality-of-Service (QoS) class modeled after macOS Darwin/XNU tiers.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum NodeQos {
    /// Time-critical input/audio/driver threads (4-tick quantum, highest priority).
    Realtime = 0,
    /// User-facing interactive UI/console/shell threads (3-tick quantum).
    Interactive = 1,
    /// Standard service nodes (2-tick quantum).
    #[default]
    Default = 2,
    /// Energy-saving background / App Nap tier (1-tick quantum, lowest priority).
    Background = 3,
}

impl NodeQos {
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Realtime),
            1 => Some(Self::Interactive),
            2 => Some(Self::Default),
            3 => Some(Self::Background),
            _ => None,
        }
    }

    pub const fn quantum_ticks(self) -> u64 {
        match self {
            Self::Realtime => 4,
            Self::Interactive => 3,
            Self::Default => 2,
            Self::Background => 1,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Realtime => "Realtime",
            Self::Interactive => "Interactive",
            Self::Default => "Default",
            Self::Background => "AppNap/Bg",
        }
    }
}

/// Supervisor control command opcode sent by `Shisho` over `tsundoku.control.v1`.
#[repr(u16)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ControlOp {
    SpawnNode = 1,
    DestroyNode = 2,
    CreatePort = 3,
    BindPort = 4,
    SetPortState = 5,
    RewirePort = 6,
    QueryNodeStatus = 7,
    Shutdown = 8,
    QuerySysInfo = 9,
    ReadKernelLog = 10,
    GetEntropy = 11,
    SetNodeQos = 12,
    SetNodePaused = 13,
    QueryNodeStats = 14,
}

impl ControlOp {
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::SpawnNode),
            2 => Some(Self::DestroyNode),
            3 => Some(Self::CreatePort),
            4 => Some(Self::BindPort),
            5 => Some(Self::SetPortState),
            6 => Some(Self::RewirePort),
            7 => Some(Self::QueryNodeStatus),
            8 => Some(Self::Shutdown),
            9 => Some(Self::QuerySysInfo),
            10 => Some(Self::ReadKernelLog),
            11 => Some(Self::GetEntropy),
            12 => Some(Self::SetNodeQos),
            13 => Some(Self::SetNodePaused),
            14 => Some(Self::QueryNodeStats),
            _ => None,
        }
    }
}

bitflags! {
    /// Capability flags requested by `Shisho` when spawning a Ring 3 node.
    #[repr(transparent)]
    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
    pub struct SpawnCapFlags: u16 {
        /// Grant `MmioCap` to the primary Limine linear framebuffer.
        const FRAMEBUFFER_MMIO = 1 << 0;
        /// Grant `IoPortCap(0x60, 0x64)` for the PS/2 i8042 controller.
        const PS2_IOPORTS = 1 << 1;
        /// Grant `IoPortCap(0xCF8..=0xCFF)` for PCI Type 1 configuration space scanning.
        const PCI_CONFIG = 1 << 2;
        /// Grant discovered VirtIO-Blk PCI BAR0 + `DmaCap` (128 KiB pinned contiguous DMA buffer).
        const VIRTIO_BLK = 1 << 3;
        /// Grant a pinned physically contiguous `DmaCap` region (`DEFAULT_DMA_PAGES` x 4 KiB).
        const DMA_BUFFER = 1 << 4;
        /// Grant discovered VirtIO-Net PCI BAR0 + `DmaCap` (128 KiB pinned contiguous DMA buffer).
        const VIRTIO_NET = 1 << 5;
    }
}

/// 16-byte metadata carried in [`PageTransferDesc::inline_meta`] (or inline slot) for `schema::NET_PACKET_V1`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct NetPacketMeta {
    pub frame_len: u32,
    pub flags: u32,
    pub mac: [u8; 6],
    pub _pad: [u8; 2],
}

impl NetPacketMeta {
    pub const BYTE_LEN: usize = 16;
    pub const FLAG_TX: u32 = 1 << 0;
    pub const FLAG_RX: u32 = 1 << 1;
    pub const FLAG_MAC_ANNOUNCE: u32 = 1 << 2;
    pub const FLAG_RECYCLE: u32 = 1 << 3;

    pub fn to_bytes(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&self.frame_len.to_le_bytes());
        out[4..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..14].copy_from_slice(&self.mac);
        out[14..16].copy_from_slice(&self._pad);
        out
    }

    pub fn from_bytes(buf: &[u8]) -> Self {
        let mut b4 = [0u8; 4];
        let mut mac = [0u8; 6];
        let mut pad = [0u8; 2];
        b4.copy_from_slice(&buf[0..4]);
        let frame_len = u32::from_le_bytes(b4);
        b4.copy_from_slice(&buf[4..8]);
        let flags = u32::from_le_bytes(b4);
        mac.copy_from_slice(&buf[8..14]);
        pad.copy_from_slice(&buf[14..16]);
        Self {
            frame_len,
            flags,
            mac,
            _pad: pad,
        }
    }

    pub fn to_msg_slot(&self, seq: u32) -> Result<MsgSlot, AbiError> {
        MsgSlot::inline(schema::NET_PACKET_V1, seq, &self.to_bytes())
    }

    pub fn from_msg_slot(slot: &MsgSlot) -> Option<Self> {
        if slot.schema_id != schema::NET_PACKET_V1
            || !slot.flags.contains(MsgFlags::INLINE)
            || (slot.len as usize) < Self::BYTE_LEN
        {
            return None;
        }
        Some(Self::from_bytes(&slot.payload[..Self::BYTE_LEN]))
    }
}

/// Pinned physically contiguous DMA buffer descriptor exposed in [`ControlPage`].
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct DmaRegionMeta {
    pub vaddr: u64,
    pub paddr: u64,
    pub size: u64,
}

impl DmaRegionMeta {
    pub const ZEROED: Self = Self {
        vaddr: 0,
        paddr: 0,
        size: 0,
    };
}

/// 32-byte PCI device descriptor exposed in [`ControlPage`] and published over `schema::PCI_BUS_V1`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct PciDeviceMeta {
    pub bar0_addr: u64,
    pub bar0_size: u64,
    pub vendor_id: u16,
    pub device_id: u16,
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub bar0_is_io: u8,
    pub class_code: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub irq_line: u8,
    pub _reserved: u32,
}

impl PciDeviceMeta {
    pub const BYTE_LEN: usize = 32;
    pub const ZEROED: Self = Self {
        bar0_addr: 0,
        bar0_size: 0,
        vendor_id: 0,
        device_id: 0,
        bus: 0,
        dev: 0,
        func: 0,
        bar0_is_io: 0,
        class_code: 0,
        subclass: 0,
        prog_if: 0,
        irq_line: 0,
        _reserved: 0,
    };

    pub fn to_bytes(&self) -> [u8; Self::BYTE_LEN] {
        let mut out = [0u8; Self::BYTE_LEN];
        out[0..8].copy_from_slice(&self.bar0_addr.to_le_bytes());
        out[8..16].copy_from_slice(&self.bar0_size.to_le_bytes());
        out[16..18].copy_from_slice(&self.vendor_id.to_le_bytes());
        out[18..20].copy_from_slice(&self.device_id.to_le_bytes());
        out[20] = self.bus;
        out[21] = self.dev;
        out[22] = self.func;
        out[23] = self.bar0_is_io;
        out[24] = self.class_code;
        out[25] = self.subclass;
        out[26] = self.prog_if;
        out[27] = self.irq_line;
        out[28..32].copy_from_slice(&self._reserved.to_le_bytes());
        out
    }

    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::BYTE_LEN {
            return None;
        }
        let mut b8 = [0u8; 8];
        let mut b2 = [0u8; 2];
        let mut b4 = [0u8; 4];
        b8.copy_from_slice(&buf[0..8]);
        let bar0_addr = u64::from_le_bytes(b8);
        b8.copy_from_slice(&buf[8..16]);
        let bar0_size = u64::from_le_bytes(b8);
        b2.copy_from_slice(&buf[16..18]);
        let vendor_id = u16::from_le_bytes(b2);
        b2.copy_from_slice(&buf[18..20]);
        let device_id = u16::from_le_bytes(b2);
        b4.copy_from_slice(&buf[28..32]);
        Some(Self {
            bar0_addr,
            bar0_size,
            vendor_id,
            device_id,
            bus: buf[20],
            dev: buf[21],
            func: buf[22],
            bar0_is_io: buf[23],
            class_code: buf[24],
            subclass: buf[25],
            prog_if: buf[26],
            irq_line: buf[27],
            _reserved: u32::from_le_bytes(b4),
        })
    }

    pub fn to_msg_slot(&self, seq: u32) -> Result<MsgSlot, AbiError> {
        MsgSlot::inline(schema::PCI_BUS_V1, seq, &self.to_bytes())
    }

    pub fn from_msg_slot(slot: &MsgSlot) -> Option<Self> {
        if slot.schema_id != schema::PCI_BUS_V1
            || !slot.flags.contains(MsgFlags::INLINE)
            || (slot.len as usize) < Self::BYTE_LEN
        {
            return None;
        }
        Self::from_bytes(&slot.payload[..Self::BYTE_LEN])
    }
}

/// Block I/O operation code for `schema::BLK_IO_V1`.
#[repr(u16)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BlkIoOp {
    Read = 1,
    Write = 2,
    Flush = 3,
    Identify = 4,
}

impl BlkIoOp {
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::Read),
            2 => Some(Self::Write),
            3 => Some(Self::Flush),
            4 => Some(Self::Identify),
            _ => None,
        }
    }
}

/// 24-byte inline block request (`Read` / `Flush` / `Identify`) over `schema::BLK_IO_V1`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct BlkIoRequest {
    pub req_id: u32,
    pub op: u16,
    pub block_count: u16,
    pub lba: u64,
    pub flags: u64,
}

impl BlkIoRequest {
    pub const BYTE_LEN: usize = 24;

    pub fn to_bytes(&self) -> [u8; Self::BYTE_LEN] {
        let mut out = [0u8; Self::BYTE_LEN];
        out[0..4].copy_from_slice(&self.req_id.to_le_bytes());
        out[4..6].copy_from_slice(&self.op.to_le_bytes());
        out[6..8].copy_from_slice(&self.block_count.to_le_bytes());
        out[8..16].copy_from_slice(&self.lba.to_le_bytes());
        out[16..24].copy_from_slice(&self.flags.to_le_bytes());
        out
    }

    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::BYTE_LEN {
            return None;
        }
        let mut b4 = [0u8; 4];
        let mut b2 = [0u8; 2];
        let mut b8 = [0u8; 8];
        b4.copy_from_slice(&buf[0..4]);
        let req_id = u32::from_le_bytes(b4);
        b2.copy_from_slice(&buf[4..6]);
        let op = u16::from_le_bytes(b2);
        b2.copy_from_slice(&buf[6..8]);
        let block_count = u16::from_le_bytes(b2);
        b8.copy_from_slice(&buf[8..16]);
        let lba = u64::from_le_bytes(b8);
        b8.copy_from_slice(&buf[16..24]);
        let flags = u64::from_le_bytes(b8);
        Some(Self {
            req_id,
            op,
            block_count,
            lba,
            flags,
        })
    }

    pub fn to_msg_slot(&self, seq: u32) -> Result<MsgSlot, AbiError> {
        MsgSlot::inline(schema::BLK_IO_V1, seq, &self.to_bytes())
    }

    pub fn from_msg_slot(slot: &MsgSlot) -> Option<Self> {
        if slot.schema_id != schema::BLK_IO_V1
            || !slot.flags.contains(MsgFlags::INLINE)
            || (slot.len as usize) < Self::BYTE_LEN
        {
            return None;
        }
        Self::from_bytes(&slot.payload[..Self::BYTE_LEN])
    }
}

/// 24-byte inline block reply (`Write` / `Flush` / `Identify` / error) over `schema::BLK_IO_V1`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct BlkIoReply {
    pub req_id: u32,
    pub op: u16,
    pub status: i16,
    pub value: u64,
    pub block_size: u32,
    pub _pad: u32,
}

impl BlkIoReply {
    pub const BYTE_LEN: usize = 24;

    pub fn to_bytes(&self) -> [u8; Self::BYTE_LEN] {
        let mut out = [0u8; Self::BYTE_LEN];
        out[0..4].copy_from_slice(&self.req_id.to_le_bytes());
        out[4..6].copy_from_slice(&self.op.to_le_bytes());
        out[6..8].copy_from_slice(&self.status.to_le_bytes());
        out[8..16].copy_from_slice(&self.value.to_le_bytes());
        out[16..20].copy_from_slice(&self.block_size.to_le_bytes());
        out[20..24].copy_from_slice(&self._pad.to_le_bytes());
        out
    }

    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::BYTE_LEN {
            return None;
        }
        let mut b4 = [0u8; 4];
        let mut b2 = [0u8; 2];
        let mut b8 = [0u8; 8];
        b4.copy_from_slice(&buf[0..4]);
        let req_id = u32::from_le_bytes(b4);
        b2.copy_from_slice(&buf[4..6]);
        let op = u16::from_le_bytes(b2);
        b2.copy_from_slice(&buf[6..8]);
        let status = i16::from_le_bytes(b2);
        b8.copy_from_slice(&buf[8..16]);
        let value = u64::from_le_bytes(b8);
        b4.copy_from_slice(&buf[16..20]);
        let block_size = u32::from_le_bytes(b4);
        b4.copy_from_slice(&buf[20..24]);
        let _pad = u32::from_le_bytes(b4);
        Some(Self {
            req_id,
            op,
            status,
            value,
            block_size,
            _pad,
        })
    }

    pub fn to_msg_slot(&self, seq: u32) -> Result<MsgSlot, AbiError> {
        MsgSlot::inline(schema::BLK_IO_V1, seq, &self.to_bytes())
    }

    pub fn from_msg_slot(slot: &MsgSlot) -> Option<Self> {
        if slot.schema_id != schema::BLK_IO_V1
            || !slot.flags.contains(MsgFlags::INLINE)
            || (slot.len as usize) < Self::BYTE_LEN
        {
            return None;
        }
        Self::from_bytes(&slot.payload[..Self::BYTE_LEN])
    }
}

/// 16-byte `PageTransferDesc::inline_meta` for Zero-Copy `BLK_IO_V1` page writes and read replies.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct BlkIoPageMeta {
    pub req_id: u32,
    pub op: u16,
    pub status: i16,
    pub lba: u64,
}

impl BlkIoPageMeta {
    pub fn to_bytes(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&self.req_id.to_le_bytes());
        out[4..6].copy_from_slice(&self.op.to_le_bytes());
        out[6..8].copy_from_slice(&self.status.to_le_bytes());
        out[8..16].copy_from_slice(&self.lba.to_le_bytes());
        out
    }

    pub fn from_bytes(buf: &[u8; 16]) -> Self {
        let mut b4 = [0u8; 4];
        let mut b2 = [0u8; 2];
        let mut b8 = [0u8; 8];
        b4.copy_from_slice(&buf[0..4]);
        let req_id = u32::from_le_bytes(b4);
        b2.copy_from_slice(&buf[4..6]);
        let op = u16::from_le_bytes(b2);
        b2.copy_from_slice(&buf[6..8]);
        let status = i16::from_le_bytes(b2);
        b8.copy_from_slice(&buf[8..16]);
        let lba = u64::from_le_bytes(b8);
        Self {
            req_id,
            op,
            status,
            lba,
        }
    }
}

/// Filesystem RPC opcode for `schema::FS_RPC_V1` (`BunkoFS`).
#[repr(u16)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FsRpcOp {
    Open = 1,
    Read = 2,
    Write = 3,
    Stat = 4,
    ReadDir = 5,
    Mkdir = 6,
    Unlink = 7,
    Rename = 8,
    Sync = 9,
    MountSubtree = 10,
    StatFs = 11,
}

impl FsRpcOp {
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::Open),
            2 => Some(Self::Read),
            3 => Some(Self::Write),
            4 => Some(Self::Stat),
            5 => Some(Self::ReadDir),
            6 => Some(Self::Mkdir),
            7 => Some(Self::Unlink),
            8 => Some(Self::Rename),
            9 => Some(Self::Sync),
            10 => Some(Self::MountSubtree),
            11 => Some(Self::StatFs),
            _ => None,
        }
    }
}

/// 48-byte inline filesystem RPC request over `schema::FS_RPC_V1`.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FsRpcRequest {
    pub req_id: u32,
    pub op: u16,
    pub flags: u8,
    pub path_len: u8,
    pub arg0: u64,
    pub arg1: u32,
    pub path: [u8; 28],
}

impl FsRpcRequest {
    pub const BYTE_LEN: usize = MAX_INLINE_PAYLOAD;
    pub const FLAG_CREATE: u8 = 1 << 0;
    pub const FLAG_TRUNCATE: u8 = 1 << 1;
    pub const FLAG_READONLY: u8 = 1 << 2;

    pub fn new_path(
        req_id: u32,
        op: FsRpcOp,
        flags: u8,
        arg0: u64,
        arg1: u32,
        path_str: &str,
    ) -> Result<Self, AbiError> {
        let bytes = path_str.as_bytes();
        if bytes.len() > 28 {
            return Err(AbiError::InvalidArg);
        }
        let mut path = [0u8; 28];
        path[..bytes.len()].copy_from_slice(bytes);
        Ok(Self {
            req_id,
            op: op as u16,
            flags,
            path_len: bytes.len() as u8,
            arg0,
            arg1,
            path,
        })
    }

    pub fn path_str(&self) -> Option<&str> {
        let len = (self.path_len as usize).min(28);
        core::str::from_utf8(&self.path[..len]).ok()
    }

    pub fn to_bytes(&self) -> [u8; Self::BYTE_LEN] {
        let mut out = [0u8; Self::BYTE_LEN];
        out[0..4].copy_from_slice(&self.req_id.to_le_bytes());
        out[4..6].copy_from_slice(&self.op.to_le_bytes());
        out[6] = self.flags;
        out[7] = self.path_len;
        out[8..16].copy_from_slice(&self.arg0.to_le_bytes());
        out[16..20].copy_from_slice(&self.arg1.to_le_bytes());
        out[20..48].copy_from_slice(&self.path);
        out
    }

    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::BYTE_LEN {
            return None;
        }
        let mut b4 = [0u8; 4];
        let mut b2 = [0u8; 2];
        let mut b8 = [0u8; 8];
        let mut path = [0u8; 28];
        b4.copy_from_slice(&buf[0..4]);
        let req_id = u32::from_le_bytes(b4);
        b2.copy_from_slice(&buf[4..6]);
        let op = u16::from_le_bytes(b2);
        b8.copy_from_slice(&buf[8..16]);
        let arg0 = u64::from_le_bytes(b8);
        b4.copy_from_slice(&buf[16..20]);
        let arg1 = u32::from_le_bytes(b4);
        path.copy_from_slice(&buf[20..48]);
        Some(Self {
            req_id,
            op,
            flags: buf[6],
            path_len: buf[7],
            arg0,
            arg1,
            path,
        })
    }

    pub fn to_msg_slot(&self, seq: u32) -> Result<MsgSlot, AbiError> {
        MsgSlot::inline(schema::FS_RPC_V1, seq, &self.to_bytes())
    }

    pub fn from_msg_slot(slot: &MsgSlot) -> Option<Self> {
        if slot.schema_id != schema::FS_RPC_V1
            || !slot.flags.contains(MsgFlags::INLINE)
            || (slot.len as usize) < Self::BYTE_LEN
        {
            return None;
        }
        Self::from_bytes(&slot.payload[..Self::BYTE_LEN])
    }
}

/// 48-byte inline filesystem RPC reply over `schema::FS_RPC_V1`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct FsRpcReply {
    pub req_id: u32,
    pub status: i32,
    pub inode_id: u64,
    pub size: u64,
    pub mode_flags: u64,
    pub extra: [u8; 16],
}

impl FsRpcReply {
    pub const BYTE_LEN: usize = MAX_INLINE_PAYLOAD;

    pub fn to_bytes(&self) -> [u8; Self::BYTE_LEN] {
        let mut out = [0u8; Self::BYTE_LEN];
        out[0..4].copy_from_slice(&self.req_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.status.to_le_bytes());
        out[8..16].copy_from_slice(&self.inode_id.to_le_bytes());
        out[16..24].copy_from_slice(&self.size.to_le_bytes());
        out[24..32].copy_from_slice(&self.mode_flags.to_le_bytes());
        out[32..48].copy_from_slice(&self.extra);
        out
    }

    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::BYTE_LEN {
            return None;
        }
        let mut b4 = [0u8; 4];
        let mut b8 = [0u8; 8];
        let mut extra = [0u8; 16];
        b4.copy_from_slice(&buf[0..4]);
        let req_id = u32::from_le_bytes(b4);
        b4.copy_from_slice(&buf[4..8]);
        let status = i32::from_le_bytes(b4);
        b8.copy_from_slice(&buf[8..16]);
        let inode_id = u64::from_le_bytes(b8);
        b8.copy_from_slice(&buf[16..24]);
        let size = u64::from_le_bytes(b8);
        b8.copy_from_slice(&buf[24..32]);
        let mode_flags = u64::from_le_bytes(b8);
        extra.copy_from_slice(&buf[32..48]);
        Some(Self {
            req_id,
            status,
            inode_id,
            size,
            mode_flags,
            extra,
        })
    }

    pub fn to_msg_slot(&self, seq: u32) -> Result<MsgSlot, AbiError> {
        MsgSlot::inline(schema::FS_RPC_V1, seq, &self.to_bytes())
    }

    pub fn from_msg_slot(slot: &MsgSlot) -> Option<Self> {
        if slot.schema_id != schema::FS_RPC_V1
            || !slot.flags.contains(MsgFlags::INLINE)
            || (slot.len as usize) < Self::BYTE_LEN
        {
            return None;
        }
        Self::from_bytes(&slot.payload[..Self::BYTE_LEN])
    }
}

/// 16-byte `PageTransferDesc::inline_meta` for Zero-Copy `FS_RPC_V1` file writes and read replies.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct FsRpcPageMeta {
    pub req_id: u32,
    pub op: u16,
    pub status: i16,
    pub inode_id: u32,
    pub byte_len: u32,
}

impl FsRpcPageMeta {
    /// Flag placed in `status` on a `Write` request to append at EOF instead of writing at offset 0.
    pub const REQ_FLAG_APPEND: i16 = 1;

    pub fn to_bytes(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&self.req_id.to_le_bytes());
        out[4..6].copy_from_slice(&self.op.to_le_bytes());
        out[6..8].copy_from_slice(&self.status.to_le_bytes());
        out[8..12].copy_from_slice(&self.inode_id.to_le_bytes());
        out[12..16].copy_from_slice(&self.byte_len.to_le_bytes());
        out
    }

    pub fn from_bytes(buf: &[u8; 16]) -> Self {
        let mut b4 = [0u8; 4];
        let mut b2 = [0u8; 2];
        b4.copy_from_slice(&buf[0..4]);
        let req_id = u32::from_le_bytes(b4);
        b2.copy_from_slice(&buf[4..6]);
        let op = u16::from_le_bytes(b2);
        b2.copy_from_slice(&buf[6..8]);
        let status = i16::from_le_bytes(b2);
        b4.copy_from_slice(&buf[8..12]);
        let inode_id = u32::from_le_bytes(b4);
        b4.copy_from_slice(&buf[12..16]);
        let byte_len = u32::from_le_bytes(b4);
        Self {
            req_id,
            op,
            status,
            inode_id,
            byte_len,
        }
    }
}

/// Change notification event kind emitted over `schema::FS_DELTA_V1`.
#[repr(u16)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FsDeltaKind {
    Created = 1,
    Modified = 2,
    Deleted = 3,
    Renamed = 4,
}

impl FsDeltaKind {
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::Created),
            2 => Some(Self::Modified),
            3 => Some(Self::Deleted),
            4 => Some(Self::Renamed),
            _ => None,
        }
    }
}

/// 48-byte inline filesystem change notification emitted by `BunkoFS` over `schema::FS_DELTA_V1`.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FsDeltaEvent {
    pub kind: u16,
    pub name_len: u16,
    pub flags: u32,
    pub inode_id: u64,
    pub size: u64,
    pub name: [u8; 24],
}

impl FsDeltaEvent {
    pub const BYTE_LEN: usize = MAX_INLINE_PAYLOAD;

    pub fn new(kind: FsDeltaKind, inode_id: u64, size: u64, name_str: &str) -> Self {
        let bytes = name_str.as_bytes();
        let take = bytes.len().min(24);
        let mut name = [0u8; 24];
        name[..take].copy_from_slice(&bytes[..take]);
        Self {
            kind: kind as u16,
            name_len: take as u16,
            flags: 0,
            inode_id,
            size,
            name,
        }
    }

    pub fn name_str(&self) -> Option<&str> {
        let len = (self.name_len as usize).min(24);
        core::str::from_utf8(&self.name[..len]).ok()
    }

    pub fn to_bytes(&self) -> [u8; Self::BYTE_LEN] {
        let mut out = [0u8; Self::BYTE_LEN];
        out[0..2].copy_from_slice(&self.kind.to_le_bytes());
        out[2..4].copy_from_slice(&self.name_len.to_le_bytes());
        out[4..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..16].copy_from_slice(&self.inode_id.to_le_bytes());
        out[16..24].copy_from_slice(&self.size.to_le_bytes());
        out[24..48].copy_from_slice(&self.name);
        out
    }

    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::BYTE_LEN {
            return None;
        }
        let mut b2 = [0u8; 2];
        let mut b4 = [0u8; 4];
        let mut b8 = [0u8; 8];
        let mut name = [0u8; 24];
        b2.copy_from_slice(&buf[0..2]);
        let kind = u16::from_le_bytes(b2);
        b2.copy_from_slice(&buf[2..4]);
        let name_len = u16::from_le_bytes(b2);
        b4.copy_from_slice(&buf[4..8]);
        let flags = u32::from_le_bytes(b4);
        b8.copy_from_slice(&buf[8..16]);
        let inode_id = u64::from_le_bytes(b8);
        b8.copy_from_slice(&buf[16..24]);
        let size = u64::from_le_bytes(b8);
        name.copy_from_slice(&buf[24..48]);
        Some(Self {
            kind,
            name_len,
            flags,
            inode_id,
            size,
            name,
        })
    }

    pub fn to_msg_slot(&self, seq: u32) -> Result<MsgSlot, AbiError> {
        MsgSlot::inline(schema::FS_DELTA_V1, seq, &self.to_bytes())
    }

    pub fn from_msg_slot(slot: &MsgSlot) -> Option<Self> {
        if slot.schema_id != schema::FS_DELTA_V1
            || !slot.flags.contains(MsgFlags::INLINE)
            || (slot.len as usize) < Self::BYTE_LEN
        {
            return None;
        }
        Self::from_bytes(&slot.payload[..Self::BYTE_LEN])
    }
}

/// 48-byte inline supervisor control command (`Shisho` -> `Hon`) over `schema::CONTROL_V1`.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ShishoControlCmd {
    pub op: u16,
    pub flags: u16,
    pub arg_u32: u32,
    pub arg0: u64,
    pub arg1: u64,
    pub name: [u8; 24],
}

impl ShishoControlCmd {
    pub const BYTE_LEN: usize = MAX_INLINE_PAYLOAD;
    pub const NO_IRQ_GSI: u32 = u32::MAX;

    pub fn spawn_node(binary_name: &str, caps: SpawnCapFlags) -> Result<Self, AbiError> {
        let bytes = binary_name.as_bytes();
        if bytes.is_empty() || bytes.len() > 24 {
            return Err(AbiError::InvalidArg);
        }
        let mut name = [0u8; 24];
        name[..bytes.len()].copy_from_slice(bytes);
        Ok(Self {
            op: ControlOp::SpawnNode as u16,
            flags: caps.bits(),
            arg_u32: bytes.len() as u32,
            arg0: 0,
            arg1: 0,
            name,
        })
    }

    pub const fn destroy_node(node_id: NodeId) -> Self {
        Self {
            op: ControlOp::DestroyNode as u16,
            flags: 0,
            arg_u32: 0,
            arg0: node_id.0,
            arg1: 0,
            name: [0; 24],
        }
    }

    pub const fn create_port(schema_id: SchemaId, irq_gsi: Option<u32>) -> Self {
        let gsi = match irq_gsi {
            Some(g) => g,
            None => Self::NO_IRQ_GSI,
        };
        Self {
            op: ControlOp::CreatePort as u16,
            flags: 0,
            arg_u32: gsi,
            arg0: schema_id.0,
            arg1: 0,
            name: [0; 24],
        }
    }

    pub const fn bind_port(
        port_id: PortId,
        node_id: NodeId,
        local_slot: u8,
        dir: PortDirection,
    ) -> Self {
        Self {
            op: ControlOp::BindPort as u16,
            flags: dir as u16,
            arg_u32: local_slot as u32,
            arg0: port_id.0,
            arg1: node_id.0,
            name: [0; 24],
        }
    }

    pub const fn set_port_state(port_id: PortId, state: PortState) -> Self {
        Self {
            op: ControlOp::SetPortState as u16,
            flags: 0,
            arg_u32: state as u32,
            arg0: port_id.0,
            arg1: 0,
            name: [0; 24],
        }
    }

    pub const fn rewire_port(
        port_id: PortId,
        new_node_id: NodeId,
        new_local_slot: u8,
        dir: PortDirection,
    ) -> Self {
        Self {
            op: ControlOp::RewirePort as u16,
            flags: dir as u16,
            arg_u32: new_local_slot as u32,
            arg0: port_id.0,
            arg1: new_node_id.0,
            name: [0; 24],
        }
    }

    pub const fn query_node_status(node_id: NodeId) -> Self {
        Self {
            op: ControlOp::QueryNodeStatus as u16,
            flags: 0,
            arg_u32: 0,
            arg0: node_id.0,
            arg1: 0,
            name: [0; 24],
        }
    }

    pub const fn shutdown() -> Self {
        Self {
            op: ControlOp::Shutdown as u16,
            flags: 0,
            arg_u32: 0,
            arg0: 0,
            arg1: 0,
            name: [0; 24],
        }
    }

    pub const fn query_sysinfo(kind: u32) -> Self {
        Self {
            op: ControlOp::QuerySysInfo as u16,
            flags: 0,
            arg_u32: kind,
            arg0: 0,
            arg1: 0,
            name: [0; 24],
        }
    }

    pub const fn read_kernel_log(offset: u32) -> Self {
        Self {
            op: ControlOp::ReadKernelLog as u16,
            flags: 0,
            arg_u32: offset,
            arg0: 0,
            arg1: 0,
            name: [0; 24],
        }
    }

    pub const fn get_entropy() -> Self {
        Self {
            op: ControlOp::GetEntropy as u16,
            flags: 0,
            arg_u32: 0,
            arg0: 0,
            arg1: 0,
            name: [0; 24],
        }
    }

    pub const fn set_node_qos(node_id: NodeId, qos: NodeQos) -> Self {
        Self {
            op: ControlOp::SetNodeQos as u16,
            flags: 0,
            arg_u32: qos as u32,
            arg0: node_id.0,
            arg1: 0,
            name: [0; 24],
        }
    }

    pub const fn set_node_paused(node_id: NodeId, paused: bool) -> Self {
        Self {
            op: ControlOp::SetNodePaused as u16,
            flags: 0,
            arg_u32: if paused { 1 } else { 0 },
            arg0: node_id.0,
            arg1: 0,
            name: [0; 24],
        }
    }

    pub const fn query_node_stats(node_id: NodeId) -> Self {
        Self {
            op: ControlOp::QueryNodeStats as u16,
            flags: 0,
            arg_u32: 0,
            arg0: node_id.0,
            arg1: 0,
            name: [0; 24],
        }
    }

    pub fn name_str(&self) -> Option<&str> {
        let len = (self.arg_u32 as usize).min(24);
        core::str::from_utf8(&self.name[..len]).ok()
    }

    pub fn to_bytes(&self) -> [u8; Self::BYTE_LEN] {
        let mut buf = [0u8; Self::BYTE_LEN];
        buf[0..2].copy_from_slice(&self.op.to_le_bytes());
        buf[2..4].copy_from_slice(&self.flags.to_le_bytes());
        buf[4..8].copy_from_slice(&self.arg_u32.to_le_bytes());
        buf[8..16].copy_from_slice(&self.arg0.to_le_bytes());
        buf[16..24].copy_from_slice(&self.arg1.to_le_bytes());
        buf[24..48].copy_from_slice(&self.name);
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::BYTE_LEN {
            return None;
        }
        let mut u16_b = [0u8; 2];
        let mut u32_b = [0u8; 4];
        let mut u64_b = [0u8; 8];
        let mut name = [0u8; 24];

        u16_b.copy_from_slice(&buf[0..2]);
        let op = u16::from_le_bytes(u16_b);
        u16_b.copy_from_slice(&buf[2..4]);
        let flags = u16::from_le_bytes(u16_b);
        u32_b.copy_from_slice(&buf[4..8]);
        let arg_u32 = u32::from_le_bytes(u32_b);
        u64_b.copy_from_slice(&buf[8..16]);
        let arg0 = u64::from_le_bytes(u64_b);
        u64_b.copy_from_slice(&buf[16..24]);
        let arg1 = u64::from_le_bytes(u64_b);
        name.copy_from_slice(&buf[24..48]);

        Some(Self {
            op,
            flags,
            arg_u32,
            arg0,
            arg1,
            name,
        })
    }

    pub fn to_msg_slot(&self, seq: u32) -> Result<MsgSlot, AbiError> {
        MsgSlot::inline(schema::CONTROL_V1, seq, &self.to_bytes())
    }

    pub fn from_msg_slot(slot: &MsgSlot) -> Option<Self> {
        if slot.schema_id != schema::CONTROL_V1
            || !slot.flags.contains(MsgFlags::INLINE)
            || (slot.len as usize) < Self::BYTE_LEN
        {
            return None;
        }
        Self::from_bytes(&slot.payload[..Self::BYTE_LEN])
    }
}

/// 24-byte inline supervisor control reply (`Hon` -> `Shisho`) over `schema::CONTROL_V1`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ShishoControlReply {
    pub req_seq: u32,
    pub status: i32,
    pub value0: u64,
    pub value1: u64,
}

impl ShishoControlReply {
    pub const BYTE_LEN: usize = 24;

    pub fn to_bytes(&self) -> [u8; Self::BYTE_LEN] {
        let mut buf = [0u8; Self::BYTE_LEN];
        buf[0..4].copy_from_slice(&self.req_seq.to_le_bytes());
        buf[4..8].copy_from_slice(&self.status.to_le_bytes());
        buf[8..16].copy_from_slice(&self.value0.to_le_bytes());
        buf[16..24].copy_from_slice(&self.value1.to_le_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::BYTE_LEN {
            return None;
        }
        let mut u32_b = [0u8; 4];
        let mut u64_b = [0u8; 8];
        u32_b.copy_from_slice(&buf[0..4]);
        let req_seq = u32::from_le_bytes(u32_b);
        u32_b.copy_from_slice(&buf[4..8]);
        let status = i32::from_le_bytes(u32_b);
        u64_b.copy_from_slice(&buf[8..16]);
        let value0 = u64::from_le_bytes(u64_b);
        u64_b.copy_from_slice(&buf[16..24]);
        let value1 = u64::from_le_bytes(u64_b);
        Some(Self {
            req_seq,
            status,
            value0,
            value1,
        })
    }

    pub fn to_msg_slot(&self, seq: u32) -> Result<MsgSlot, AbiError> {
        MsgSlot::inline(schema::CONTROL_V1, seq, &self.to_bytes())
    }

    pub fn from_msg_slot(slot: &MsgSlot) -> Option<Self> {
        if slot.schema_id != schema::CONTROL_V1
            || !slot.flags.contains(MsgFlags::INLINE)
            || (slot.len as usize) < Self::BYTE_LEN
        {
            return None;
        }
        Self::from_bytes(&slot.payload[..Self::BYTE_LEN])
    }
}

/// Per-node 4 KiB control page shared between a Ring 3 node and the Ring 0 kernel.
#[repr(C, align(4096))]
#[derive(Debug)]
pub struct ControlPage {
    pub node_id: NodeId,
    pub notify_mask: AtomicU64,
    pub ready_mask: AtomicU64,
    pub bound_ports: [PortId; MAX_BOUND_PORTS],
    pub port_vaddrs: [u64; MAX_BOUND_PORTS],
    pub port_dirs: [u8; MAX_BOUND_PORTS],
    pub fb: FramebufferMeta,
    pub arena_vaddr: u64,
    pub arena_pages: u32,
    pub boot_flags: u32,
    pub config_vaddr: u64,
    pub config_len: u32,
    pub _config_pad: u32,
    pub dma: DmaRegionMeta,
    pub pci_dev: PciDeviceMeta,
    pub _reserved: [u8; PAGE_SIZE
        - 24
        - MAX_BOUND_PORTS * size_of::<PortId>()
        - MAX_BOUND_PORTS * size_of::<u64>()
        - MAX_BOUND_PORTS
        - size_of::<FramebufferMeta>()
        - 32
        - size_of::<DmaRegionMeta>()
        - size_of::<PciDeviceMeta>()],
}

impl ControlPage {
    /// Flag in `boot_flags` indicating the kernel is running in QEMU self-test oracle mode.
    pub const BOOT_FLAG_SELF_TEST: u32 = 1 << 0;

    /// Creates a zero-initialized [`ControlPage`] for `node_id`.
    pub const fn new(node_id: NodeId) -> Self {
        Self {
            node_id,
            notify_mask: AtomicU64::new(0),
            ready_mask: AtomicU64::new(0),
            bound_ports: [PortId(0); MAX_BOUND_PORTS],
            port_vaddrs: [0u64; MAX_BOUND_PORTS],
            port_dirs: [PortDirection::Unused as u8; MAX_BOUND_PORTS],
            fb: FramebufferMeta::ZEROED,
            arena_vaddr: 0,
            arena_pages: 0,
            boot_flags: 0,
            config_vaddr: 0,
            config_len: 0,
            _config_pad: 0,
            dma: DmaRegionMeta::ZEROED,
            pci_dev: PciDeviceMeta::ZEROED,
            _reserved: [0u8; PAGE_SIZE
                - 24
                - MAX_BOUND_PORTS * size_of::<PortId>()
                - MAX_BOUND_PORTS * size_of::<u64>()
                - MAX_BOUND_PORTS
                - size_of::<FramebufferMeta>()
                - 32
                - size_of::<DmaRegionMeta>()
                - size_of::<PciDeviceMeta>()],
        }
    }
}

const _: () = {
    assert!(size_of::<IrqEventPayload>() == IrqEventPayload::BYTE_LEN);
    assert!(size_of::<KeyEventPayload>() == KeyEventPayload::BYTE_LEN);
    assert!(size_of::<ConsoleTextChunk>() == ConsoleTextChunk::BYTE_LEN);
    assert!(size_of::<PageTransferDesc>() == MAX_INLINE_PAYLOAD);
    assert!(size_of::<MsgSlot>() == CACHE_LINE_SIZE);
    assert!(align_of::<MsgSlot>() == CACHE_LINE_SIZE);
    assert!(size_of::<ConsumerCursor>() == CACHE_LINE_SIZE);
    assert!(size_of::<ProducerCursor>() == CACHE_LINE_SIZE);
    assert!(size_of::<RingMeta>() == CACHE_LINE_SIZE);
    assert!(size_of::<RingHeader>() == 3 * CACHE_LINE_SIZE);
    assert!(size_of::<FramebufferMeta>() == 32);
    assert!(size_of::<DmaRegionMeta>() == 24);
    assert!(size_of::<PciDeviceMeta>() == PciDeviceMeta::BYTE_LEN);
    assert!(size_of::<BlkIoRequest>() == BlkIoRequest::BYTE_LEN);
    assert!(size_of::<BlkIoReply>() == BlkIoReply::BYTE_LEN);
    assert!(size_of::<BlkIoPageMeta>() == 16);
    assert!(size_of::<FsRpcRequest>() == FsRpcRequest::BYTE_LEN);
    assert!(size_of::<FsRpcReply>() == FsRpcReply::BYTE_LEN);
    assert!(size_of::<FsRpcPageMeta>() == 16);
    assert!(size_of::<FsDeltaEvent>() == FsDeltaEvent::BYTE_LEN);
    assert!(size_of::<BannerFrameMeta>() == 16);
    assert!(size_of::<ShishoControlCmd>() == MAX_INLINE_PAYLOAD);
    assert!(size_of::<ShishoControlReply>() == 24);
    assert!(size_of::<ControlPage>() == PAGE_SIZE);
    assert!(align_of::<ControlPage>() == PAGE_SIZE);
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_sizes_and_alignments_match_spec() {
        assert_eq!(size_of::<IrqEventPayload>(), 24);
        assert_eq!(size_of::<KeyEventPayload>(), 16);
        assert_eq!(size_of::<ConsoleTextChunk>(), 48);
        assert_eq!(size_of::<PageTransferDesc>(), 48);
        assert_eq!(size_of::<MsgSlot>(), 64);
        assert_eq!(align_of::<MsgSlot>(), 64);
        assert_eq!(size_of::<RingHeader>(), 192);
        assert_eq!(align_of::<RingHeader>(), 64);
        assert_eq!(size_of::<FramebufferMeta>(), 32);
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
    fn typed_m2_payloads_roundtrip_cleanly() {
        let irq = IrqEventPayload {
            gsi: 1,
            count: 7,
            timestamp_ns: 123_456_789,
            raw_byte: 0x1E,
            has_raw_byte: 1,
            _reserved: [0; 6],
        };
        let irq_slot = irq.to_msg_slot(1).unwrap();
        assert_eq!(IrqEventPayload::from_msg_slot(&irq_slot), Some(irq));

        let key = KeyEventPayload {
            scancode: 0x1E,
            modifiers: KeyModifiers::SHIFT,
            codepoint: 'A' as u32,
            pressed: 1,
            _reserved: [0; 7],
        };
        let key_slot = key.to_msg_slot(2).unwrap();
        assert_eq!(KeyEventPayload::from_msg_slot(&key_slot), Some(key));

        let text = ConsoleTextChunk::from_bytes_slice(b"tsundoku\n", ConsoleTextChunk::FLAG_FLUSH)
            .unwrap();
        let text_slot = text.to_msg_slot(3).unwrap();
        let decoded = ConsoleTextChunk::from_msg_slot(&text_slot).unwrap();
        assert_eq!(decoded.as_str(), Some("tsundoku\n"));
        assert_eq!(decoded.flags, ConsoleTextChunk::FLAG_FLUSH);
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
        assert_ne!(schema::BLK_IO_V1, schema::FS_RPC_V1);
        assert_ne!(schema::FS_RPC_V1, schema::FS_DELTA_V1);
        assert_ne!(schema::PCI_BUS_V1, schema::CONTROL_V1);
        assert_eq!(
            schema::KEY_EVENT_V1,
            SchemaId::from_name("tsundoku.input.key.v1")
        );
    }

    #[test]
    fn m5_storage_and_pci_payloads_roundtrip() {
        let pci = PciDeviceMeta {
            bar0_addr: 0xC000,
            bar0_size: 64,
            vendor_id: 0x1AF4,
            device_id: 0x1001,
            bus: 0,
            dev: 4,
            func: 0,
            bar0_is_io: 1,
            class_code: 0x01,
            subclass: 0x00,
            prog_if: 0x00,
            irq_line: 11,
            _reserved: 0,
        };
        let pci_slot = pci.to_msg_slot(1).unwrap();
        assert_eq!(PciDeviceMeta::from_msg_slot(&pci_slot), Some(pci));

        let blk_req = BlkIoRequest {
            req_id: 7,
            op: BlkIoOp::Read as u16,
            block_count: 16,
            lba: 42,
            flags: 0,
        };
        assert_eq!(
            BlkIoRequest::from_msg_slot(&blk_req.to_msg_slot(2).unwrap()),
            Some(blk_req)
        );

        let blk_rep = BlkIoReply {
            req_id: 7,
            op: BlkIoOp::Identify as u16,
            status: 0,
            value: 4096,
            block_size: 4096,
            _pad: 0,
        };
        assert_eq!(
            BlkIoReply::from_msg_slot(&blk_rep.to_msg_slot(3).unwrap()),
            Some(blk_rep)
        );

        let blk_meta = BlkIoPageMeta {
            req_id: 9,
            op: BlkIoOp::Write as u16,
            status: 0,
            lba: 1024,
        };
        assert_eq!(BlkIoPageMeta::from_bytes(&blk_meta.to_bytes()), blk_meta);

        let fs_req = FsRpcRequest::new_path(
            11,
            FsRpcOp::Open,
            FsRpcRequest::FLAG_CREATE,
            0,
            0,
            "bench256k.bin",
        )
        .unwrap();
        let fs_dec = FsRpcRequest::from_msg_slot(&fs_req.to_msg_slot(4).unwrap()).unwrap();
        assert_eq!(fs_dec, fs_req);
        assert_eq!(fs_dec.path_str(), Some("bench256k.bin"));

        let fs_rep = FsRpcReply {
            req_id: 11,
            status: 0,
            inode_id: 5,
            size: 262_144,
            mode_flags: 1,
            extra: [0; 16],
        };
        assert_eq!(
            FsRpcReply::from_msg_slot(&fs_rep.to_msg_slot(5).unwrap()),
            Some(fs_rep)
        );

        let fs_meta = FsRpcPageMeta {
            req_id: 12,
            op: FsRpcOp::Write as u16,
            status: 0,
            inode_id: 5,
            byte_len: 262_144,
        };
        assert_eq!(FsRpcPageMeta::from_bytes(&fs_meta.to_bytes()), fs_meta);

        let delta = FsDeltaEvent::new(FsDeltaKind::Created, 5, 262_144, "bench256k.bin");
        let delta_dec = FsDeltaEvent::from_msg_slot(&delta.to_msg_slot(6).unwrap()).unwrap();
        assert_eq!(delta_dec, delta);
        assert_eq!(delta_dec.name_str(), Some("bench256k.bin"));
    }
}
