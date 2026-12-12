#![no_std]
#![deny(unsafe_code)]

//! **BunkoFS v1** — 64-bit, 4 KiB-block, extent-based, capability-isolated filesystem.
//!
//! Designed to run identically both inside the Ring 3 `nodes/bunko-fs` server (`#![no_std]`,
//! zero heap allocation) and inside host tooling (`cargo xtask mkfs-bunko`).

use tsundoku_abi::AbiError;

/// On-disk block size in bytes (matches `PAGE_SIZE` = 4096 B for 1:1 MMU Move transfers).
pub const BLOCK_SIZE: usize = 4096;

/// Superblock magic identifier (`"BUNKO001"`).
pub const BUNKO_MAGIC: [u8; 8] = *b"BUNKO001";

/// Current on-disk format version.
pub const BUNKO_VERSION: u32 = 1;

/// Size of a single on-disk 64-bit inode record in bytes (16 inodes per 4 KiB block).
pub const INODE_SIZE: usize = 256;
pub const INODES_PER_BLOCK: usize = BLOCK_SIZE / INODE_SIZE;

/// Maximum direct extents stored inline inside an [`Inode`].
pub const DIRECT_EXTENTS: usize = 12;

/// Maximum extents stored inside a single indirect extent block (`4096 / 16 = 256`).
pub const INDIRECT_EXTENTS: usize = BLOCK_SIZE / 16;

/// Maximum UTF-8 directory entry name length in bytes.
pub const MAX_NAME_LEN: usize = 255;

/// Inode type bitmask & constants in `Inode::mode_flags`.
pub const MODE_TYPE_MASK: u64 = 0xF;
pub const MODE_FILE: u64 = 1;
pub const MODE_DIR: u64 = 2;

/// Root directory inode ID (inode `0` is reserved/free).
pub const ROOT_INODE_ID: u64 = 1;

/// Errors returned by [`BunkoFs`] operations.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BunkoError {
    IoError,
    CorruptSuperblock,
    InvalidPath,
    AccessDenied,
    NotFound,
    AlreadyExists,
    NotADirectory,
    IsADirectory,
    DirectoryNotEmpty,
    NoSpace,
    NameTooLong,
    ReadOnly,
}

impl BunkoError {
    /// Maps a filesystem error into a negative ABI status code for `FsRpcReply`.
    pub const fn to_status(self) -> i32 {
        match self {
            Self::IoError => -101,
            Self::CorruptSuperblock => -102,
            Self::InvalidPath => -(AbiError::InvalidArg as i32),
            Self::AccessDenied | Self::ReadOnly => -(AbiError::PermissionDenied as i32),
            Self::NotFound => -104,
            Self::AlreadyExists => -105,
            Self::NotADirectory => -106,
            Self::IsADirectory => -107,
            Self::DirectoryNotEmpty => -108,
            Self::NoSpace => -(AbiError::OutOfMemory as i32),
            Self::NameTooLong => -(AbiError::InvalidArg as i32),
        }
    }
}

/// Abstract 64-bit 4 KiB-block storage backend implemented by VirtIO-Blk, RAM disk, or host files.
pub trait BlockDevice {
    fn total_blocks(&self) -> u64;
    fn read_block(&mut self, lba: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), BunkoError>;
    fn write_block(&mut self, lba: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), BunkoError>;
    fn flush(&mut self) -> Result<(), BunkoError>;
}

/// Computes standard Castagnoli CRC32C (polynomial `0x82F63B78`).
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c_update(0xFFFF_FFFF, data) ^ 0xFFFF_FFFF
}

/// Streaming Castagnoli CRC32C accumulator (pass initial `0xFFFF_FFFF` and XOR result with `0xFFFF_FFFF`).
pub fn crc32c_update(mut crc: u32, data: &[u8]) -> u32 {
    const POLY: u32 = 0x82F6_3B78;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ POLY;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

/// Capability token binding a client port to a specific subtree root inside `BunkoFS`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SubtreeCap {
    pub root_inode: u64,
    pub readonly: bool,
}

impl SubtreeCap {
    pub const ROOT_RW: Self = Self {
        root_inode: ROOT_INODE_ID,
        readonly: false,
    };
}

/// Contiguous run of 4 KiB blocks belonging to an [`Inode`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Extent {
    pub start_block: u64,
    pub count: u32,
}

impl Extent {
    pub const EMPTY: Self = Self {
        start_block: 0,
        count: 0,
    };

    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn write_to(&self, dst: &mut [u8]) {
        dst[0..8].copy_from_slice(&self.start_block.to_le_bytes());
        dst[8..12].copy_from_slice(&self.count.to_le_bytes());
        dst[12..16].copy_from_slice(&0u32.to_le_bytes());
    }

    fn read_from(src: &[u8]) -> Self {
        let mut b8 = [0u8; 8];
        let mut b4 = [0u8; 4];
        b8.copy_from_slice(&src[0..8]);
        b4.copy_from_slice(&src[8..12]);
        Self {
            start_block: u64::from_le_bytes(b8),
            count: u32::from_le_bytes(b4),
        }
    }
}

/// On-disk BunkoFS v1 Superblock stored at LBA `0` and backup LBA `total_blocks - 1`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Superblock {
    pub magic: [u8; 8],
    pub version: u32,
    pub block_size: u32,
    pub total_blocks: u64,
    pub bitmap_lba: u64,
    pub bitmap_blocks: u64,
    pub inode_table_lba: u64,
    pub inode_table_blocks: u64,
    pub inode_count: u64,
    pub data_start_lba: u64,
    pub root_dir_inode: u64,
    pub generation: u64,
    pub crc32c: u32,
}

impl Superblock {
    const CRC_RANGE_END: usize = 80;

    pub fn serialize(&self, block: &mut [u8; BLOCK_SIZE]) {
        block.fill(0);
        block[0..8].copy_from_slice(&self.magic);
        block[8..12].copy_from_slice(&self.version.to_le_bytes());
        block[12..16].copy_from_slice(&self.block_size.to_le_bytes());
        block[16..24].copy_from_slice(&self.total_blocks.to_le_bytes());
        block[24..32].copy_from_slice(&self.bitmap_lba.to_le_bytes());
        block[32..40].copy_from_slice(&self.bitmap_blocks.to_le_bytes());
        block[40..48].copy_from_slice(&self.inode_table_lba.to_le_bytes());
        block[48..56].copy_from_slice(&self.inode_table_blocks.to_le_bytes());
        block[56..64].copy_from_slice(&self.inode_count.to_le_bytes());
        block[64..72].copy_from_slice(&self.data_start_lba.to_le_bytes());
        block[72..80].copy_from_slice(&self.root_dir_inode.to_le_bytes());
        // Generation goes right after root_dir_inode at 80..88; CRC32C covers 0..88 at 88..92!
        block[80..88].copy_from_slice(&self.generation.to_le_bytes());
        let checksum = crc32c(&block[0..88]);
        block[88..92].copy_from_slice(&checksum.to_le_bytes());
    }

    pub fn deserialize(block: &[u8; BLOCK_SIZE]) -> Result<Self, BunkoError> {
        let _ = Self::CRC_RANGE_END;
        let mut magic = [0u8; 8];
        magic.copy_from_slice(&block[0..8]);
        if magic != BUNKO_MAGIC {
            return Err(BunkoError::CorruptSuperblock);
        }

        let stored_crc = read_u32(block, 88);
        let computed_crc = crc32c(&block[0..88]);
        if stored_crc != computed_crc {
            return Err(BunkoError::CorruptSuperblock);
        }

        let version = read_u32(block, 8);
        let block_size = read_u32(block, 12);
        if version != BUNKO_VERSION || block_size as usize != BLOCK_SIZE {
            return Err(BunkoError::CorruptSuperblock);
        }

        Ok(Self {
            magic,
            version,
            block_size,
            total_blocks: read_u64(block, 16),
            bitmap_lba: read_u64(block, 24),
            bitmap_blocks: read_u64(block, 32),
            inode_table_lba: read_u64(block, 40),
            inode_table_blocks: read_u64(block, 48),
            inode_count: read_u64(block, 56),
            data_start_lba: read_u64(block, 64),
            root_dir_inode: read_u64(block, 72),
            generation: read_u64(block, 80),
            crc32c: stored_crc,
        })
    }
}

/// 256-byte on-disk 64-bit Inode record.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Inode {
    pub id: u64,
    pub size: u64,
    pub mode_flags: u64,
    pub ctime_ns: u64,
    pub mtime_ns: u64,
    pub parent_inode: u64,
    pub direct_extents: [Extent; DIRECT_EXTENTS],
    pub indirect_extent_block: u64,
}

impl Inode {
    pub const ZEROED: Self = Self {
        id: 0,
        size: 0,
        mode_flags: 0,
        ctime_ns: 0,
        mtime_ns: 0,
        parent_inode: 0,
        direct_extents: [Extent::EMPTY; DIRECT_EXTENTS],
        indirect_extent_block: 0,
    };

    pub const fn is_used(&self) -> bool {
        self.id != 0
    }

    pub const fn is_dir(&self) -> bool {
        (self.mode_flags & MODE_TYPE_MASK) == MODE_DIR
    }

    pub const fn is_file(&self) -> bool {
        (self.mode_flags & MODE_TYPE_MASK) == MODE_FILE
    }

    fn write_to(&self, dst: &mut [u8]) {
        dst[0..INODE_SIZE].fill(0);
        dst[0..8].copy_from_slice(&self.id.to_le_bytes());
        dst[8..16].copy_from_slice(&self.size.to_le_bytes());
        dst[16..24].copy_from_slice(&self.mode_flags.to_le_bytes());
        dst[24..32].copy_from_slice(&self.ctime_ns.to_le_bytes());
        dst[32..40].copy_from_slice(&self.mtime_ns.to_le_bytes());
        dst[40..48].copy_from_slice(&self.parent_inode.to_le_bytes());
        for (i, ext) in self.direct_extents.iter().enumerate() {
            let off = 48 + i * 16;
            ext.write_to(&mut dst[off..off + 16]);
        }
        dst[240..248].copy_from_slice(&self.indirect_extent_block.to_le_bytes());
    }

    fn read_from(src: &[u8]) -> Self {
        let mut direct_extents = [Extent::EMPTY; DIRECT_EXTENTS];
        for (i, ext) in direct_extents.iter_mut().enumerate() {
            let off = 48 + i * 16;
            *ext = Extent::read_from(&src[off..off + 16]);
        }
        Self {
            id: read_u64(src, 0),
            size: read_u64(src, 8),
            mode_flags: read_u64(src, 16),
            ctime_ns: read_u64(src, 24),
            mtime_ns: read_u64(src, 32),
            parent_inode: read_u64(src, 40),
            direct_extents,
            indirect_extent_block: read_u64(src, 240),
        }
    }
}

/// Decoded directory entry returned by [`BunkoFs::readdir`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub inode_id: u64,
    pub kind: u8,
    pub name_len: u8,
    pub name: [u8; MAX_NAME_LEN],
}

impl DirEntry {
    pub const ZEROED: Self = Self {
        inode_id: 0,
        kind: 0,
        name_len: 0,
        name: [0; MAX_NAME_LEN],
    };

    pub fn name_str(&self) -> Option<&str> {
        core::str::from_utf8(&self.name[..self.name_len as usize]).ok()
    }
}

/// Metadata returned by [`BunkoFs::stat`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct StatInfo {
    pub inode_id: u64,
    pub size: u64,
    pub mode_flags: u64,
    pub ctime_ns: u64,
    pub mtime_ns: u64,
}

/// Filesystem volume utilization metrics returned by [`BunkoFs::stat_fs`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FsStats {
    pub total_blocks: u64,
    pub used_blocks: u64,
    pub free_blocks: u64,
    pub inode_count: u64,
    pub used_inodes: u64,
    pub generation: u64,
    pub block_size: u32,
}

/// 64-bit BunkoFS v1 mounted filesystem instance.
pub struct BunkoFs<D: BlockDevice> {
    dev: D,
    sb: Superblock,
    scratch: [u8; BLOCK_SIZE],
    scratch2: [u8; BLOCK_SIZE],
}

impl<D: BlockDevice> BunkoFs<D> {
    /// Formats a block device with a fresh BunkoFS v1 volume and mounts it.
    pub fn format(mut dev: D, inode_table_blocks: u64, now_ns: u64) -> Result<Self, BunkoError> {
        let total_blocks = dev.total_blocks();
        if total_blocks < 16 {
            return Err(BunkoError::NoSpace);
        }

        let bitmap_lba = 1u64;
        let bits_per_block = (BLOCK_SIZE as u64) * 8;
        let bitmap_blocks = total_blocks.div_ceil(bits_per_block).max(1);
        let inode_table_lba = bitmap_lba + bitmap_blocks;
        let inode_blocks = inode_table_blocks.max(4);
        let data_start_lba = inode_table_lba + inode_blocks;

        // Reserve at least 4 data blocks + 1 backup superblock at `total_blocks - 1`.
        if data_start_lba + 5 > total_blocks {
            return Err(BunkoError::NoSpace);
        }

        let zero = [0u8; BLOCK_SIZE];
        for lba in bitmap_lba..data_start_lba {
            dev.write_block(lba, &zero)?;
        }

        let mut sb = Superblock {
            magic: BUNKO_MAGIC,
            version: BUNKO_VERSION,
            block_size: BLOCK_SIZE as u32,
            total_blocks,
            bitmap_lba,
            bitmap_blocks,
            inode_table_lba,
            inode_table_blocks: inode_blocks,
            inode_count: inode_blocks * (INODES_PER_BLOCK as u64),
            data_start_lba,
            root_dir_inode: ROOT_INODE_ID,
            generation: 1,
            crc32c: 0,
        };

        let mut sb_block = [0u8; BLOCK_SIZE];
        sb.serialize(&mut sb_block);
        sb.crc32c = read_u32(&sb_block, 88);

        let mut fs = Self {
            dev,
            sb,
            scratch: [0u8; BLOCK_SIZE],
            scratch2: [0u8; BLOCK_SIZE],
        };

        // Mark metadata blocks `[0..data_start_lba)` and backup superblock `total_blocks - 1` used.
        for lba in 0..data_start_lba {
            fs.set_block_bit(lba, true)?;
        }
        fs.set_block_bit(total_blocks - 1, true)?;

        // Initialize root directory inode (`ROOT_INODE_ID = 1`).
        let root_inode = Inode {
            id: ROOT_INODE_ID,
            size: 0,
            mode_flags: MODE_DIR,
            ctime_ns: now_ns,
            mtime_ns: now_ns,
            parent_inode: ROOT_INODE_ID,
            direct_extents: [Extent::EMPTY; DIRECT_EXTENTS],
            indirect_extent_block: 0,
        };
        fs.write_inode(&root_inode)?;
        fs.sync()?;
        Ok(fs)
    }

    /// Mounts an existing BunkoFS v1 volume, falling back to the backup superblock if LBA 0 is corrupt.
    pub fn mount(mut dev: D) -> Result<Self, BunkoError> {
        let total_blocks = dev.total_blocks();
        if total_blocks < 16 {
            return Err(BunkoError::CorruptSuperblock);
        }

        let mut block = [0u8; BLOCK_SIZE];
        let sb = match dev
            .read_block(0, &mut block)
            .and_then(|()| Superblock::deserialize(&block))
        {
            Ok(sb) => sb,
            Err(_) => {
                dev.read_block(total_blocks - 1, &mut block)?;
                Superblock::deserialize(&block)?
            }
        };

        if sb.total_blocks > total_blocks || sb.data_start_lba >= sb.total_blocks {
            return Err(BunkoError::CorruptSuperblock);
        }

        Ok(Self {
            dev,
            sb,
            scratch: [0u8; BLOCK_SIZE],
            scratch2: [0u8; BLOCK_SIZE],
        })
    }

    /// Mounts an existing BunkoFS v1 volume, or formats a fresh volume in-place if the
    /// backing block device is blank / unformatted (e.g. Live ISO RAM disk or brand-new disk).
    /// Returns `(fs, was_formatted)`.
    pub fn mount_or_format(
        mut dev: D,
        inode_table_blocks: u64,
        now_ns: u64,
    ) -> Result<(Self, bool), BunkoError> {
        let total_blocks = dev.total_blocks();
        if total_blocks < 16 {
            return Err(BunkoError::NoSpace);
        }

        let mut block = [0u8; BLOCK_SIZE];
        let existing_sb = dev
            .read_block(0, &mut block)
            .and_then(|()| Superblock::deserialize(&block))
            .or_else(|_| {
                dev.read_block(total_blocks - 1, &mut block)
                    .and_then(|()| Superblock::deserialize(&block))
            });

        if let Ok(sb) = existing_sb
            && sb.total_blocks <= total_blocks
            && sb.data_start_lba < sb.total_blocks
        {
            return Ok((
                Self {
                    dev,
                    sb,
                    scratch: [0u8; BLOCK_SIZE],
                    scratch2: [0u8; BLOCK_SIZE],
                },
                false,
            ));
        }

        let fs = Self::format(dev, inode_table_blocks, now_ns)?;
        Ok((fs, true))
    }

    pub fn superblock(&self) -> &Superblock {
        &self.sb
    }

    /// Scans the allocation bitmap and inode table to report live volume utilization.
    pub fn stat_fs(&mut self) -> Result<FsStats, BunkoError> {
        let mut used_blocks = 0u64;
        let bits_per_block = (BLOCK_SIZE as u64) * 8;
        for bm_blk in 0..self.sb.bitmap_blocks {
            let bm_lba = self.sb.bitmap_lba + bm_blk;
            self.dev.read_block(bm_lba, &mut self.scratch)?;
            let base = bm_blk * bits_per_block;
            let limit = self.sb.total_blocks.saturating_sub(base).min(bits_per_block) as usize;
            let full_bytes = limit / 8;
            for &b in &self.scratch[..full_bytes] {
                used_blocks += u64::from(b.count_ones());
            }
            let rem_bits = limit % 8;
            if rem_bits > 0 {
                let mask = (1u8 << rem_bits) - 1;
                used_blocks += u64::from((self.scratch[full_bytes] & mask).count_ones());
            }
        }

        let mut used_inodes = 0u64;
        for blk in 0..self.sb.inode_table_blocks {
            self.dev
                .read_block(self.sb.inode_table_lba + blk, &mut self.scratch)?;
            for slot in 0..INODES_PER_BLOCK {
                let off = slot * INODE_SIZE;
                if read_u64(&self.scratch, off) != 0 {
                    used_inodes += 1;
                }
            }
        }

        let free_blocks = self.sb.total_blocks.saturating_sub(used_blocks);
        Ok(FsStats {
            total_blocks: self.sb.total_blocks,
            used_blocks,
            free_blocks,
            inode_count: self.sb.inode_count,
            used_inodes,
            generation: self.sb.generation,
            block_size: self.sb.block_size,
        })
    }

    pub fn into_device(self) -> D {
        self.dev
    }

    pub fn device(&self) -> &D {
        &self.dev
    }

    pub fn device_mut(&mut self) -> &mut D {
        &mut self.dev
    }

    /// Atomically bumps superblock generation, updates backup + primary superblocks, and flushes device.
    pub fn sync(&mut self) -> Result<(), BunkoError> {
        self.sb.generation = self.sb.generation.wrapping_add(1);
        let mut sb_block = [0u8; BLOCK_SIZE];
        self.sb.serialize(&mut sb_block);
        self.sb.crc32c = read_u32(&sb_block, 88);

        let backup_lba = self.sb.total_blocks - 1;
        self.dev.write_block(backup_lba, &sb_block)?;
        self.dev.flush()?;
        self.dev.write_block(0, &sb_block)?;
        self.dev.flush()?;
        Ok(())
    }

    /// Resolves a directory path relative to `parent_cap` and returns a confined [`SubtreeCap`].
    pub fn derive_subtree(
        &mut self,
        parent_cap: SubtreeCap,
        path: &str,
        readonly: bool,
    ) -> Result<SubtreeCap, BunkoError> {
        let inode_id = self.resolve_path(parent_cap, path)?;
        let inode = self.read_inode(inode_id)?;
        if !inode.is_dir() {
            return Err(BunkoError::NotADirectory);
        }
        Ok(SubtreeCap {
            root_inode: inode_id,
            readonly: parent_cap.readonly || readonly,
        })
    }

    /// Opens an existing file (or creates it if `create` is true) within `cap`'s subtree.
    pub fn open(
        &mut self,
        cap: SubtreeCap,
        path: &str,
        create: bool,
        truncate: bool,
        now_ns: u64,
    ) -> Result<(u64, bool), BunkoError> {
        if (create || truncate) && cap.readonly {
            return Err(BunkoError::ReadOnly);
        }
        match self.resolve_path(cap, path) {
            Ok(id) => {
                let mut inode = self.read_inode(id)?;
                if inode.is_dir() && truncate {
                    return Err(BunkoError::IsADirectory);
                }
                if truncate {
                    self.free_inode_blocks(&mut inode)?;
                    inode.size = 0;
                    inode.mtime_ns = now_ns;
                    self.write_inode(&inode)?;
                }
                Ok((id, false))
            }
            Err(BunkoError::NotFound) if create => {
                let (parent_id, leaf) = self.resolve_parent(cap, path)?;
                let new_id = self.alloc_inode()?;
                let inode = Inode {
                    id: new_id,
                    size: 0,
                    mode_flags: MODE_FILE,
                    ctime_ns: now_ns,
                    mtime_ns: now_ns,
                    parent_inode: parent_id,
                    direct_extents: [Extent::EMPTY; DIRECT_EXTENTS],
                    indirect_extent_block: 0,
                };
                self.write_inode(&inode)?;
                self.dir_add_entry(parent_id, leaf, new_id, MODE_FILE as u8, now_ns)?;
                Ok((new_id, true))
            }
            Err(e) => Err(e),
        }
    }

    /// Creates a new directory within `cap`'s subtree.
    pub fn mkdir(
        &mut self,
        cap: SubtreeCap,
        path: &str,
        now_ns: u64,
    ) -> Result<u64, BunkoError> {
        if cap.readonly {
            return Err(BunkoError::ReadOnly);
        }
        let (parent_id, leaf) = self.resolve_parent(cap, path)?;
        if self.dir_lookup(parent_id, leaf)?.is_some() {
            return Err(BunkoError::AlreadyExists);
        }
        let new_id = self.alloc_inode()?;
        let inode = Inode {
            id: new_id,
            size: 0,
            mode_flags: MODE_DIR,
            ctime_ns: now_ns,
            mtime_ns: now_ns,
            parent_inode: parent_id,
            direct_extents: [Extent::EMPTY; DIRECT_EXTENTS],
            indirect_extent_block: 0,
        };
        self.write_inode(&inode)?;
        self.dir_add_entry(parent_id, leaf, new_id, MODE_DIR as u8, now_ns)?;
        Ok(new_id)
    }

    /// Returns metadata for a path within `cap`'s subtree.
    pub fn stat(&mut self, cap: SubtreeCap, path: &str) -> Result<StatInfo, BunkoError> {
        let id = self.resolve_path(cap, path)?;
        self.stat_inode(id)
    }

    /// Returns metadata for a specific `inode_id`.
    pub fn stat_inode(&mut self, inode_id: u64) -> Result<StatInfo, BunkoError> {
        let inode = self.read_inode(inode_id)?;
        if !inode.is_used() {
            return Err(BunkoError::NotFound);
        }
        Ok(StatInfo {
            inode_id: inode.id,
            size: inode.size,
            mode_flags: inode.mode_flags,
            ctime_ns: inode.ctime_ns,
            mtime_ns: inode.mtime_ns,
        })
    }

    /// Lists directory entries for `path` within `cap`'s subtree into `out`, returning count written.
    pub fn readdir(
        &mut self,
        cap: SubtreeCap,
        path: &str,
        out: &mut [DirEntry],
    ) -> Result<usize, BunkoError> {
        let id = self.resolve_path(cap, path)?;
        self.readdir_inode(id, out)
    }

    /// Lists directory entries for a specific directory `inode_id` into `out`.
    pub fn readdir_inode(
        &mut self,
        inode_id: u64,
        out: &mut [DirEntry],
    ) -> Result<usize, BunkoError> {
        let inode = self.read_inode(inode_id)?;
        if !inode.is_dir() {
            return Err(BunkoError::NotADirectory);
        }
        self.dir_list(&inode, out)
    }

    /// Removes a file or empty directory within `cap`'s subtree.
    pub fn unlink(&mut self, cap: SubtreeCap, path: &str, now_ns: u64) -> Result<u64, BunkoError> {
        if cap.readonly {
            return Err(BunkoError::ReadOnly);
        }
        let (parent_id, leaf) = self.resolve_parent(cap, path)?;
        let Some(target_id) = self.dir_lookup(parent_id, leaf)? else {
            return Err(BunkoError::NotFound);
        };
        if target_id == cap.root_inode || target_id == ROOT_INODE_ID {
            return Err(BunkoError::AccessDenied);
        }
        let mut target = self.read_inode(target_id)?;
        if target.is_dir() && target.size > 0 {
            return Err(BunkoError::DirectoryNotEmpty);
        }
        self.dir_remove_entry(parent_id, leaf, now_ns)?;
        self.free_inode_blocks(&mut target)?;
        let empty = Inode::ZEROED;
        self.write_inode_at(target_id, &empty)?;
        Ok(target_id)
    }

    /// Renames a file or directory within `cap`'s subtree.
    pub fn rename(
        &mut self,
        cap: SubtreeCap,
        old_path: &str,
        new_path: &str,
        now_ns: u64,
    ) -> Result<u64, BunkoError> {
        if cap.readonly {
            return Err(BunkoError::ReadOnly);
        }
        let (old_parent, old_leaf) = self.resolve_parent(cap, old_path)?;
        let (new_parent, new_leaf) = self.resolve_parent(cap, new_path)?;
        let Some(target_id) = self.dir_lookup(old_parent, old_leaf)? else {
            return Err(BunkoError::NotFound);
        };
        if self.dir_lookup(new_parent, new_leaf)?.is_some() {
            return Err(BunkoError::AlreadyExists);
        }
        let mut target = self.read_inode(target_id)?;
        let kind = (target.mode_flags & MODE_TYPE_MASK) as u8;
        self.dir_add_entry(new_parent, new_leaf, target_id, kind, now_ns)?;
        self.dir_remove_entry(old_parent, old_leaf, now_ns)?;
        target.parent_inode = new_parent;
        target.mtime_ns = now_ns;
        self.write_inode(&target)?;
        Ok(target_id)
    }

    /// Reads up to `dst.len()` bytes from `inode_id` starting at `offset`.
    pub fn read_inode_bytes(
        &mut self,
        inode_id: u64,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, BunkoError> {
        let inode = self.read_inode(inode_id)?;
        if !inode.is_used() {
            return Err(BunkoError::NotFound);
        }
        if inode.is_dir() {
            return Err(BunkoError::IsADirectory);
        }
        self.read_raw_bytes(&inode, offset, dst)
    }

    /// Writes `src` bytes to `inode_id` starting at `offset`, allocating extents as needed.
    pub fn write_inode_bytes(
        &mut self,
        inode_id: u64,
        offset: u64,
        src: &[u8],
        now_ns: u64,
    ) -> Result<usize, BunkoError> {
        let mut inode = self.read_inode(inode_id)?;
        if !inode.is_used() {
            return Err(BunkoError::NotFound);
        }
        if inode.is_dir() {
            return Err(BunkoError::IsADirectory);
        }
        let written = self.write_raw_bytes(&mut inode, offset, src, now_ns)?;
        self.write_inode(&inode)?;
        Ok(written)
    }

    // ---- Internal path resolution with strict capability subtree confinement ----

    fn resolve_path(&mut self, cap: SubtreeCap, path: &str) -> Result<u64, BunkoError> {
        let mut cur_id = cap.root_inode;
        let mut depth: usize = 0;
        let mut ancestors = [0u64; 32];
        ancestors[0] = cap.root_inode;

        for comp in path.split('/') {
            if comp.is_empty() || comp == "." {
                continue;
            }
            if comp == ".." {
                // Hard capability boundary: NEVER escape above `cap.root_inode`!
                if depth == 0 {
                    return Err(BunkoError::AccessDenied);
                }
                depth -= 1;
                cur_id = ancestors[depth];
                continue;
            }
            if comp.len() > MAX_NAME_LEN {
                return Err(BunkoError::NameTooLong);
            }
            let cur_inode = self.read_inode(cur_id)?;
            if !cur_inode.is_dir() {
                return Err(BunkoError::NotADirectory);
            }
            let Some(next_id) = self.dir_lookup(cur_id, comp)? else {
                return Err(BunkoError::NotFound);
            };
            depth += 1;
            if depth >= ancestors.len() {
                return Err(BunkoError::InvalidPath);
            }
            ancestors[depth] = next_id;
            cur_id = next_id;
        }

        Ok(cur_id)
    }

    fn resolve_parent<'a>(
        &mut self,
        cap: SubtreeCap,
        path: &'a str,
    ) -> Result<(u64, &'a str), BunkoError> {
        let trimmed = path.trim_matches('/');
        if trimmed.is_empty() {
            return Err(BunkoError::InvalidPath);
        }
        let (parent_path, leaf) = match trimmed.rfind('/') {
            Some(pos) => (&trimmed[..pos], &trimmed[pos + 1..]),
            None => ("", trimmed),
        };
        if leaf.is_empty() || leaf == "." || leaf == ".." {
            return Err(if leaf == ".." {
                BunkoError::AccessDenied
            } else {
                BunkoError::InvalidPath
            });
        }
        if leaf.len() > MAX_NAME_LEN {
            return Err(BunkoError::NameTooLong);
        }
        let parent_id = self.resolve_path(cap, parent_path)?;
        let parent_inode = self.read_inode(parent_id)?;
        if !parent_inode.is_dir() {
            return Err(BunkoError::NotADirectory);
        }
        Ok((parent_id, leaf))
    }

    // ---- Internal directory helpers (packed `[u64 inode_id][u8 kind][u8 name_len][name]` stream) ----

    fn dir_lookup(&mut self, dir_id: u64, target: &str) -> Result<Option<u64>, BunkoError> {
        let dir = self.read_inode(dir_id)?;
        if !dir.is_dir() {
            return Err(BunkoError::NotADirectory);
        }
        let mut offset = 0u64;
        let mut hdr = [0u8; 10];
        let mut name_buf = [0u8; MAX_NAME_LEN];

        while offset + 10 <= dir.size {
            let n = self.read_raw_bytes(&dir, offset, &mut hdr)?;
            if n < 10 {
                break;
            }
            let entry_id = read_u64(&hdr, 0);
            let name_len = hdr[9] as usize;
            offset += 10;
            if offset + name_len as u64 > dir.size {
                break;
            }
            if name_len == target.len() {
                self.read_raw_bytes(&dir, offset, &mut name_buf[..name_len])?;
                if &name_buf[..name_len] == target.as_bytes() {
                    return Ok(Some(entry_id));
                }
            }
            offset += name_len as u64;
        }
        Ok(None)
    }

    fn dir_list(&mut self, dir: &Inode, out: &mut [DirEntry]) -> Result<usize, BunkoError> {
        let mut count = 0usize;
        let mut offset = 0u64;
        let mut hdr = [0u8; 10];

        while offset + 10 <= dir.size && count < out.len() {
            let n = self.read_raw_bytes(dir, offset, &mut hdr)?;
            if n < 10 {
                break;
            }
            let entry_id = read_u64(&hdr, 0);
            let kind = hdr[8];
            let name_len = hdr[9] as usize;
            offset += 10;
            if offset + name_len as u64 > dir.size {
                break;
            }
            let mut entry = DirEntry::ZEROED;
            entry.inode_id = entry_id;
            entry.kind = kind;
            entry.name_len = name_len as u8;
            self.read_raw_bytes(dir, offset, &mut entry.name[..name_len])?;
            offset += name_len as u64;
            out[count] = entry;
            count += 1;
        }
        Ok(count)
    }

    fn dir_add_entry(
        &mut self,
        dir_id: u64,
        name: &str,
        child_id: u64,
        kind: u8,
        now_ns: u64,
    ) -> Result<(), BunkoError> {
        let name_bytes = name.as_bytes();
        if name_bytes.is_empty() || name_bytes.len() > MAX_NAME_LEN {
            return Err(BunkoError::NameTooLong);
        }
        let mut dir = self.read_inode(dir_id)?;
        let mut rec = [0u8; 10 + MAX_NAME_LEN];
        rec[0..8].copy_from_slice(&child_id.to_le_bytes());
        rec[8] = kind;
        rec[9] = name_bytes.len() as u8;
        rec[10..10 + name_bytes.len()].copy_from_slice(name_bytes);

        let end = dir.size;
        self.write_raw_bytes(&mut dir, end, &rec[..10 + name_bytes.len()], now_ns)?;
        self.write_inode(&dir)?;
        Ok(())
    }

    fn dir_remove_entry(
        &mut self,
        dir_id: u64,
        target: &str,
        now_ns: u64,
    ) -> Result<(), BunkoError> {
        let mut dir = self.read_inode(dir_id)?;
        let mut offset = 0u64;
        let mut hdr = [0u8; 10];
        let mut name_buf = [0u8; MAX_NAME_LEN];

        let mut match_start = None;
        let mut match_end = 0u64;

        while offset + 10 <= dir.size {
            let n = self.read_raw_bytes(&dir, offset, &mut hdr)?;
            if n < 10 {
                break;
            }
            let name_len = hdr[9] as usize;
            let rec_end = offset + 10 + name_len as u64;
            if rec_end > dir.size {
                break;
            }
            if name_len == target.len() {
                self.read_raw_bytes(&dir, offset + 10, &mut name_buf[..name_len])?;
                if &name_buf[..name_len] == target.as_bytes() {
                    match_start = Some(offset);
                    match_end = rec_end;
                    break;
                }
            }
            offset = rec_end;
        }

        let Some(start) = match_start else {
            return Err(BunkoError::NotFound);
        };

        // Compact remaining tail bytes down over the removed record in 256-byte chunks.
        let mut read_pos = match_end;
        let mut write_pos = start;
        let mut chunk = [0u8; 256];
        while read_pos < dir.size {
            let to_copy = ((dir.size - read_pos) as usize).min(chunk.len());
            self.read_raw_bytes(&dir, read_pos, &mut chunk[..to_copy])?;
            self.write_raw_bytes(&mut dir, write_pos, &chunk[..to_copy], now_ns)?;
            read_pos += to_copy as u64;
            write_pos += to_copy as u64;
        }
        dir.size = write_pos;
        dir.mtime_ns = now_ns;
        self.write_inode(&dir)?;
        Ok(())
    }

    // ---- Internal inode, extent, and bitmap management ----

    fn read_inode(&mut self, inode_id: u64) -> Result<Inode, BunkoError> {
        if inode_id == 0 || inode_id >= self.sb.inode_count {
            return Err(BunkoError::NotFound);
        }
        let block_idx = inode_id / (INODES_PER_BLOCK as u64);
        let slot_idx = (inode_id % (INODES_PER_BLOCK as u64)) as usize;
        let lba = self.sb.inode_table_lba + block_idx;
        let mut buf = [0u8; BLOCK_SIZE];
        self.dev.read_block(lba, &mut buf)?;
        let off = slot_idx * INODE_SIZE;
        Ok(Inode::read_from(&buf[off..off + INODE_SIZE]))
    }

    fn write_inode(&mut self, inode: &Inode) -> Result<(), BunkoError> {
        self.write_inode_at(inode.id, inode)
    }

    fn write_inode_at(&mut self, inode_id: u64, inode: &Inode) -> Result<(), BunkoError> {
        if inode_id == 0 || inode_id >= self.sb.inode_count {
            return Err(BunkoError::NotFound);
        }
        let block_idx = inode_id / (INODES_PER_BLOCK as u64);
        let slot_idx = (inode_id % (INODES_PER_BLOCK as u64)) as usize;
        let lba = self.sb.inode_table_lba + block_idx;
        let mut buf = [0u8; BLOCK_SIZE];
        self.dev.read_block(lba, &mut buf)?;
        let off = slot_idx * INODE_SIZE;
        inode.write_to(&mut buf[off..off + INODE_SIZE]);
        self.dev.write_block(lba, &buf)?;
        Ok(())
    }

    fn alloc_inode(&mut self) -> Result<u64, BunkoError> {
        let mut buf = [0u8; BLOCK_SIZE];
        for blk in 0..self.sb.inode_table_blocks {
            self.dev
                .read_block(self.sb.inode_table_lba + blk, &mut buf)?;
            for slot in 0..INODES_PER_BLOCK {
                let id = blk * (INODES_PER_BLOCK as u64) + slot as u64;
                if id <= ROOT_INODE_ID {
                    continue;
                }
                let off = slot * INODE_SIZE;
                if read_u64(&buf, off) == 0 {
                    return Ok(id);
                }
            }
        }
        Err(BunkoError::NoSpace)
    }

    fn set_block_bit(&mut self, lba: u64, used: bool) -> Result<(), BunkoError> {
        if lba >= self.sb.total_blocks {
            return Err(BunkoError::NoSpace);
        }
        let bits_per_block = (BLOCK_SIZE as u64) * 8;
        let bm_blk = lba / bits_per_block;
        let bit_in_blk = (lba % bits_per_block) as usize;
        let byte_idx = bit_in_blk / 8;
        let bit_mask = 1u8 << (bit_in_blk % 8);
        let bm_lba = self.sb.bitmap_lba + bm_blk;

        self.dev.read_block(bm_lba, &mut self.scratch)?;
        if used {
            self.scratch[byte_idx] |= bit_mask;
        } else {
            self.scratch[byte_idx] &= !bit_mask;
        }
        self.dev.write_block(bm_lba, &self.scratch)?;
        Ok(())
    }

    fn alloc_block(&mut self) -> Result<u64, BunkoError> {
        let bits_per_block = (BLOCK_SIZE as u64) * 8;
        let max_data_lba = self.sb.total_blocks - 1; // keep backup superblock reserved
        for bm_blk in 0..self.sb.bitmap_blocks {
            let bm_lba = self.sb.bitmap_lba + bm_blk;
            self.dev.read_block(bm_lba, &mut self.scratch)?;
            for byte_idx in 0..BLOCK_SIZE {
                let b = self.scratch[byte_idx];
                if b == 0xFF {
                    continue;
                }
                for bit in 0..8usize {
                    if (b & (1u8 << bit)) == 0 {
                        let lba = bm_blk * bits_per_block + (byte_idx * 8 + bit) as u64;
                        if lba < self.sb.data_start_lba {
                            continue;
                        }
                        if lba >= max_data_lba {
                            return Err(BunkoError::NoSpace);
                        }
                        self.scratch[byte_idx] |= 1u8 << bit;
                        self.dev.write_block(bm_lba, &self.scratch)?;
                        // Zero newly allocated block on disk.
                        self.scratch2.fill(0);
                        self.dev.write_block(lba, &self.scratch2)?;
                        return Ok(lba);
                    }
                }
            }
        }
        Err(BunkoError::NoSpace)
    }

    fn free_inode_blocks(&mut self, inode: &mut Inode) -> Result<(), BunkoError> {
        for ext in inode.direct_extents.iter_mut() {
            if !ext.is_empty() {
                for i in 0..u64::from(ext.count) {
                    self.set_block_bit(ext.start_block + i, false)?;
                }
                *ext = Extent::EMPTY;
            }
        }
        if inode.indirect_extent_block != 0 {
            let ind_lba = inode.indirect_extent_block;
            let mut ind_buf = [0u8; BLOCK_SIZE];
            self.dev.read_block(ind_lba, &mut ind_buf)?;
            for i in 0..INDIRECT_EXTENTS {
                let ext = Extent::read_from(&ind_buf[i * 16..i * 16 + 16]);
                if !ext.is_empty() {
                    for j in 0..u64::from(ext.count) {
                        self.set_block_bit(ext.start_block + j, false)?;
                    }
                }
            }
            self.set_block_bit(ind_lba, false)?;
            inode.indirect_extent_block = 0;
        }
        Ok(())
    }

    fn map_logical_block(&mut self, inode: &Inode, logical_blk: u64) -> Result<Option<u64>, BunkoError> {
        let mut rem = logical_blk;
        for ext in &inode.direct_extents {
            if ext.is_empty() {
                continue;
            }
            let cnt = u64::from(ext.count);
            if rem < cnt {
                return Ok(Some(ext.start_block + rem));
            }
            rem -= cnt;
        }
        if inode.indirect_extent_block != 0 {
            let mut ind_buf = [0u8; BLOCK_SIZE];
            self.dev.read_block(inode.indirect_extent_block, &mut ind_buf)?;
            for i in 0..INDIRECT_EXTENTS {
                let ext = Extent::read_from(&ind_buf[i * 16..i * 16 + 16]);
                if ext.is_empty() {
                    continue;
                }
                let cnt = u64::from(ext.count);
                if rem < cnt {
                    return Ok(Some(ext.start_block + rem));
                }
                rem -= cnt;
            }
        }
        Ok(None)
    }

    fn allocated_blocks(&mut self, inode: &Inode) -> Result<u64, BunkoError> {
        let mut total = 0u64;
        for ext in &inode.direct_extents {
            total += u64::from(ext.count);
        }
        if inode.indirect_extent_block != 0 {
            let mut ind_buf = [0u8; BLOCK_SIZE];
            self.dev.read_block(inode.indirect_extent_block, &mut ind_buf)?;
            for i in 0..INDIRECT_EXTENTS {
                let ext = Extent::read_from(&ind_buf[i * 16..i * 16 + 16]);
                total += u64::from(ext.count);
            }
        }
        Ok(total)
    }

    fn append_block(&mut self, inode: &mut Inode) -> Result<u64, BunkoError> {
        let new_lba = self.alloc_block()?;

        // Try coalescing with the last non-empty direct extent, or placing in an empty direct slot.
        let mut last_direct = None;
        for (i, ext) in inode.direct_extents.iter().enumerate() {
            if !ext.is_empty() {
                last_direct = Some(i);
            }
        }
        if inode.indirect_extent_block == 0 {
            if let Some(idx) = last_direct {
                let ext = &mut inode.direct_extents[idx];
                if ext.start_block + u64::from(ext.count) == new_lba && ext.count < u32::MAX {
                    ext.count += 1;
                    return Ok(new_lba);
                }
                if idx + 1 < DIRECT_EXTENTS {
                    inode.direct_extents[idx + 1] = Extent {
                        start_block: new_lba,
                        count: 1,
                    };
                    return Ok(new_lba);
                }
            } else {
                inode.direct_extents[0] = Extent {
                    start_block: new_lba,
                    count: 1,
                };
                return Ok(new_lba);
            }
        }

        // Spill into indirect extent block.
        if inode.indirect_extent_block == 0 {
            inode.indirect_extent_block = self.alloc_block()?;
        }
        let mut ind_buf = [0u8; BLOCK_SIZE];
        self.dev
            .read_block(inode.indirect_extent_block, &mut ind_buf)?;

        let mut last_ind = None;
        for i in 0..INDIRECT_EXTENTS {
            let ext = Extent::read_from(&ind_buf[i * 16..i * 16 + 16]);
            if !ext.is_empty() {
                last_ind = Some((i, ext));
            }
        }

        if let Some((idx, mut ext)) = last_ind {
            if ext.start_block + u64::from(ext.count) == new_lba && ext.count < u32::MAX {
                ext.count += 1;
                ext.write_to(&mut ind_buf[idx * 16..idx * 16 + 16]);
                self.dev
                    .write_block(inode.indirect_extent_block, &ind_buf)?;
                return Ok(new_lba);
            }
            if idx + 1 >= INDIRECT_EXTENTS {
                return Err(BunkoError::NoSpace);
            }
            let next_ext = Extent {
                start_block: new_lba,
                count: 1,
            };
            next_ext.write_to(&mut ind_buf[(idx + 1) * 16..(idx + 1) * 16 + 16]);
        } else {
            let first = Extent {
                start_block: new_lba,
                count: 1,
            };
            first.write_to(&mut ind_buf[0..16]);
        }
        self.dev
            .write_block(inode.indirect_extent_block, &ind_buf)?;
        Ok(new_lba)
    }

    fn read_raw_bytes(
        &mut self,
        inode: &Inode,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, BunkoError> {
        if offset >= inode.size || dst.is_empty() {
            return Ok(0);
        }
        let avail = (inode.size - offset) as usize;
        let to_read = dst.len().min(avail);
        let mut done = 0usize;
        let mut blk_buf = [0u8; BLOCK_SIZE];

        while done < to_read {
            let cur_off = offset + done as u64;
            let lblk = cur_off / (BLOCK_SIZE as u64);
            let in_blk = (cur_off % (BLOCK_SIZE as u64)) as usize;
            let chunk = (BLOCK_SIZE - in_blk).min(to_read - done);

            if let Some(p_lba) = self.map_logical_block(inode, lblk)? {
                self.dev.read_block(p_lba, &mut blk_buf)?;
                dst[done..done + chunk].copy_from_slice(&blk_buf[in_blk..in_blk + chunk]);
            } else {
                dst[done..done + chunk].fill(0);
            }
            done += chunk;
        }
        Ok(done)
    }

    fn write_raw_bytes(
        &mut self,
        inode: &mut Inode,
        offset: u64,
        src: &[u8],
        now_ns: u64,
    ) -> Result<usize, BunkoError> {
        if src.is_empty() {
            return Ok(0);
        }
        let end_off = offset.checked_add(src.len() as u64).ok_or(BunkoError::NoSpace)?;
        let needed_blocks = end_off.div_ceil(BLOCK_SIZE as u64);
        let mut have_blocks = self.allocated_blocks(inode)?;
        while have_blocks < needed_blocks {
            self.append_block(inode)?;
            have_blocks += 1;
        }

        let mut done = 0usize;
        let mut blk_buf = [0u8; BLOCK_SIZE];

        while done < src.len() {
            let cur_off = offset + done as u64;
            let lblk = cur_off / (BLOCK_SIZE as u64);
            let in_blk = (cur_off % (BLOCK_SIZE as u64)) as usize;
            let chunk = (BLOCK_SIZE - in_blk).min(src.len() - done);

            let p_lba = self
                .map_logical_block(inode, lblk)?
                .ok_or(BunkoError::IoError)?;
            if in_blk != 0 || chunk != BLOCK_SIZE {
                self.dev.read_block(p_lba, &mut blk_buf)?;
            }
            blk_buf[in_blk..in_blk + chunk].copy_from_slice(&src[done..done + chunk]);
            self.dev.write_block(p_lba, &blk_buf)?;
            done += chunk;
        }

        if end_off > inode.size {
            inode.size = end_off;
        }
        inode.mtime_ns = now_ns;
        Ok(done)
    }
}

#[inline]
fn read_u32(buf: &[u8], off: usize) -> u32 {
    let mut b = [0u8; 4];
    b.copy_from_slice(&buf[off..off + 4]);
    u32::from_le_bytes(b)
}

#[inline]
fn read_u64(buf: &[u8], off: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[off..off + 8]);
    u64::from_le_bytes(b)
}

#[cfg(test)]
mod tests {
    extern crate alloc;

    use alloc::vec;
    use alloc::vec::Vec;

    use super::*;

    struct MemBlockDev {
        blocks: Vec<[u8; BLOCK_SIZE]>,
        flushes: usize,
    }

    impl MemBlockDev {
        fn new(count: usize) -> Self {
            Self {
                blocks: vec![[0u8; BLOCK_SIZE]; count],
                flushes: 0,
            }
        }
    }

    impl BlockDevice for MemBlockDev {
        fn total_blocks(&self) -> u64 {
            self.blocks.len() as u64
        }

        fn read_block(&mut self, lba: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), BunkoError> {
            let idx = lba as usize;
            if idx >= self.blocks.len() {
                return Err(BunkoError::IoError);
            }
            buf.copy_from_slice(&self.blocks[idx]);
            Ok(())
        }

        fn write_block(&mut self, lba: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), BunkoError> {
            let idx = lba as usize;
            if idx >= self.blocks.len() {
                return Err(BunkoError::IoError);
            }
            self.blocks[idx].copy_from_slice(buf);
            Ok(())
        }

        fn flush(&mut self) -> Result<(), BunkoError> {
            self.flushes += 1;
            Ok(())
        }
    }

    #[test]
    fn format_mount_256k_persistence_and_backup_superblock() {
        let dev = MemBlockDev::new(256); // 1 MiB
        let mut fs = BunkoFs::format(dev, 8, 1000).expect("format");
        fs.mkdir(SubtreeCap::ROOT_RW, "/home", 1001).unwrap();
        fs.mkdir(SubtreeCap::ROOT_RW, "/home/user", 1002).unwrap();

        let (id, created) = fs
            .open(SubtreeCap::ROOT_RW, "/home/user/bench256k.bin", true, true, 1003)
            .unwrap();
        assert!(created);

        let mut payload = vec![0u8; 256 * 1024];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = ((i * 37 + (i >> 8) * 13) & 0xFF) as u8;
        }
        let expected_crc = crc32c(&payload);

        let written = fs.write_inode_bytes(id, 0, &payload, 1004).unwrap();
        assert_eq!(written, payload.len());
        fs.sync().unwrap();

        // Corrupt primary superblock (LBA 0) to verify backup superblock recovery!
        let mut dev = fs.into_device();
        dev.blocks[0][0] ^= 0xFF;

        let mut remounted = BunkoFs::mount(dev).expect("mount via backup superblock");
        let st = remounted
            .stat(SubtreeCap::ROOT_RW, "/home/user/bench256k.bin")
            .unwrap();
        assert_eq!(st.size, 256 * 1024);

        let mut read_back = vec![0u8; 256 * 1024];
        let n = remounted
            .read_inode_bytes(st.inode_id, 0, &mut read_back)
            .unwrap();
        assert_eq!(n, 256 * 1024);
        assert_eq!(crc32c(&read_back), expected_crc);
    }

    #[test]
    fn subtree_capability_blocks_dotdot_escape_and_supports_dir_ops() {
        let dev = MemBlockDev::new(128);
        let mut fs = BunkoFs::format(dev, 8, 10).unwrap();
        fs.mkdir(SubtreeCap::ROOT_RW, "/secret", 11).unwrap();
        let (sec_id, _) = fs
            .open(SubtreeCap::ROOT_RW, "/secret/vault.txt", true, true, 12)
            .unwrap();
        fs.write_inode_bytes(sec_id, 0, b"TOP_SECRET", 13).unwrap();

        fs.mkdir(SubtreeCap::ROOT_RW, "/home", 14).unwrap();
        fs.mkdir(SubtreeCap::ROOT_RW, "/home/user", 15).unwrap();
        let (w_id, _) = fs
            .open(SubtreeCap::ROOT_RW, "/home/user/welcome.txt", true, true, 16)
            .unwrap();
        fs.write_inode_bytes(w_id, 0, b"hello tsundoku", 17).unwrap();

        let user_cap = fs
            .derive_subtree(SubtreeCap::ROOT_RW, "/home/user", false)
            .unwrap();

        // Attempt to escape subtree root via `../../secret/vault.txt` MUST fail with AccessDenied.
        assert_eq!(
            fs.open(user_cap, "../../secret/vault.txt", false, false, 18),
            Err(BunkoError::AccessDenied)
        );
        assert_eq!(
            fs.stat(user_cap, "../.."),
            Err(BunkoError::AccessDenied)
        );

        // Normal operations inside the subtree succeed (`rename`, `readdir`, `unlink`).
        fs.rename(user_cap, "welcome.txt", "readme.txt", 19).unwrap();
        let mut entries = [DirEntry::ZEROED; 8];
        let count = fs.readdir(user_cap, "/", &mut entries).unwrap();
        assert_eq!(count, 1);
        assert_eq!(entries[0].name_str(), Some("readme.txt"));

        fs.unlink(user_cap, "readme.txt", 20).unwrap();
        assert_eq!(
            fs.stat(user_cap, "readme.txt"),
            Err(BunkoError::NotFound)
        );

        // Read-only subtree rejects writes/mkdir.
        let ro_cap = fs
            .derive_subtree(SubtreeCap::ROOT_RW, "/home/user", true)
            .unwrap();
        assert_eq!(
            fs.mkdir(ro_cap, "blocked", 21),
            Err(BunkoError::ReadOnly)
        );
    }

    #[test]
    fn mount_or_format_formats_blank_disk_and_remounts_existing_volume() {
        let dev = MemBlockDev::new(256);
        let (mut fs, formatted) = BunkoFs::mount_or_format(dev, 8, 100).unwrap();
        assert!(formatted);
        fs.mkdir(SubtreeCap::ROOT_RW, "/home", 101).unwrap();
        let (id, _) = fs
            .open(SubtreeCap::ROOT_RW, "/home/live.txt", true, true, 102)
            .unwrap();
        fs.write_inode_bytes(id, 0, b"LIVE_OK", 103).unwrap();
        fs.sync().unwrap();

        let dev = fs.into_device();
        let (mut fs2, formatted2) = BunkoFs::mount_or_format(dev, 8, 200).unwrap();
        assert!(!formatted2);
        let st = fs2.stat(SubtreeCap::ROOT_RW, "/home/live.txt").unwrap();
        let mut buf = [0u8; 16];
        let n = fs2.read_inode_bytes(st.inode_id, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"LIVE_OK");
    }
}
