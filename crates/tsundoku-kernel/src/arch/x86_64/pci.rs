//! Minimal x86_64 PCI Type 1 configuration space helper (`0xCF8`/`0xCFC`).
//!
//! Used by `Hon` solely to grant targeted PCI BAR capabilities (`IoPortCap`/`MmioCap`)
//! to isolated Ring 3 driver nodes (e.g. `blk-virtio`), while full bus enumeration runs
//! in Ring 3 `nodes/pci-bus` via `IoPortCap(0xCF8..=0xCFF)`.

use tsundoku_abi::PciDeviceMeta;
use x86_64::instructions::port::Port;

const PCI_CONFIG_ADDR: u16 = 0x0CF8;
const PCI_CONFIG_DATA: u16 = 0x0CFC;

const VIRTIO_VENDOR_ID: u16 = 0x1AF4;
const VIRTIO_NET_LEGACY_DEVICE_ID: u16 = 0x1000;
const VIRTIO_BLK_LEGACY_DEVICE_ID: u16 = 0x1001;
const VIRTIO_BLK_F_RO: u32 = 1 << 5;

#[inline]
fn pci_addr(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    0x8000_0000
        | (u32::from(bus) << 16)
        | (u32::from(dev & 0x1F) << 11)
        | (u32::from(func & 0x07) << 8)
        | u32::from(offset & 0xFC)
}

pub fn pci_read_u32(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    let mut addr_port = Port::<u32>::new(PCI_CONFIG_ADDR);
    let mut data_port = Port::<u32>::new(PCI_CONFIG_DATA);
    // SAFETY: Standard x86_64 PCI Type 1 configuration mechanism.
    unsafe {
        addr_port.write(pci_addr(bus, dev, func, offset));
        data_port.read()
    }
}

pub fn pci_write_u32(bus: u8, dev: u8, func: u8, offset: u8, val: u32) {
    let mut addr_port = Port::<u32>::new(PCI_CONFIG_ADDR);
    let mut data_port = Port::<u32>::new(PCI_CONFIG_DATA);
    // SAFETY: Standard x86_64 PCI Type 1 configuration mechanism.
    unsafe {
        addr_port.write(pci_addr(bus, dev, func, offset));
        data_port.write(val);
    }
}

/// Locates the first **writable** legacy VirtIO-Blk PCI device (`0x1AF4:0x1001`, `VIRTIO_BLK_F_RO == 0`)
/// and ensures its PCI I/O space and Bus Master bits are enabled for Ring 3 DMA.
pub fn find_virtio_blk_writable() -> Option<PciDeviceMeta> {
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
            if vendor_id != VIRTIO_VENDOR_ID || device_id != VIRTIO_BLK_LEGACY_DEVICE_ID {
                continue;
            }

            let bar0 = pci_read_u32(0, dev, func, 0x10);
            if (bar0 & 1) == 0 {
                continue; // Expect legacy I/O BAR0 for VirtIO-Blk PCI
            }
            let io_base = (bar0 & !0x3) as u16;
            if io_base == 0 {
                continue;
            }

            // Enable PCI I/O Space (bit 0) and Bus Master (bit 2) so Ring 3 driver can perform DMA.
            let cmd_sts = pci_read_u32(0, dev, func, 0x04);
            let new_cmd = (cmd_sts & 0xFFFF) | 0x0005;
            pci_write_u32(0, dev, func, 0x04, (cmd_sts & 0xFFFF_0000) | new_cmd);

            // Check VirtIO host features: skip read-only drives (e.g. UEFI ESP vvfat).
            let mut feat_port = Port::<u32>::new(io_base);
            let host_features = unsafe { feat_port.read() };
            if (host_features & VIRTIO_BLK_F_RO) != 0 {
                continue;
            }

            let class_reg = pci_read_u32(0, dev, func, 0x08);
            let irq_reg = pci_read_u32(0, dev, func, 0x3C);

            return Some(PciDeviceMeta {
                bar0_addr: u64::from(io_base),
                bar0_size: 64,
                vendor_id,
                device_id,
                bus: 0,
                dev,
                func,
                bar0_is_io: 1,
                class_code: ((class_reg >> 24) & 0xFF) as u8,
                subclass: ((class_reg >> 16) & 0xFF) as u8,
                prog_if: ((class_reg >> 8) & 0xFF) as u8,
                irq_line: (irq_reg & 0xFF) as u8,
                _reserved: 0,
            });
        }
    }
    None
}

/// Locates the first legacy VirtIO-Net PCI NIC (`0x1AF4:0x1000`) and enables its PCI I/O + Bus Master bits.
pub fn find_virtio_net() -> Option<PciDeviceMeta> {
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
            if vendor_id != VIRTIO_VENDOR_ID || device_id != VIRTIO_NET_LEGACY_DEVICE_ID {
                continue;
            }

            let bar0 = pci_read_u32(0, dev, func, 0x10);
            if (bar0 & 1) == 0 {
                continue;
            }
            let io_base = (bar0 & !0x3) as u16;
            if io_base == 0 {
                continue;
            }

            // Enable PCI I/O Space (bit 0) and Bus Master (bit 2) for Ring 3 DMA.
            let cmd_sts = pci_read_u32(0, dev, func, 0x04);
            let new_cmd = (cmd_sts & 0xFFFF) | 0x0005;
            pci_write_u32(0, dev, func, 0x04, (cmd_sts & 0xFFFF_0000) | new_cmd);

            let class_reg = pci_read_u32(0, dev, func, 0x08);
            let irq_reg = pci_read_u32(0, dev, func, 0x3C);

            return Some(PciDeviceMeta {
                bar0_addr: u64::from(io_base),
                bar0_size: 64,
                vendor_id,
                device_id,
                bus: 0,
                dev,
                func,
                bar0_is_io: 1,
                class_code: ((class_reg >> 24) & 0xFF) as u8,
                subclass: ((class_reg >> 16) & 0xFF) as u8,
                prog_if: ((class_reg >> 8) & 0xFF) as u8,
                irq_line: (irq_reg & 0xFF) as u8,
                _reserved: 0,
            });
        }
    }
    None
}
