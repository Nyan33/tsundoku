#![no_std]
#![no_main]

//! Ring 3 64-bit **BunkoFS v1** filesystem server node (`bunko-fs`).
//!
//! Port layout:
//! - Slot 0 (out): `schema::BLK_IO_V1` requests to block driver (`blk-virtio` / `blk-ram`)
//! - Slot 1 (in):  `schema::BLK_IO_V1` replies from block driver
//! - Slot 2 (in):  `schema::FS_RPC_V1` requests from client (inline RPC or Zero-Copy `PAGE_TRANSFER`)
//! - Slot 3 (out): `schema::FS_RPC_V1` replies to client (inline `FsRpcReply` or Zero-Copy `PAGE_TRANSFER`)
//! - Slot 4 (out): optional `schema::FS_DELTA_V1` filesystem change stream (`Created`/`Modified`/`Deleted`/`Renamed`)

use core::mem::MaybeUninit;
use core::panic::PanicInfo;

use tsundoku_bunkofs::{BLOCK_SIZE, BlockDevice, BunkoError, BunkoFs, DirEntry, SubtreeCap};
use tsundoku_node::{
    AbiError, BlkIoOp, BlkIoPageMeta, BlkIoReply, BlkIoRequest, ControlPage, ControlPageClient,
    FsDeltaEvent, FsDeltaKind, FsRpcOp, FsRpcPageMeta, FsRpcReply, FsRpcRequest, MsgFlags, MsgSlot,
    NodeLoop, OwnedPagePool, OwnedPageSpan, PAGE_SIZE, PagePerms, RingReader, RingWriter,
    SyncFlags, WaitMask, schema, send_pages, sys_debug_log,
};

struct PortBlockDev {
    client: ControlPageClient,
    blk_out: RingWriter,
    blk_in: RingReader,
    io_page: Option<OwnedPageSpan>,
    total_blocks: u64,
    next_req_id: u32,
}

impl PortBlockDev {
    fn new(
        client: ControlPageClient,
        blk_out: RingWriter,
        blk_in: RingReader,
        io_page: OwnedPageSpan,
    ) -> Result<Self, BunkoError> {
        let mut dev = Self {
            client,
            blk_out,
            blk_in,
            io_page: Some(io_page),
            total_blocks: 0,
            next_req_id: 1,
        };
        dev.total_blocks = dev.identify()?;
        Ok(dev)
    }

    fn alloc_req_id(&mut self) -> u32 {
        let id = self.next_req_id;
        self.next_req_id = self.next_req_id.wrapping_add(1).max(1);
        id
    }

    fn wait_blk_slot(&mut self) -> MsgSlot {
        let wait_mask = WaitMask::bit(1).unwrap();
        loop {
            if let Ok(slot) = self.blk_in.try_pop() {
                return slot;
            }
            let _ = self
                .client
                .sync(wait_mask, SyncFlags::WAIT_ANY, 20_000_000);
        }
    }

    fn push_blk_inline(&mut self, slot: MsgSlot) -> Result<(), BunkoError> {
        loop {
            match self.blk_out.try_push(slot) {
                Ok(()) => {
                    self.client.mark_notify(0);
                    let _ = self.client.flush_notifications();
                    return Ok(());
                }
                Err(AbiError::BufferFull | AbiError::PortPaused) => {
                    let _ = self.client.sync(WaitMask::EMPTY, SyncFlags::empty(), 2_000_000);
                }
                Err(_) => return Err(BunkoError::IoError),
            }
        }
    }

    fn identify(&mut self) -> Result<u64, BunkoError> {
        let req_id = self.alloc_req_id();
        let req = BlkIoRequest {
            req_id,
            op: BlkIoOp::Identify as u16,
            block_count: 0,
            lba: 0,
            flags: 0,
        };
        let seq = self.blk_out.next_seq();
        let slot = req.to_msg_slot(seq).map_err(|_| BunkoError::IoError)?;
        self.push_blk_inline(slot)?;

        let rslot = self.wait_blk_slot();
        let rep = BlkIoReply::from_msg_slot(&rslot).ok_or(BunkoError::IoError)?;
        if rep.status != 0 || rep.value == 0 {
            return Err(BunkoError::IoError);
        }
        Ok(rep.value)
    }
}

impl BlockDevice for PortBlockDev {
    fn total_blocks(&self) -> u64 {
        self.total_blocks
    }

    fn read_block(&mut self, lba: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), BunkoError> {
        let span = self.io_page.take().ok_or(BunkoError::IoError)?;
        let req_id = self.alloc_req_id();
        let meta = BlkIoPageMeta {
            req_id,
            op: BlkIoOp::Read as u16,
            status: 0,
            lba,
        };

        send_pages(
            &self.client,
            &mut self.blk_out,
            0,
            schema::BLK_IO_V1,
            span,
            0,
            PagePerms::READ | PagePerms::WRITE,
            &meta.to_bytes(),
        )
        .map_err(|_| BunkoError::IoError)?;

        let rslot = self.wait_blk_slot();
        let desc = rslot.as_page_transfer().ok_or(BunkoError::IoError)?;
        let rmeta = BlkIoPageMeta::from_bytes(&desc.inline_meta);
        let returned = OwnedPageSpan {
            vaddr: desc.dst_hint_vaddr,
            page_count: desc.page_count,
        };
        if rmeta.status == 0 && returned.vaddr != 0 {
            let src = unsafe { returned.as_slice() };
            buf.copy_from_slice(&src[..BLOCK_SIZE]);
        }
        self.io_page = Some(returned);
        if rmeta.status != 0 {
            return Err(BunkoError::IoError);
        }
        Ok(())
    }

    fn write_block(&mut self, lba: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), BunkoError> {
        let mut span = self.io_page.take().ok_or(BunkoError::IoError)?;
        unsafe {
            let dst = span.as_mut_slice();
            dst[..BLOCK_SIZE].copy_from_slice(buf);
        }

        let req_id = self.alloc_req_id();
        let meta = BlkIoPageMeta {
            req_id,
            op: BlkIoOp::Write as u16,
            status: 0,
            lba,
        };

        send_pages(
            &self.client,
            &mut self.blk_out,
            0,
            schema::BLK_IO_V1,
            span,
            0,
            PagePerms::READ | PagePerms::WRITE,
            &meta.to_bytes(),
        )
        .map_err(|_| BunkoError::IoError)?;

        let rslot = self.wait_blk_slot();
        let desc = rslot.as_page_transfer().ok_or(BunkoError::IoError)?;
        let rmeta = BlkIoPageMeta::from_bytes(&desc.inline_meta);
        self.io_page = Some(OwnedPageSpan {
            vaddr: desc.dst_hint_vaddr,
            page_count: desc.page_count,
        });
        if rmeta.status != 0 {
            return Err(BunkoError::IoError);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BunkoError> {
        let req_id = self.alloc_req_id();
        let req = BlkIoRequest {
            req_id,
            op: BlkIoOp::Flush as u16,
            block_count: 0,
            lba: 0,
            flags: 0,
        };
        let seq = self.blk_out.next_seq();
        let slot = req.to_msg_slot(seq).map_err(|_| BunkoError::IoError)?;
        self.push_blk_inline(slot)?;

        let rslot = self.wait_blk_slot();
        let rep = BlkIoReply::from_msg_slot(&rslot).ok_or(BunkoError::IoError)?;
        if rep.status != 0 {
            return Err(BunkoError::IoError);
        }
        Ok(())
    }
}

const CACHE_SLOTS: usize = 32; // 128 KiB write-through LRU block cache inside Ring 3 bunko-fs

struct CacheEntry {
    lba: u64,
    last_use: u64,
    valid: bool,
    data: [u8; BLOCK_SIZE],
}

impl CacheEntry {
    const EMPTY: Self = Self {
        lba: 0,
        last_use: 0,
        valid: false,
        data: [0u8; BLOCK_SIZE],
    };
}

static mut BLOCK_CACHE: [CacheEntry; CACHE_SLOTS] = [CacheEntry::EMPTY; CACHE_SLOTS];

struct CachedBlockDev {
    inner: PortBlockDev,
    clock: u64,
}

impl CachedBlockDev {
    fn new(inner: PortBlockDev) -> Self {
        Self { inner, clock: 0 }
    }

    fn slots_mut() -> &'static mut [CacheEntry; CACHE_SLOTS] {
        // SAFETY: `bunko-fs` is a single-threaded Ring 3 node and only one `CachedBlockDev` exists.
        unsafe { &mut *core::ptr::addr_of_mut!(BLOCK_CACHE) }
    }

    fn insert(&mut self, lba: u64, buf: &[u8; BLOCK_SIZE]) {
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        let slots = Self::slots_mut();
        let mut victim = 0usize;
        let mut oldest = u64::MAX;
        for (i, slot) in slots.iter_mut().enumerate() {
            if slot.valid && slot.lba == lba {
                slot.last_use = tick;
                slot.data.copy_from_slice(buf);
                return;
            }
            if !slot.valid {
                victim = i;
                break;
            }
            if slot.last_use < oldest {
                oldest = slot.last_use;
                victim = i;
            }
        }
        let target = &mut slots[victim];
        target.lba = lba;
        target.last_use = tick;
        target.valid = true;
        target.data.copy_from_slice(buf);
    }
}

impl BlockDevice for CachedBlockDev {
    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }

    fn read_block(&mut self, lba: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), BunkoError> {
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        for slot in Self::slots_mut().iter_mut() {
            if slot.valid && slot.lba == lba {
                slot.last_use = tick;
                buf.copy_from_slice(&slot.data);
                return Ok(());
            }
        }
        self.inner.read_block(lba, buf)?;
        self.insert(lba, buf);
        Ok(())
    }

    fn write_block(&mut self, lba: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), BunkoError> {
        self.inner.write_block(lba, buf)?;
        self.insert(lba, buf);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BunkoError> {
        self.inner.flush()
    }
}

static mut FS_STORAGE: MaybeUninit<BunkoFs<CachedBlockDev>> = MaybeUninit::uninit();

fn push_slot_blocking(
    client: &ControlPageClient,
    out: &mut RingWriter,
    out_slot: u8,
    slot: MsgSlot,
) {
    loop {
        match out.try_push(slot) {
            Ok(()) => {
                client.mark_notify(out_slot);
                let _ = client.flush_notifications();
                return;
            }
            Err(AbiError::BufferFull | AbiError::PortPaused) => {
                let _ = client.sync(WaitMask::EMPTY, SyncFlags::empty(), 2_000_000);
            }
            Err(_) => return,
        }
    }
}

fn emit_delta(
    client: &ControlPageClient,
    delta_out: &mut Option<RingWriter>,
    kind: FsDeltaKind,
    inode_id: u64,
    size: u64,
    name: &str,
) {
    if delta_out.is_none() {
        *delta_out = client.open_writer(4);
    }
    if let Some(writer) = delta_out.as_mut() {
        let ev = FsDeltaEvent::new(kind, inode_id, size, name);
        let seq = writer.next_seq();
        if let Ok(slot) = ev.to_msg_slot(seq) {
            push_slot_blocking(client, writer, 4, slot);
        }
    }
}

fn reply_ok(req_id: u32, inode_id: u64, size: u64, mode_flags: u64) -> FsRpcReply {
    FsRpcReply {
        req_id,
        status: 0,
        inode_id,
        size,
        mode_flags,
        extra: [0; 16],
    }
}

fn reply_err(req_id: u32, err: BunkoError) -> FsRpcReply {
    FsRpcReply {
        req_id,
        status: err.to_status(),
        inode_id: 0,
        size: 0,
        mode_flags: 0,
        extra: [0; 16],
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(cp_ptr: *const ControlPage) -> ! {
    let client = unsafe { ControlPageClient::from_raw(cp_ptr) }.expect("valid ControlPage");
    let blk_out = client.wait_open_writer(0);
    let blk_in = client.wait_open_reader(1);
    let mut rpc_in = client.wait_open_reader(2);
    let mut rpc_out = client.wait_open_writer(3);
    let mut delta_out = client.open_writer(4);

    let mut pool = OwnedPagePool::from_control_page(&client).expect("bunko-fs owned page arena");
    let io_page = pool.take_span(1).expect("1-page block I/O buffer");

    let dev_client = unsafe { ControlPageClient::from_raw(cp_ptr) }.expect("valid ControlPage");
    let raw_dev =
        PortBlockDev::new(dev_client, blk_out, blk_in, io_page).expect("block driver identify");
    let dev = CachedBlockDev::new(raw_dev);
    let (fs_instance, was_formatted) =
        BunkoFs::mount_or_format(dev, 16, 1).expect("mount or format BunkoFS v1 volume");

    // Store BunkoFs in static memory to keep Ring 3 stack usage tiny in debug builds.
    let fs: &mut BunkoFs<CachedBlockDev> = unsafe {
        let ptr = &raw mut FS_STORAGE;
        (*ptr).write(fs_instance);
        (*ptr).assume_init_mut()
    };

    if was_formatted {
        seed_live_volume(fs);
        sys_debug_log("M5_BUNKOFS_LIVE_FORMATTED");
    }
    sys_debug_log("M5_BUNKOFS_MOUNTED");

    // Active capability subtree for slot 2/3 client (can be narrowed via `MountSubtree`).
    let mut active_cap = SubtreeCap::ROOT_RW;
    let mut last_opened_name = [0u8; 28];
    let mut last_opened_len: usize = 0;
    let mut tick_ns: u64 = 1_000;

    let wait_mask = WaitMask::bit(2).unwrap();
    let node_loop = NodeLoop::new(64);

    loop {
        while let Ok(slot) = rpc_in.try_pop() {
            if slot.schema_id != schema::FS_RPC_V1 {
                continue;
            }
            tick_ns = tick_ns.wrapping_add(1);

            if slot.flags.contains(MsgFlags::PAGE_TRANSFER) {
                let Some(desc) = slot.as_page_transfer() else {
                    continue;
                };
                let meta = FsRpcPageMeta::from_bytes(&desc.inline_meta);
                let mut span = OwnedPageSpan {
                    vaddr: desc.dst_hint_vaddr,
                    page_count: desc.page_count,
                };
                let max_bytes = (span.page_count as usize) * PAGE_SIZE;
                let req_bytes = (meta.byte_len as usize).min(max_bytes);

                let (status, out_inode, out_len) = match FsRpcOp::from_u16(meta.op) {
                    Some(FsRpcOp::Write) => {
                        if active_cap.readonly {
                            (BunkoError::ReadOnly.to_status() as i16, meta.inode_id, 0u32)
                        } else {
                            let offset = if meta.status == FsRpcPageMeta::REQ_FLAG_APPEND {
                                fs.stat_inode(u64::from(meta.inode_id))
                                    .map_or(0, |s| s.size)
                            } else {
                                0
                            };
                            let data = unsafe { &span.as_slice()[..req_bytes] };
                            match fs.write_inode_bytes(
                                u64::from(meta.inode_id),
                                offset,
                                data,
                                tick_ns,
                            ) {
                                Ok(written) => {
                                    let name = core::str::from_utf8(
                                        &last_opened_name[..last_opened_len],
                                    )
                                    .unwrap_or("file");
                                    emit_delta(
                                        &client,
                                        &mut delta_out,
                                        FsDeltaKind::Modified,
                                        u64::from(meta.inode_id),
                                        offset + written as u64,
                                        name,
                                    );
                                    (0i16, meta.inode_id, written as u32)
                                }
                                Err(e) => (e.to_status() as i16, meta.inode_id, 0u32),
                            }
                        }
                    }
                    Some(FsRpcOp::Read) => {
                        let dst = unsafe { &mut span.as_mut_slice()[..req_bytes] };
                        match fs.read_inode_bytes(u64::from(meta.inode_id), 0, dst) {
                            Ok(nread) => (0i16, meta.inode_id, nread as u32),
                            Err(e) => (e.to_status() as i16, meta.inode_id, 0u32),
                        }
                    }
                    Some(FsRpcOp::Open) => {
                        let flags = meta.status as u8;
                        let create = (flags & FsRpcRequest::FLAG_CREATE) != 0;
                        let truncate = (flags & FsRpcRequest::FLAG_TRUNCATE) != 0;
                        let path = core::str::from_utf8(unsafe { &span.as_slice()[..req_bytes] })
                            .unwrap_or("");
                        match fs.open(active_cap, path, create, truncate, tick_ns) {
                            Ok((id, was_created)) => {
                                let pbytes = path.as_bytes();
                                let take = pbytes.len().min(last_opened_name.len());
                                last_opened_name[..take].copy_from_slice(&pbytes[..take]);
                                last_opened_len = take;
                                if was_created {
                                    emit_delta(
                                        &client,
                                        &mut delta_out,
                                        FsDeltaKind::Created,
                                        id,
                                        0,
                                        path,
                                    );
                                }
                                let size = fs.stat_inode(id).map_or(0, |s| s.size);
                                (0i16, id as u32, size as u32)
                            }
                            Err(e) => (e.to_status() as i16, 0, 0),
                        }
                    }
                    Some(FsRpcOp::Stat) => {
                        let path = core::str::from_utf8(unsafe { &span.as_slice()[..req_bytes] })
                            .unwrap_or("");
                        match fs.stat(active_cap, path) {
                            Ok(st) => {
                                unsafe {
                                    span.as_mut_slice()[0..8]
                                        .copy_from_slice(&st.mode_flags.to_le_bytes());
                                }
                                (0i16, st.inode_id as u32, st.size as u32)
                            }
                            Err(e) => (e.to_status() as i16, 0, 0),
                        }
                    }
                    Some(FsRpcOp::Mkdir) => {
                        let path = core::str::from_utf8(unsafe { &span.as_slice()[..req_bytes] })
                            .unwrap_or("");
                        match fs.mkdir(active_cap, path, tick_ns) {
                            Ok(id) => {
                                emit_delta(
                                    &client,
                                    &mut delta_out,
                                    FsDeltaKind::Created,
                                    id,
                                    0,
                                    path,
                                );
                                (0i16, id as u32, 0)
                            }
                            Err(e) => (e.to_status() as i16, 0, 0),
                        }
                    }
                    Some(FsRpcOp::Unlink) => {
                        let path = core::str::from_utf8(unsafe { &span.as_slice()[..req_bytes] })
                            .unwrap_or("");
                        match fs.unlink(active_cap, path, tick_ns) {
                            Ok(id) => {
                                emit_delta(
                                    &client,
                                    &mut delta_out,
                                    FsDeltaKind::Deleted,
                                    id,
                                    0,
                                    path,
                                );
                                (0i16, id as u32, 0)
                            }
                            Err(e) => (e.to_status() as i16, 0, 0),
                        }
                    }
                    Some(FsRpcOp::Rename) => {
                        let path = core::str::from_utf8(unsafe { &span.as_slice()[..req_bytes] })
                            .unwrap_or("");
                        if let Some((old_p, new_p)) = path.split_once(':') {
                            match fs.rename(active_cap, old_p, new_p, tick_ns) {
                                Ok(id) => {
                                    emit_delta(
                                        &client,
                                        &mut delta_out,
                                        FsDeltaKind::Renamed,
                                        id,
                                        0,
                                        new_p,
                                    );
                                    (0i16, id as u32, 0)
                                }
                                Err(e) => (e.to_status() as i16, 0, 0),
                            }
                        } else {
                            (BunkoError::InvalidPath.to_status() as i16, 0, 0)
                        }
                    }
                    Some(FsRpcOp::ReadDir) => {
                        let target_id = if meta.inode_id == 0 {
                            active_cap.root_inode
                        } else {
                            u64::from(meta.inode_id)
                        };
                        let mut entries = [DirEntry::ZEROED; 32];
                        match fs.readdir_inode(target_id, &mut entries) {
                            Ok(count) => {
                                let dst = unsafe { span.as_mut_slice() };
                                let mut pos = 0usize;
                                for entry in &entries[..count] {
                                    let kind_ch = if entry.kind == 2 { b'd' } else { b'f' };
                                    let size = fs.stat_inode(entry.inode_id).map_or(0, |s| s.size);
                                    let name = &entry.name[..entry.name_len as usize];
                                    // Format: "<d|f>\t<size>\t<name>\n"
                                    let mut num_buf = [0u8; 20];
                                    let num_slice = format_u64_dec(size, &mut num_buf);
                                    let need = 2 + num_slice.len() + 1 + name.len() + 1;
                                    if pos + need > dst.len() {
                                        break;
                                    }
                                    dst[pos] = kind_ch;
                                    dst[pos + 1] = b'\t';
                                    pos += 2;
                                    dst[pos..pos + num_slice.len()].copy_from_slice(num_slice);
                                    pos += num_slice.len();
                                    dst[pos] = b'\t';
                                    pos += 1;
                                    dst[pos..pos + name.len()].copy_from_slice(name);
                                    pos += name.len();
                                    dst[pos] = b'\n';
                                    pos += 1;
                                }
                                (0i16, meta.inode_id, pos as u32)
                            }
                            Err(e) => (e.to_status() as i16, meta.inode_id, 0u32),
                        }
                    }
                    _ => (BunkoError::InvalidPath.to_status() as i16, meta.inode_id, 0u32),
                };

                let rmeta = FsRpcPageMeta {
                    req_id: meta.req_id,
                    op: meta.op,
                    status,
                    inode_id: out_inode,
                    byte_len: out_len,
                };
                let _ = send_pages(
                    &client,
                    &mut rpc_out,
                    3,
                    schema::FS_RPC_V1,
                    span,
                    0,
                    PagePerms::READ | PagePerms::WRITE,
                    &rmeta.to_bytes(),
                );
            } else if let Some(req) = FsRpcRequest::from_msg_slot(&slot) {
                let path = req.path_str().unwrap_or("");
                let reply = match FsRpcOp::from_u16(req.op) {
                    Some(FsRpcOp::MountSubtree) => {
                        let ro = (req.flags & FsRpcRequest::FLAG_READONLY) != 0;
                        match fs.derive_subtree(active_cap, path, ro) {
                            Ok(new_cap) => {
                                active_cap = new_cap;
                                reply_ok(req.req_id, new_cap.root_inode, 0, u64::from(ro))
                            }
                            Err(e) => reply_err(req.req_id, e),
                        }
                    }
                    Some(FsRpcOp::Open) => {
                        let create = (req.flags & FsRpcRequest::FLAG_CREATE) != 0;
                        let truncate = (req.flags & FsRpcRequest::FLAG_TRUNCATE) != 0;
                        match fs.open(active_cap, path, create, truncate, tick_ns) {
                            Ok((id, was_created)) => {
                                let pbytes = path.as_bytes();
                                let take = pbytes.len().min(last_opened_name.len());
                                last_opened_name[..take].copy_from_slice(&pbytes[..take]);
                                last_opened_len = take;
                                if was_created {
                                    emit_delta(
                                        &client,
                                        &mut delta_out,
                                        FsDeltaKind::Created,
                                        id,
                                        0,
                                        path,
                                    );
                                }
                                let size = fs.stat_inode(id).map_or(0, |s| s.size);
                                reply_ok(req.req_id, id, size, 1)
                            }
                            Err(e) => reply_err(req.req_id, e),
                        }
                    }
                    Some(FsRpcOp::Stat) => match fs.stat(active_cap, path) {
                        Ok(st) => reply_ok(req.req_id, st.inode_id, st.size, st.mode_flags),
                        Err(e) => reply_err(req.req_id, e),
                    },
                    Some(FsRpcOp::Mkdir) => match fs.mkdir(active_cap, path, tick_ns) {
                        Ok(id) => {
                            emit_delta(&client, &mut delta_out, FsDeltaKind::Created, id, 0, path);
                            reply_ok(req.req_id, id, 0, 2)
                        }
                        Err(e) => reply_err(req.req_id, e),
                    },
                    Some(FsRpcOp::Unlink) => match fs.unlink(active_cap, path, tick_ns) {
                        Ok(id) => {
                            emit_delta(&client, &mut delta_out, FsDeltaKind::Deleted, id, 0, path);
                            reply_ok(req.req_id, id, 0, 0)
                        }
                        Err(e) => reply_err(req.req_id, e),
                    },
                    Some(FsRpcOp::Rename) => {
                        if let Some((old_p, new_p)) = path.split_once(':') {
                            match fs.rename(active_cap, old_p, new_p, tick_ns) {
                                Ok(id) => {
                                    emit_delta(
                                        &client,
                                        &mut delta_out,
                                        FsDeltaKind::Renamed,
                                        id,
                                        0,
                                        new_p,
                                    );
                                    reply_ok(req.req_id, id, 0, 0)
                                }
                                Err(e) => reply_err(req.req_id, e),
                            }
                        } else {
                            reply_err(req.req_id, BunkoError::InvalidPath)
                        }
                    }
                    Some(FsRpcOp::ReadDir) => {
                        let mut entries = [DirEntry::ZEROED; 8];
                        match fs.readdir(active_cap, path, &mut entries) {
                            Ok(count) => {
                                let mut rep = reply_ok(req.req_id, 0, count as u64, 2);
                                if count > 0 {
                                    let nlen = (entries[0].name_len as usize).min(16);
                                    rep.extra[..nlen].copy_from_slice(&entries[0].name[..nlen]);
                                }
                                rep
                            }
                            Err(e) => reply_err(req.req_id, e),
                        }
                    }
                    Some(FsRpcOp::Sync) => match fs.sync() {
                        Ok(()) => reply_ok(req.req_id, 0, fs.superblock().generation, 0),
                        Err(e) => reply_err(req.req_id, e),
                    },
                    Some(FsRpcOp::StatFs) => match fs.stat_fs() {
                        Ok(st) => {
                            let mut rep = reply_ok(
                                req.req_id,
                                st.total_blocks,
                                st.used_blocks,
                                st.generation,
                            );
                            rep.extra[0..4].copy_from_slice(&(st.inode_count as u32).to_le_bytes());
                            rep.extra[4..8].copy_from_slice(&(st.used_inodes as u32).to_le_bytes());
                            rep.extra[8..12].copy_from_slice(&st.block_size.to_le_bytes());
                            rep
                        }
                        Err(e) => reply_err(req.req_id, e),
                    },
                    _ => reply_err(req.req_id, BunkoError::InvalidPath),
                };

                let seq = rpc_out.next_seq();
                if let Ok(rslot) = reply.to_msg_slot(seq) {
                    push_slot_blocking(&client, &mut rpc_out, 3, rslot);
                }
            }
        }

        let _ = node_loop.wait_or_poll(&client, wait_mask, u64::MAX, || rpc_in.available() > 0);
    }
}

fn seed_live_file<D: BlockDevice>(fs: &mut BunkoFs<D>, path: &str, data: &[u8], ts: u64) {
    if let Ok((id, _)) = fs.open(SubtreeCap::ROOT_RW, path, true, true, ts) {
        let _ = fs.write_inode_bytes(id, 0, data, ts);
    }
}

/// Populates a freshly formatted Live RAM-disk / blank BunkoFS volume with the standard
/// human-centric directory layout and starter files so Live ISO boots work out of the box.
fn seed_live_volume<D: BlockDevice>(fs: &mut BunkoFs<D>) {
    for dir in [
        "/configs",
        "/system",
        "/system/configs",
        "/apps",
        "/tmp",
        "/home",
        "/home/user",
        "/home/user/Documents",
        "/home/user/Scripts",
        "/home/user/Trash",
        "/home/guest",
        "/home/guest/Documents",
        "/home/guest/Scripts",
        "/home/guest/Trash",
    ] {
        let _ = fs.mkdir(SubtreeCap::ROOT_RW, dir, 2);
    }

    seed_live_file(
        fs,
        "/home/user/welcome.txt",
        b"Welcome to Tsundoku OS Live Mode (BunkoFS v2 on in-memory RAM disk)!\n\
          No external VirtIO-Blk disk was attached, so Tsundoku auto-formatted a 4 MiB RAM volume.\n\
          Try 'fastfetch', 'tree', 'top', 'nmtui', 'fude Documents/guide.txt', or 'help'.\n",
        10,
    );
    seed_live_file(
        fs,
        "/home/user/notes.txt",
        b"Tsundoku OS Notes (Live Session):\n\
          - Hon: Ring 0 graph microkernel\n\
          - Shisho: Patchbay supervisor with live hardware fallback\n\
          - BunkoFS: 64-bit capability filesystem\n\
          - Yomi: Graph-native multi-user shell\n",
        11,
    );
    seed_live_file(
        fs,
        "/home/user/Documents/guide.txt",
        b"Tsundoku OS Quick Guide:\n\
          - Login accounts: 'user' (password: 'tsundoku', admin) or 'guest' (empty password)\n\
          - rm <file> moves files safely into /Trash (use 'trash' and 'restore <file>')\n\
          - top shows Activity Monitor (QoS, RAM, CPU ticks, syscalls)\n\
          - qos <node> <rt|ui|def|bg> changes live scheduler priority\n\
          - pause/resume <node> puts any Ring 3 node into App Nap\n\
          - nmtui configures DHCP/Static IP, custom DNS, and Wi-Fi (enable VirtIO-Net in VM settings)\n",
        12,
    );
    seed_live_file(
        fs,
        "/home/user/Scripts/demo.yomi",
        b"# Sample Yomi script in /Scripts\necho \"System date: $(date)\"\necho \"Files in /Documents:\"\nls /Documents\n",
        13,
    );
    seed_live_file(
        fs,
        "/home/guest/readme.txt",
        b"Welcome, guest! You have a standard (non-admin) capability profile.\n\
          Try 'fastfetch', 'top', 'tree', 'whoami', 'id', or 'su user tsundoku' for admin access.\n",
        14,
    );
    let _ = fs.sync();
}

fn format_u64_dec(mut val: u64, buf: &mut [u8; 20]) -> &[u8] {
    if val == 0 {
        buf[19] = b'0';
        return &buf[19..20];
    }
    let mut i = 20usize;
    while val > 0 && i > 0 {
        i -= 1;
        buf[i] = b'0' + (val % 10) as u8;
        val /= 10;
    }
    &buf[i..20]
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("bunko-fs panic");
    loop {
        core::hint::spin_loop();
    }
}
