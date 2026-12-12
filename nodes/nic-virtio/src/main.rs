#![no_std]
#![no_main]

//! Ring 3 VirtIO-Net Legacy PCI NIC driver node (`nic-virtio`).
//!
//! Operates entirely in Ring 3 using:
//! - `IoPortCap(bar0..bar0+64)` (legacy VirtIO-Net PCI BAR0 I/O registers)
//! - `DmaCap` (128 KiB physically contiguous pinned DMA region for RX/TX split virtqueues + packet rings)
//!
//! Port layout (`schema::NET_PACKET_V1`):
//! - Slot 0 (in):  TX Ethernet frames (`PAGE_TRANSFER`, `FLAG_TX`) or page recycles (`FLAG_RECYCLE`)
//! - Slot 1 (out): Initial hardware MAC announce (inline `FLAG_MAC_ANNOUNCE`), RX Ethernet frames
//!                 (`PAGE_TRANSFER`, `FLAG_RX`), or spare page recycles (`FLAG_RECYCLE`)

use core::panic::PanicInfo;
use core::ptr;
use core::sync::atomic::{Ordering, fence};

use tsundoku_node::{
    AbiError, ControlPage, ControlPageClient, DmaRegionMeta, MsgSlot, NetPacketMeta, OwnedPagePool,
    OwnedPageSpan, PAGE_SIZE, PagePerms, RingWriter, SyncFlags, WaitMask, recv_pages, schema,
    send_pages, sys_debug_log,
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
const VIRTIO_PCI_NET_MAC: u16 = 0x14;

const VIRTIO_STATUS_ACK: u8 = 1;
const VIRTIO_STATUS_DRIVER: u8 = 2;
const VIRTIO_STATUS_DRIVER_OK: u8 = 4;

const VIRTIO_NET_F_MAC: u32 = 1 << 5;
const VIRTIO_NET_HDR_LEN: usize = 10; // Legacy VirtIO-Net header without MRG_RXBUF
const VRING_DESC_F_WRITE: u16 = 2;

// Layout inside 128 KiB contiguous DMA region:
// [0x00000 .. 0x04000): RX Virtqueue 0 (16 KiB)
// [0x04000 .. 0x08000): TX Virtqueue 1 (16 KiB)
// [0x08000 .. 0x18000): 32 x 2048 B RX packet DMA buffers (64 KiB)
// [0x18000 .. 0x20000): 16 x 2048 B TX packet DMA buffers (32 KiB)
const RX_VQ_OFFSET: usize = 0x00000;
const TX_VQ_OFFSET: usize = 0x04000;
const RX_BUFS_OFFSET: usize = 0x08000;
const TX_BUFS_OFFSET: usize = 0x18000;
const PKT_BUF_STRIDE: usize = 2048;
const RX_BUF_COUNT: usize = 32;
const TX_BUF_COUNT: usize = 16;
const MAX_ETH_FRAME: usize = 1536;

#[repr(C)]
struct VirtqDesc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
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

struct SplitQueue {
    base_off: usize,
    qsz: u16,
    avail_off: usize,
    used_off: usize,
    avail_idx: u16,
    last_used_idx: u16,
}

impl SplitQueue {
    unsafe fn setup(io_base: u16, dma: DmaRegionMeta, queue_idx: u16, base_off: usize) -> Option<Self> {
        unsafe {
            outw(io_base + VIRTIO_PCI_QUEUE_SEL, queue_idx);
            let qsz = inw(io_base + VIRTIO_PCI_QUEUE_NUM);
            if qsz == 0 || qsz > 256 {
                return None;
            }
            let desc_bytes = (qsz as usize) * 16;
            let avail_off = desc_bytes;
            let avail_bytes = 6 + (qsz as usize) * 2;
            let used_off = (avail_off + avail_bytes + 4095) & !4095;
            let used_bytes = 6 + (qsz as usize) * 8;
            if used_off + used_bytes > 0x4000 {
                return None;
            }
            ptr::write_bytes((dma.vaddr as usize + base_off) as *mut u8, 0, 0x4000);
            fence(Ordering::SeqCst);
            let pfn = ((dma.paddr + base_off as u64) >> 12) as u32;
            outl(io_base + VIRTIO_PCI_QUEUE_PFN, pfn);
            Some(Self {
                base_off,
                qsz,
                avail_off,
                used_off,
                avail_idx: 0,
                last_used_idx: 0,
            })
        }
    }

    #[inline]
    fn vaddr(&self, dma: &DmaRegionMeta) -> usize {
        dma.vaddr as usize + self.base_off
    }

    unsafe fn write_desc(&self, dma: &DmaRegionMeta, idx: u16, desc: VirtqDesc) {
        let base = self.vaddr(dma) as *mut VirtqDesc;
        unsafe {
            ptr::write_volatile(base.add(idx as usize), desc);
        }
    }

    unsafe fn push_avail(&mut self, dma: &DmaRegionMeta, desc_idx: u16) {
        let avail_base = (self.vaddr(dma) + self.avail_off) as *mut u16;
        let slot = (self.avail_idx % self.qsz) as usize;
        unsafe {
            ptr::write_volatile(avail_base.add(2 + slot), desc_idx);
            fence(Ordering::SeqCst);
            self.avail_idx = self.avail_idx.wrapping_add(1);
            ptr::write_volatile(avail_base.add(1), self.avail_idx);
            fence(Ordering::SeqCst);
        }
    }

    unsafe fn pop_used(&mut self, dma: &DmaRegionMeta) -> Option<(u16, u32)> {
        let used_base = self.vaddr(dma) + self.used_off;
        let used_idx_ptr = (used_base + 2) as *const u16;
        let cur = unsafe { ptr::read_volatile(used_idx_ptr) };
        if cur == self.last_used_idx {
            return None;
        }
        fence(Ordering::SeqCst);
        let slot = (self.last_used_idx % self.qsz) as usize;
        let elem_ptr = (used_base + 4 + slot * 8) as *const u32;
        let desc_id = unsafe { ptr::read_volatile(elem_ptr) } as u16;
        let len = unsafe { ptr::read_volatile(elem_ptr.add(1)) };
        self.last_used_idx = self.last_used_idx.wrapping_add(1);
        Some((desc_id, len))
    }
}

struct VirtioNetDev {
    io_base: u16,
    dma: DmaRegionMeta,
    rx_q: SplitQueue,
    tx_q: SplitQueue,
    tx_cursor: usize,
    mac: [u8; 6],
}

impl VirtioNetDev {
    fn init(io_base: u16, dma: DmaRegionMeta) -> Option<Self> {
        if dma.size < (TX_BUFS_OFFSET + TX_BUF_COUNT * PKT_BUF_STRIDE) as u64 {
            return None;
        }
        if (dma.paddr & 0xFFF) != 0 || (dma.paddr >> 12) > u64::from(u32::MAX) {
            return None;
        }

        // SAFETY: Node holds IoPortCap(BAR0..+64) and owns `dma`.
        unsafe {
            outb(io_base + VIRTIO_PCI_STATUS, 0);
            outb(io_base + VIRTIO_PCI_STATUS, VIRTIO_STATUS_ACK);
            outb(
                io_base + VIRTIO_PCI_STATUS,
                VIRTIO_STATUS_ACK | VIRTIO_STATUS_DRIVER,
            );

            let host_feat = inl(io_base + VIRTIO_PCI_HOST_FEATURES);
            let guest_feat = host_feat & VIRTIO_NET_F_MAC;
            outl(io_base + VIRTIO_PCI_GUEST_FEATURES, guest_feat);

            let mut mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
            if (guest_feat & VIRTIO_NET_F_MAC) != 0 {
                for (i, b) in mac.iter_mut().enumerate() {
                    *b = inb(io_base + VIRTIO_PCI_NET_MAC + i as u16);
                }
            }

            let mut rx_q = SplitQueue::setup(io_base, dma, 0, RX_VQ_OFFSET)?;
            let tx_q = SplitQueue::setup(io_base, dma, 1, TX_VQ_OFFSET)?;

            // Zero packet buffer memory.
            ptr::write_bytes(
                (dma.vaddr as usize + RX_BUFS_OFFSET) as *mut u8,
                0,
                (RX_BUF_COUNT + TX_BUF_COUNT) * PKT_BUF_STRIDE,
            );

            // Pre-populate RX virtqueue with `RX_BUF_COUNT` writable DMA buffers.
            let rx_count = RX_BUF_COUNT.min(rx_q.qsz as usize);
            for i in 0..rx_count {
                let paddr = dma.paddr + (RX_BUFS_OFFSET + i * PKT_BUF_STRIDE) as u64;
                rx_q.write_desc(
                    &dma,
                    i as u16,
                    VirtqDesc {
                        addr: paddr,
                        len: PKT_BUF_STRIDE as u32,
                        flags: VRING_DESC_F_WRITE,
                        next: 0,
                    },
                );
                rx_q.push_avail(&dma, i as u16);
            }

            // Transition device to DRIVER_OK and notify RX queue so packets can arrive.
            outb(
                io_base + VIRTIO_PCI_STATUS,
                VIRTIO_STATUS_ACK | VIRTIO_STATUS_DRIVER | VIRTIO_STATUS_DRIVER_OK,
            );
            outw(io_base + VIRTIO_PCI_QUEUE_NOTIFY, 0);

            Some(Self {
                io_base,
                dma,
                rx_q,
                tx_q,
                tx_cursor: 0,
                mac,
            })
        }
    }

    fn transmit(&mut self, frame: &[u8]) {
        let len = frame.len().min(MAX_ETH_FRAME);
        if len == 0 {
            return;
        }
        // Drain completed TX descriptors.
        unsafe {
            while self.tx_q.pop_used(&self.dma).is_some() {}
        }

        let slot = self.tx_cursor % TX_BUF_COUNT.min(self.tx_q.qsz as usize);
        self.tx_cursor = self.tx_cursor.wrapping_add(1);
        let buf_off = TX_BUFS_OFFSET + slot * PKT_BUF_STRIDE;
        let vptr = (self.dma.vaddr as usize + buf_off) as *mut u8;
        let paddr = self.dma.paddr + buf_off as u64;

        // SAFETY: `buf_off + VIRTIO_NET_HDR_LEN + len <= dma.size`.
        unsafe {
            ptr::write_bytes(vptr, 0, VIRTIO_NET_HDR_LEN);
            ptr::copy_nonoverlapping(frame.as_ptr(), vptr.add(VIRTIO_NET_HDR_LEN), len);
            fence(Ordering::SeqCst);

            self.tx_q.write_desc(
                &self.dma,
                slot as u16,
                VirtqDesc {
                    addr: paddr,
                    len: (VIRTIO_NET_HDR_LEN + len) as u32,
                    flags: 0,
                    next: 0,
                },
            );
            self.tx_q.push_avail(&self.dma, slot as u16);
            outw(self.io_base + VIRTIO_PCI_QUEUE_NOTIFY, 1);
            let _ = inb(self.io_base + VIRTIO_PCI_ISR);
        }
    }

    /// Pops one received Ethernet frame from RX virtqueue 0 into `dst`, returning frame byte length.
    fn poll_rx(&mut self, dst: &mut [u8]) -> Option<usize> {
        let (desc_id, total_len) = unsafe { self.rx_q.pop_used(&self.dma)? };
        let idx = desc_id as usize;
        let mut copied = 0usize;
        if idx < RX_BUF_COUNT && (total_len as usize) > VIRTIO_NET_HDR_LEN {
            let frame_len = ((total_len as usize) - VIRTIO_NET_HDR_LEN)
                .min(PKT_BUF_STRIDE - VIRTIO_NET_HDR_LEN)
                .min(dst.len());
            let src = (self.dma.vaddr as usize + RX_BUFS_OFFSET + idx * PKT_BUF_STRIDE + VIRTIO_NET_HDR_LEN)
                as *const u8;
            // SAFETY: Valid RX DMA buffer written by VirtIO-Net device.
            unsafe {
                ptr::copy_nonoverlapping(src, dst.as_mut_ptr(), frame_len);
            }
            copied = frame_len;
        }

        // Immediately recycle RX descriptor back to device.
        unsafe {
            self.rx_q.push_avail(&self.dma, desc_id);
            outw(self.io_base + VIRTIO_PCI_QUEUE_NOTIFY, 0);
            let _ = inb(self.io_base + VIRTIO_PCI_ISR);
        }

        if copied > 0 { Some(copied) } else { None }
    }
}

struct PageStack {
    pages: [Option<OwnedPageSpan>; 64],
    len: usize,
}

impl PageStack {
    const fn new() -> Self {
        Self {
            pages: [None; 64],
            len: 0,
        }
    }

    fn push(&mut self, span: OwnedPageSpan) {
        if self.len < self.pages.len() {
            self.pages[self.len] = Some(span);
            self.len += 1;
        }
    }

    fn pop(&mut self) -> Option<OwnedPageSpan> {
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        self.pages[self.len].take()
    }
}

fn push_inline_blocking(client: &ControlPageClient, out: &mut RingWriter, slot_idx: u8, slot: MsgSlot) {
    loop {
        match out.try_push(slot) {
            Ok(()) => {
                client.mark_notify(slot_idx);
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
    let pci = client.pci_device().expect("VirtIO-Net PciDeviceMeta");
    let dma = client.dma_region().expect("VirtIO-Net DmaRegionMeta");

    let mut nic = VirtioNetDev::init(pci.bar0_addr as u16, dma).expect("VirtioNetDev init");
    let mut tx_in = client.wait_open_reader(0);
    let mut rx_out = client.wait_open_writer(1);

    let mut pool = OwnedPagePool::from_control_page(&client).expect("nic-virtio page arena");
    let mut stack = PageStack::new();
    for _ in 0..32 {
        if let Some(span) = pool.take_span(1) {
            stack.push(span);
        }
    }

    // Announce real hardware MAC address to `net-stack`.
    let mac_meta = NetPacketMeta {
        frame_len: 0,
        flags: NetPacketMeta::FLAG_MAC_ANNOUNCE,
        mac: nic.mac,
        _pad: [0; 2],
    };
    let seq = rx_out.next_seq();
    if let Ok(slot) = mac_meta.to_msg_slot(seq) {
        push_inline_blocking(&client, &mut rx_out, 1, slot);
    }

    sys_debug_log("M8_NIC_VIRTIO_READY");

    let wait_tx = WaitMask::bit(0).unwrap();
    loop {
        // 1. Drain outbound TX Ethernet frames (and recycled pages) from `net-stack`.
        while let Ok((span, desc)) = recv_pages(&mut tx_in) {
            let meta = NetPacketMeta::from_bytes(&desc.inline_meta);
            if (meta.flags & NetPacketMeta::FLAG_TX) != 0 && meta.frame_len > 0 {
                let len = (meta.frame_len as usize).min(PAGE_SIZE);
                let frame = unsafe { &span.as_slice()[..len] };
                nic.transmit(frame);
            }
            stack.push(span);
        }

        // If `nic-virtio` accumulated too many TX pages, recycle spares back to `net-stack`.
        while stack.len > 40 {
            if let Some(span) = stack.pop() {
                let meta = NetPacketMeta {
                    frame_len: 0,
                    flags: NetPacketMeta::FLAG_RECYCLE,
                    mac: nic.mac,
                    _pad: [0; 2],
                };
                if send_pages(
                    &client,
                    &mut rx_out,
                    1,
                    schema::NET_PACKET_V1,
                    span,
                    0,
                    PagePerms::READ | PagePerms::WRITE,
                    &meta.to_bytes(),
                )
                .is_err()
                {
                    break;
                }
            }
        }

        // 2. Poll inbound RX Ethernet frames from VirtIO-Net and Zero-Copy move them to `net-stack`.
        while stack.len > 0 {
            let Some(mut span) = stack.pop() else {
                break;
            };
            let dst = unsafe { span.as_mut_slice() };
            if let Some(n) = nic.poll_rx(dst) {
                let meta = NetPacketMeta {
                    frame_len: n as u32,
                    flags: NetPacketMeta::FLAG_RX,
                    mac: nic.mac,
                    _pad: [0; 2],
                };
                let _ = send_pages(
                    &client,
                    &mut rx_out,
                    1,
                    schema::NET_PACKET_V1,
                    span,
                    0,
                    PagePerms::READ | PagePerms::WRITE,
                    &meta.to_bytes(),
                );
            } else {
                stack.push(span);
                break;
            }
        }

        // Brief 2 ms sleep or instant wakeup on outbound TX frame from `net-stack`.
        let _ = client.sync(wait_tx, SyncFlags::WAIT_ANY, 2_000_000);
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("nic-virtio panic");
    loop {
        core::hint::spin_loop();
    }
}
