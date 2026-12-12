//! 64-bit Global Descriptor Table (GDT) and Task State Segment (TSS) with IST stacks and IOPB.

use core::cell::UnsafeCell;

use spin::Once;
use x86_64::VirtAddr;
use x86_64::instructions::segmentation::{CS, DS, ES, SS, Segment};
use x86_64::instructions::tables::load_tss;
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector};
use x86_64::structures::tss::TaskStateSegment;

use super::ioport::IoPortCap;

pub const DOUBLE_FAULT_IST_INDEX: u16 = 0;
pub const PAGE_FAULT_IST_INDEX: u16 = 1;

const IST_STACK_SIZE: usize = 4096 * 5; // 20 KiB per critical exception stack
const IOPB_LEN: usize = 8193; // 65536 port bits + mandatory 0xFF terminator byte

#[repr(C, align(16))]
struct IstStack([u8; IST_STACK_SIZE]);

static mut DOUBLE_FAULT_STACK: IstStack = IstStack([0; IST_STACK_SIZE]);
static mut PAGE_FAULT_STACK: IstStack = IstStack([0; IST_STACK_SIZE]);

#[repr(C)]
struct TssWithIoMap {
    tss: TaskStateSegment,
    iomap: [u8; IOPB_LEN],
}

struct SyncTss(UnsafeCell<TssWithIoMap>);

// SAFETY: Mutated exclusively on BSP with interrupts disabled during init and context switch.
unsafe impl Sync for SyncTss {}

static TSS_DATA: SyncTss = SyncTss(UnsafeCell::new(TssWithIoMap {
    tss: TaskStateSegment::new(),
    iomap: [0xFF; IOPB_LEN],
}));

#[derive(Copy, Clone)]
pub struct Selectors {
    pub kernel_code: SegmentSelector,
    pub kernel_data: SegmentSelector,
    pub user_data: SegmentSelector,
    pub user_code: SegmentSelector,
    pub tss: SegmentSelector,
}

static GDT: Once<(GlobalDescriptorTable, Selectors)> = Once::new();

/// Initializes the 64-bit GDT and TSS with IST stacks (`#DF`/`#PF`) and a deny-all IOPB.
pub fn init() {
    // SAFETY: Single-threaded early boot with interrupts disabled.
    let (tss_ref, iomap_ref) = unsafe {
        let data = &mut *TSS_DATA.0.get();
        let df_start = VirtAddr::from_ptr(&raw const DOUBLE_FAULT_STACK);
        let pf_start = VirtAddr::from_ptr(&raw const PAGE_FAULT_STACK);
        data.tss.interrupt_stack_table[DOUBLE_FAULT_IST_INDEX as usize] =
            df_start + IST_STACK_SIZE as u64;
        data.tss.interrupt_stack_table[PAGE_FAULT_IST_INDEX as usize] =
            pf_start + IST_STACK_SIZE as u64;
        data.tss.iomap_base = core::mem::size_of::<TaskStateSegment>() as u16;
        (&data.tss, &data.iomap[..])
    };

    let (gdt, selectors) = GDT.call_once(|| {
        let mut gdt = GlobalDescriptorTable::new();
        // Order matches x86_64 SYSCALL/SYSRET selector arithmetic:
        // kernel_code=0x08, kernel_data=0x10, user_data=0x1B, user_code=0x23.
        let kernel_code = gdt.append(Descriptor::kernel_code_segment());
        let kernel_data = gdt.append(Descriptor::kernel_data_segment());
        let user_data = gdt.append(Descriptor::user_data_segment());
        let user_code = gdt.append(Descriptor::user_code_segment());
        let tss_desc = Descriptor::tss_segment_with_iomap(tss_ref, iomap_ref)
            .expect("valid TSS with IOPB");
        let tss_sel = gdt.append(tss_desc);
        (
            gdt,
            Selectors {
                kernel_code,
                kernel_data,
                user_data,
                user_code,
                tss: tss_sel,
            },
        )
    });

    gdt.load();
    // SAFETY: Selectors were just appended to the active static GDT.
    unsafe {
        CS::set_reg(selectors.kernel_code);
        SS::set_reg(selectors.kernel_data);
        DS::set_reg(selectors.kernel_data);
        ES::set_reg(selectors.kernel_data);
        load_tss(selectors.tss);
    }
}

/// Returns active GDT segment selectors.
pub fn selectors() -> Selectors {
    GDT.get().expect("GDT initialized").1
}

/// Updates TSS `RSP0` (Ring 0 stack pointer used when hardware interrupts occur in Ring 3).
pub fn set_rsp0(rsp0: VirtAddr) {
    super::without_interrupts(|| {
        // SAFETY: Interrupts disabled on BSP; TSS_DATA is static.
        unsafe {
            (*TSS_DATA.0.get()).tss.privilege_stack_table[0] = rsp0;
        }
    });
}

/// Configures the TSS I/O Permission Bitmap for the currently running Ring 3 node.
///
/// All ports default to denied (`1`); only ports granted in `caps` are cleared (`0`).
pub fn apply_io_caps(caps: &[IoPortCap]) {
    super::without_interrupts(|| {
        // SAFETY: Interrupts disabled on BSP; modifying live IOPB before switching to Ring 3.
        unsafe {
            let iomap = &mut (*TSS_DATA.0.get()).iomap;
            iomap.fill(0xFF);
            for cap in caps {
                for offset in 0..cap.count {
                    let Some(port) = cap.base.checked_add(offset) else {
                        break;
                    };
                    let byte_idx = (port / 8) as usize;
                    let bit = 1u8 << (port % 8);
                    iomap[byte_idx] &= !bit;
                }
            }
            iomap[IOPB_LEN - 1] = 0xFF;
        }
    });
}
