#![no_std]
#![no_main]

//! M3 fail-fast Use-After-Move probe (`uam-probe`).
//!
//! 1. Writes a deterministic 64 KiB (16-page) signature pattern into its owned arena.
//! 2. Transfers ownership of those 16 pages to `fb-console` via Zero-Copy `PAGE_TRANSFER`.
//! 3. Deliberately attempts to write to its old `src_vaddr` after the move.
//!    The MMU must immediately trap `#PF`, terminate only `uam-probe`, reclaim its
//!    remaining 16 unmoved pages, and leave all 16 transferred pages intact at `fb-console`.

use core::panic::PanicInfo;

use tsundoku_node::{
    BannerFrameMeta, ControlPage, ControlPageClient, OwnedPagePool, PagePerms, schema, send_pages,
    sys_debug_log,
};

const MAGIC_TAG: u64 = 0x5453_554E_444F_4B55; // "TSUNDOKU"

fn fnv1a_32(data: &[u8]) -> u32 {
    let mut hash: u32 = 0x811C_9DC5;
    for &b in data {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(cp_ptr: *const ControlPage) -> ! {
    let client = unsafe { ControlPageClient::from_raw(cp_ptr) }.expect("valid ControlPage");
    let mut out = client.open_writer(0).expect("FRAMEBUFFER_V1 output on slot 0");
    let mut pool = OwnedPagePool::from_control_page(&client).expect("owned page arena");

    let mut span = pool.take_span(16).expect("16 pages (64 KiB) from arena");
    let old_vaddr = span.vaddr;

    // Populate all 16 pages with deterministic signature words.
    let checksum = unsafe {
        let bytes = span.as_mut_slice();
        for page in 0..16usize {
            let base = page * 4096;
            let tag = MAGIC_TAG ^ (page as u64);
            bytes[base..base + 8].copy_from_slice(&tag.to_le_bytes());
            for off in (8..4096).step_by(64) {
                bytes[base + off] = ((page * 17 + off) & 0xFF) as u8;
            }
        }
        fnv1a_32(bytes)
    };

    let meta = BannerFrameMeta {
        width: 256,
        height: 64,
        frame_id: 0xDEAD,
        checksum,
    };

    send_pages(
        &client,
        &mut out,
        0,
        schema::FRAMEBUFFER_V1,
        span,
        0, // kernel assigns receiver VA
        PagePerms::READ | PagePerms::WRITE,
        &meta.to_bytes(),
    )
    .expect("uam-probe PAGE_TRANSFER send failed");

    sys_debug_log("uam-probe moved 16 pages; intentionally dereferencing old src_vaddr (#PF expected)");

    // SAFETY: Deliberate Use-After-Move violation to prove hardware MMU unmapping.
    unsafe {
        (old_vaddr as *mut u64).write_volatile(0xBAD0_BAD0_BAD0_BAD0);
    }

    sys_debug_log("ERROR: Use-After-Move write did NOT trigger #PF!");
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("uam-probe panic");
    loop {
        core::hint::spin_loop();
    }
}
