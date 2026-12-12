#![no_std]
#![no_main]

//! Ring 3 PCI bus enumerator node (`pci-bus`).
//!
//! Uses `IoPortCap(0xCF8..=0xCFF)` (granted via `SpawnCapFlags::PCI_CONFIG`) to scan
//! PCI bus 0 entirely from Ring 3 and publish discovered controllers over `schema::PCI_BUS_V1`
//! on slot 0 (ending with `MsgFlags::END_OF_STREAM`).

use core::panic::PanicInfo;

use tsundoku_node::{
    AbiError, ControlPage, ControlPageClient, MsgFlags, MsgSlot, PciDeviceMeta, SyncFlags,
    WaitMask, schema, sys_debug_log,
};

const PCI_CONFIG_ADDR: u16 = 0x0CF8;
const PCI_CONFIG_DATA: u16 = 0x0CFC;
const VIRTIO_VENDOR_ID: u16 = 0x1AF4;
const VIRTIO_BLK_LEGACY_DEVICE_ID: u16 = 0x1001;

#[inline]
unsafe fn outl(port: u16, val: u32) {
    unsafe {
        core::arch::asm!(
            "out dx, eax",
            in("dx") port,
            in("eax") val,
            options(nomem, nostack, preserves_flags),
        );
    }
}

#[inline]
unsafe fn inl(port: u16) -> u32 {
    let val: u32;
    unsafe {
        core::arch::asm!(
            "in eax, dx",
            in("dx") port,
            out("eax") val,
            options(nomem, nostack, preserves_flags),
        );
    }
    val
}

fn pci_read_u32(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    let addr = 0x8000_0000u32
        | (u32::from(bus) << 16)
        | (u32::from(dev & 0x1F) << 11)
        | (u32::from(func & 0x07) << 8)
        | u32::from(offset & 0xFC);
    // SAFETY: Node holds `IoPortCap(0xCF8..=0xCFF)` enforced by TSS IOPB.
    unsafe {
        outl(PCI_CONFIG_ADDR, addr);
        inl(PCI_CONFIG_DATA)
    }
}

fn push_blocking(client: &ControlPageClient, out: &mut tsundoku_node::RingWriter, slot: MsgSlot) {
    loop {
        match out.try_push(slot) {
            Ok(()) => {
                client.mark_notify(0);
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
    let mut pci_out = client.wait_open_writer(0);

    let mut virtio_blk_count = 0u32;

    for dev in 0..32u8 {
        for func in 0..8u8 {
            let id = pci_read_u32(0, dev, func, 0x00);
            let vendor_id = (id & 0xFFFF) as u16;
            if vendor_id == 0xFFFF {
                if func == 0 {
                    break;
                }
                continue;
            }
            let device_id = ((id >> 16) & 0xFFFF) as u16;
            let class_reg = pci_read_u32(0, dev, func, 0x08);
            let header_type = ((pci_read_u32(0, dev, func, 0x0C) >> 16) & 0xFF) as u8;
            let bar0 = pci_read_u32(0, dev, func, 0x10);
            let irq_reg = pci_read_u32(0, dev, func, 0x3C);

            let bar0_is_io = u8::from((bar0 & 1) != 0);
            let bar0_addr = if bar0_is_io != 0 {
                u64::from(bar0 & !0x3)
            } else {
                u64::from(bar0 & !0xF)
            };

            let meta = PciDeviceMeta {
                bar0_addr,
                bar0_size: if bar0_is_io != 0 { 64 } else { 0 },
                vendor_id,
                device_id,
                bus: 0,
                dev,
                func,
                bar0_is_io,
                class_code: ((class_reg >> 24) & 0xFF) as u8,
                subclass: ((class_reg >> 16) & 0xFF) as u8,
                prog_if: ((class_reg >> 8) & 0xFF) as u8,
                irq_line: (irq_reg & 0xFF) as u8,
                _reserved: 0,
            };

            if vendor_id == VIRTIO_VENDOR_ID && device_id == VIRTIO_BLK_LEGACY_DEVICE_ID {
                virtio_blk_count += 1;
            }

            let seq = pci_out.next_seq();
            if let Ok(slot) = meta.to_msg_slot(seq) {
                push_blocking(&client, &mut pci_out, slot);
            }

            if func == 0 && (header_type & 0x80) == 0 {
                break;
            }
        }
    }

    if virtio_blk_count > 0 {
        sys_debug_log("M5_PCI_VIRTIO_BLK_FOUND");
    }

    let eos = MsgSlot {
        schema_id: schema::PCI_BUS_V1,
        flags: MsgFlags::INLINE | MsgFlags::END_OF_STREAM,
        len: 0,
        seq: pci_out.next_seq(),
        payload: [0; 48],
    };
    push_blocking(&client, &mut pci_out, eos);

    loop {
        let _ = client.sync(WaitMask::EMPTY, SyncFlags::empty(), 500_000_000);
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("pci-bus panic");
    loop {
        core::hint::spin_loop();
    }
}
