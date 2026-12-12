#![no_std]
#![no_main]

//! Ring 3 VirtIO-Blk PCI driver node (`blk-virtio`).
//!
//! Operates entirely in Ring 3 using:
//! - `IoPortCap(bar0..bar0+64)` (legacy VirtIO-Blk PCI BAR0 I/O registers)
//! - `DmaCap` (128 KiB physically contiguous pinned DMA region for split virtqueue + bounce buffer)
//!
//! Serves `schema::BLK_IO_V1` on:
//! - Slot 0 (in):  inline `BlkIoRequest` (`Identify`, `Flush`) or Zero-Copy `PAGE_TRANSFER` (`Read`/`Write`)
//! - Slot 1 (out): inline `BlkIoReply` or Zero-Copy `PAGE_TRANSFER` returning ownership of the client's pages

use core::panic::PanicInfo;
use core::ptr;
use core::sync::atomic::{Ordering, fence};

use tsundoku_node::{
    AbiError, BlkIoOp, BlkIoPageMeta, BlkIoReply, BlkIoRequest, ControlPage, ControlPageClient,
    DmaRegionMeta, MsgFlags, MsgSlot, NodeLoop, PAGE_SIZE, PagePerms, RingWriter, SyncFlags,
    WaitMask, recv_pages, schema, send_pages, sys_debug_log,
};

// Legacy VirtIO PCI I/O register offsets from BAR0
const VIRTIO_PCI_HOST_FEATURES: u16 = 0x00;
const VIRTIO_PCI_GUEST_FEATURES: u16 = 0x04;
const VIRTIO_PCI_QUEUE_PFN: u16 = 0x08;
const VIRTIO_PCI_QUEUE_NUM: u16 = 0x0C;
const VIRTIO_PCI_QUEUE_SEL: u16 = 0x0E;
const VIRTIO_PCI_QUEUE_NOTIFY: u16 = 0x10;
const VIRTIO_PCI_STATUS: u16 = 0x12;
const VIRTIO_PCI_ISR: u16 = 0x13;
const VIRTIO_PCI_BLK_CAPACITY_LO: u16 = 0x14;
const VIRTIO_PCI_BLK_CAPACITY_HI: u16 = 0x18;

const VIRTIO_STATUS_ACK: u8 = 1;
const VIRTIO_STATUS_DRIVER: u8 = 2;
const VIRTIO_STATUS_DRIVER_OK: u8 = 4;

const VIRTIO_BLK_F_FLUSH: u32 = 1 << 9;
const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;

const VRING_DESC_F_NEXT: u16 = 1;
const VRING_DESC_F_WRITE: u16 = 2;

// Layout inside the 128 KiB contiguous DMA buffer:
// [0x00000 .. 0x04000): legacy split virtqueue (desc + avail + page-aligned used)
// [0x04000 .. 0x04010): VirtioBlkReqHeader (16 bytes)
// [0x04040 .. 0x04041): VirtioBlk status byte (1 byte)
// [0x05000 .. 0x15000): 64 KiB (16 x 4 KiB pages) DMA bounce buffer
const DMA_HDR_OFFSET: usize = 0x4000;
const DMA_STATUS_OFFSET: usize = 0x4040;
const DMA_DATA_OFFSET: usize = 0x5000;
const DMA_MAX_PAGES_PER_XFER: usize = 16;

#[repr(C)]
struct VirtqDesc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

#[repr(C)]
struct VirtioBlkReqHeader {
    req_type: u32,
    reserved: u32,
    sector: u64,
}

#[inline]
unsafe fn inb(port: u16) -> u8 {
    let val: u8;
    unsafe {
        core::arch::asm!("in al, dx", in("dx") port, out("al") val, options(nomem, nostack, preserves_flags));
    }
    val
}

#[inline]
unsafe fn outb(port: u16, val: u8) {
    unsafe {
        core::arch::asm!("out dx, al", in("dx") port, in("al") val, options(nomem, nostack, preserves_flags));
    }
}

#[inline]
unsafe fn inw(port: u16) -> u16 {
    let val: u16;
    unsafe {
        core::arch::asm!("in ax, dx", in("dx") port, out("ax") val, options(nomem, nostack, preserves_flags));
    }
    val
}

#[inline]
unsafe fn outw(port: u16, val: u16) {
    unsafe {
        core::arch::asm!("out dx, ax", in("dx") port, in("ax") val, options(nomem, nostack, preserves_flags));
    }
}

#[inline]
unsafe fn inl(port: u16) -> u32 {
    let val: u32;
    unsafe {
        core::arch::asm!("in eax, dx", in("dx") port, out("eax") val, options(nomem, nostack, preserves_flags));
    }
    val
}

#[inline]
unsafe fn outl(port: u16, val: u32) {
    unsafe {
        core::arch::asm!("out dx, eax", in("dx") port, in("eax") val, options(nomem, nostack, preserves_flags));
    }
}

struct VirtioBlkDev {
    io_base: u16,
    dma: DmaRegionMeta,
    qsz: u16,
    avail_off: usize,
    used_off: usize,
    avail_idx: u16,
    last_used_idx: u16,
    total_4k_blocks: u64,
    supports_flush: bool,
}

impl VirtioBlkDev {
    fn init(io_base: u16, dma: DmaRegionMeta) -> Option<Self> {
        if dma.size < (DMA_DATA_OFFSET + DMA_MAX_PAGES_PER_XFER * PAGE_SIZE) as u64 {
            return None;
        }
        if (dma.paddr & 0xFFF) != 0 || (dma.paddr >> 12) > u64::from(u32::MAX) {
            return None;
        }

        // SAFETY: Node holds IoPortCap for `[io_base, io_base + 64)` and owns `dma`.
        unsafe {
            // 1. Reset device
            outb(io_base + VIRTIO_PCI_STATUS, 0);
            // 2. Acknowledge + Driver
            outb(io_base + VIRTIO_PCI_STATUS, VIRTIO_STATUS_ACK);
            outb(
                io_base + VIRTIO_PCI_STATUS,
                VIRTIO_STATUS_ACK | VIRTIO_STATUS_DRIVER,
            );

            // 3. Negotiate features (request FLUSH if supported)
            let host_feat = inl(io_base + VIRTIO_PCI_HOST_FEATURES);
            let supports_flush = (host_feat & VIRTIO_BLK_F_FLUSH) != 0;
            let guest_feat = if supports_flush { VIRTIO_BLK_F_FLUSH } else { 0 };
            outl(io_base + VIRTIO_PCI_GUEST_FEATURES, guest_feat);

            // 4. Configure virtqueue 0
            outw(io_base + VIRTIO_PCI_QUEUE_SEL, 0);
            let qsz = inw(io_base + VIRTIO_PCI_QUEUE_NUM);
            if qsz == 0 || qsz > 256 {
                return None;
            }

            let desc_bytes = (qsz as usize) * 16;
            let avail_off = desc_bytes;
            let avail_bytes = 6 + (qsz as usize) * 2;
            let used_off = (avail_off + avail_bytes + 4095) & !4095;
            let used_bytes = 6 + (qsz as usize) * 8;
            if used_off + used_bytes > DMA_HDR_OFFSET {
                return None;
            }

            // Zero virtqueue pages
            ptr::write_bytes(dma.vaddr as *mut u8, 0, DMA_HDR_OFFSET);
            fence(Ordering::SeqCst);

            // Program physical page frame number of virtqueue 0
            outl(io_base + VIRTIO_PCI_QUEUE_PFN, (dma.paddr >> 12) as u32);

            // 5. Mark DRIVER_OK
            outb(
                io_base + VIRTIO_PCI_STATUS,
                VIRTIO_STATUS_ACK | VIRTIO_STATUS_DRIVER | VIRTIO_STATUS_DRIVER_OK,
            );

            // 6. Read capacity in 512-byte sectors
            let cap_lo = u64::from(inl(io_base + VIRTIO_PCI_BLK_CAPACITY_LO));
            let cap_hi = u64::from(inl(io_base + VIRTIO_PCI_BLK_CAPACITY_HI));
            let sectors = (cap_hi << 32) | cap_lo;

            Some(Self {
                io_base,
                dma,
                qsz,
                avail_off,
                used_off,
                avail_idx: 0,
                last_used_idx: 0,
                total_4k_blocks: sectors / 8,
                supports_flush,
            })
        }
    }

    fn exec_io(&mut self, req_type: u32, lba_4k: u64, data_len: usize, is_read: bool) -> bool {
        let base_va = self.dma.vaddr as usize;
        let base_pa = self.dma.paddr;

        // SAFETY: All offsets are statically verified inside the node's pinned DMA region.
        unsafe {
            let hdr_ptr = (base_va + DMA_HDR_OFFSET) as *mut VirtioBlkReqHeader;
            ptr::write_volatile(
                hdr_ptr,
                VirtioBlkReqHeader {
                    req_type,
                    reserved: 0,
                    sector: lba_4k.saturating_mul(8),
                },
            );

            let status_ptr = (base_va + DMA_STATUS_OFFSET) as *mut u8;
            ptr::write_volatile(status_ptr, 0xFF);

            let desc_base = base_va as *mut VirtqDesc;
            if data_len > 0 {
                ptr::write_volatile(
                    desc_base.add(0),
                    VirtqDesc {
                        addr: base_pa + DMA_HDR_OFFSET as u64,
                        len: 16,
                        flags: VRING_DESC_F_NEXT,
                        next: 1,
                    },
                );
                ptr::write_volatile(
                    desc_base.add(1),
                    VirtqDesc {
                        addr: base_pa + DMA_DATA_OFFSET as u64,
                        len: data_len as u32,
                        flags: VRING_DESC_F_NEXT | if is_read { VRING_DESC_F_WRITE } else { 0 },
                        next: 2,
                    },
                );
                ptr::write_volatile(
                    desc_base.add(2),
                    VirtqDesc {
                        addr: base_pa + DMA_STATUS_OFFSET as u64,
                        len: 1,
                        flags: VRING_DESC_F_WRITE,
                        next: 0,
                    },
                );
            } else {
                ptr::write_volatile(
                    desc_base.add(0),
                    VirtqDesc {
                        addr: base_pa + DMA_HDR_OFFSET as u64,
                        len: 16,
                        flags: VRING_DESC_F_NEXT,
                        next: 1,
                    },
                );
                ptr::write_volatile(
                    desc_base.add(1),
                    VirtqDesc {
                        addr: base_pa + DMA_STATUS_OFFSET as u64,
                        len: 1,
                        flags: VRING_DESC_F_WRITE,
                        next: 0,
                    },
                );
            }

            let avail_ring_ptr = (base_va + self.avail_off + 4) as *mut u16;
            let ring_slot = (self.avail_idx % self.qsz) as usize;
            ptr::write_volatile(avail_ring_ptr.add(ring_slot), 0u16);
            fence(Ordering::Release);

            self.avail_idx = self.avail_idx.wrapping_add(1);
            let avail_idx_ptr = (base_va + self.avail_off + 2) as *mut u16;
            ptr::write_volatile(avail_idx_ptr, self.avail_idx);
            fence(Ordering::SeqCst);

            // Ring doorbell for queue 0
            outw(self.io_base + VIRTIO_PCI_QUEUE_NOTIFY, 0);

            // Poll used ring until device completes the chain
            let used_idx_ptr = (base_va + self.used_off + 2) as *const u16;
            let mut spins = 0u32;
            while ptr::read_volatile(used_idx_ptr) == self.last_used_idx {
                spins = spins.wrapping_add(1);
                if spins > 20_000_000 {
                    return false;
                }
                core::hint::spin_loop();
            }
            fence(Ordering::Acquire);
            self.last_used_idx = self.last_used_idx.wrapping_add(1);
            // Acknowledge legacy ISR bit
            let _ = inb(self.io_base + VIRTIO_PCI_ISR);

            ptr::read_volatile(status_ptr) == 0
        }
    }

    fn read_pages(&mut self, lba_4k: u64, dst: &mut [u8]) -> bool {
        let total_pages = dst.len() / PAGE_SIZE;
        let mut done_pages = 0usize;
        while done_pages < total_pages {
            let chunk_pages = (total_pages - done_pages).min(DMA_MAX_PAGES_PER_XFER);
            let chunk_bytes = chunk_pages * PAGE_SIZE;
            if !self.exec_io(
                VIRTIO_BLK_T_IN,
                lba_4k + done_pages as u64,
                chunk_bytes,
                true,
            ) {
                return false;
            }
            let src_ptr = (self.dma.vaddr as usize + DMA_DATA_OFFSET) as *const u8;
            let dst_off = done_pages * PAGE_SIZE;
            unsafe {
                ptr::copy_nonoverlapping(src_ptr, dst.as_mut_ptr().add(dst_off), chunk_bytes);
            }
            done_pages += chunk_pages;
        }
        true
    }

    fn write_pages(&mut self, lba_4k: u64, src: &[u8]) -> bool {
        let total_pages = src.len() / PAGE_SIZE;
        let mut done_pages = 0usize;
        while done_pages < total_pages {
            let chunk_pages = (total_pages - done_pages).min(DMA_MAX_PAGES_PER_XFER);
            let chunk_bytes = chunk_pages * PAGE_SIZE;
            let dst_ptr = (self.dma.vaddr as usize + DMA_DATA_OFFSET) as *mut u8;
            let src_off = done_pages * PAGE_SIZE;
            unsafe {
                ptr::copy_nonoverlapping(src.as_ptr().add(src_off), dst_ptr, chunk_bytes);
            }
            if !self.exec_io(
                VIRTIO_BLK_T_OUT,
                lba_4k + done_pages as u64,
                chunk_bytes,
                false,
            ) {
                return false;
            }
            done_pages += chunk_pages;
        }
        true
    }

    fn flush(&mut self) -> bool {
        if !self.supports_flush {
            return true;
        }
        self.exec_io(VIRTIO_BLK_T_FLUSH, 0, 0, false)
    }
}

fn push_reply(client: &ControlPageClient, out: &mut RingWriter, slot: MsgSlot) {
    loop {
        match out.try_push(slot) {
            Ok(()) => {
                client.mark_notify(1);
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

#[unsafe(no_mangle)]
pub extern "C" fn _start(cp_ptr: *const ControlPage) -> ! {
    let client = unsafe { ControlPageClient::from_raw(cp_ptr) }.expect("valid ControlPage");
    let pci = client.pci_device().expect("VirtIO-Blk PCI device metadata");
    let dma = client.dma_region().expect("pinned DMA buffer");
    let mut blk = VirtioBlkDev::init(pci.bar0_addr as u16, dma).expect("VirtIO-Blk init");

    let mut req_in = client.wait_open_reader(0);
    let mut rep_out = client.wait_open_writer(1);

    sys_debug_log("M5_BLK_VIRTIO_READY");

    let wait_mask = WaitMask::bit(0).unwrap();
    let node_loop = NodeLoop::new(64);

    loop {
        while let Ok(slot) = req_in.try_pop() {
            if slot.schema_id != schema::BLK_IO_V1 {
                continue;
            }

            if slot.flags.contains(MsgFlags::PAGE_TRANSFER) {
                let Some(desc) = slot.as_page_transfer() else {
                    continue;
                };
                let meta = BlkIoPageMeta::from_bytes(&desc.inline_meta);
                let span = tsundoku_node::OwnedPageSpan {
                    vaddr: desc.dst_hint_vaddr,
                    page_count: desc.page_count,
                };
                let ok = match BlkIoOp::from_u16(meta.op) {
                    Some(BlkIoOp::Read) => {
                        let bytes = unsafe {
                            core::slice::from_raw_parts_mut(
                                span.vaddr as *mut u8,
                                (span.page_count as usize) * PAGE_SIZE,
                            )
                        };
                        blk.read_pages(meta.lba, bytes)
                    }
                    Some(BlkIoOp::Write) => {
                        let bytes = unsafe {
                            core::slice::from_raw_parts(
                                span.vaddr as *const u8,
                                (span.page_count as usize) * PAGE_SIZE,
                            )
                        };
                        blk.write_pages(meta.lba, bytes)
                    }
                    _ => false,
                };

                let reply_meta = BlkIoPageMeta {
                    req_id: meta.req_id,
                    op: meta.op,
                    status: if ok { 0 } else { -1 },
                    lba: meta.lba,
                };
                let _ = send_pages(
                    &client,
                    &mut rep_out,
                    1,
                    schema::BLK_IO_V1,
                    span,
                    0,
                    PagePerms::READ | PagePerms::WRITE,
                    &reply_meta.to_bytes(),
                );
            } else if let Some(req) = BlkIoRequest::from_msg_slot(&slot) {
                let reply = match BlkIoOp::from_u16(req.op) {
                    Some(BlkIoOp::Identify) => BlkIoReply {
                        req_id: req.req_id,
                        op: req.op,
                        status: 0,
                        value: blk.total_4k_blocks,
                        block_size: PAGE_SIZE as u32,
                        _pad: 0,
                    },
                    Some(BlkIoOp::Flush) => BlkIoReply {
                        req_id: req.req_id,
                        op: req.op,
                        status: if blk.flush() { 0 } else { -1 },
                        value: 0,
                        block_size: PAGE_SIZE as u32,
                        _pad: 0,
                    },
                    _ => BlkIoReply {
                        req_id: req.req_id,
                        op: req.op,
                        status: -(AbiError::InvalidArg as i16),
                        value: 0,
                        block_size: PAGE_SIZE as u32,
                        _pad: 0,
                    },
                };
                let seq = rep_out.next_seq();
                if let Ok(rslot) = reply.to_msg_slot(seq) {
                    push_reply(&client, &mut rep_out, rslot);
                }
            }
        }

        // Note: `recv_pages` is available for typed consumers; here we pop raw `MsgSlot`
        // to handle both inline (`Identify`/`Flush`) and `PAGE_TRANSFER` (`Read`/`Write`) on slot 0.
        let _ = recv_pages;
        let _ = node_loop.wait_or_poll(&client, wait_mask, u64::MAX, || req_in.available() > 0);
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("blk-virtio panic");
    loop {
        core::hint::spin_loop();
    }
}
