//! Minimal `#![no_std]` ELF64 static executable loader for Ring 3 Patchbay nodes.
//!
//! Enforces strict W^X (`PF_W` and `PF_X` cannot both be set on any `PT_LOAD` segment)
//! and lower-half virtual address bounds.

use tsundoku_abi::{PAGE_SIZE, USER_STACK_SIZE, USER_STACK_TOP};
use x86_64::VirtAddr;
use x86_64::structures::paging::PageTableFlags;

use crate::mm::pmm;
use crate::mm::vmm::AddressSpace;

const PT_LOAD: u32 = 1;
const PF_X: u32 = 1 << 0;
const PF_W: u32 = 1 << 1;
const USER_ADDR_LIMIT: u64 = 0x0000_8000_0000_0000;

#[derive(Copy, Clone, Debug)]
pub struct LoadedElf {
    pub entry_rip: u64,
    pub user_rsp: u64,
}

#[inline]
fn read_u16(buf: &[u8], off: usize) -> Result<u16, &'static str> {
    let bytes: [u8; 2] = buf
        .get(off..off + 2)
        .ok_or("truncated ELF header")?
        .try_into()
        .map_err(|_| "slice mismatch")?;
    Ok(u16::from_le_bytes(bytes))
}

#[inline]
fn read_u32(buf: &[u8], off: usize) -> Result<u32, &'static str> {
    let bytes: [u8; 4] = buf
        .get(off..off + 4)
        .ok_or("truncated ELF header")?
        .try_into()
        .map_err(|_| "slice mismatch")?;
    Ok(u32::from_le_bytes(bytes))
}

#[inline]
fn read_u64(buf: &[u8], off: usize) -> Result<u64, &'static str> {
    let bytes: [u8; 8] = buf
        .get(off..off + 8)
        .ok_or("truncated ELF header")?
        .try_into()
        .map_err(|_| "slice mismatch")?;
    Ok(u64::from_le_bytes(bytes))
}

/// Parses and loads a static x86_64 ELF64 binary into `space` and maps a 64 KiB Ring 3 stack.
pub fn load_elf64(bytes: &[u8], space: &AddressSpace) -> Result<LoadedElf, &'static str> {
    if bytes.len() < 64 {
        return Err("ELF image too small");
    }
    if &bytes[0..4] != b"\x7fELF" {
        return Err("invalid ELF magic");
    }
    if bytes[4] != 2 || bytes[5] != 1 {
        return Err("expected 64-bit little-endian ELF");
    }
    let e_machine = read_u16(bytes, 18)?;
    if e_machine != 0x003E {
        return Err("expected x86_64 ELF e_machine");
    }

    let entry_rip = read_u64(bytes, 24)?;
    if entry_rip == 0 || entry_rip >= USER_ADDR_LIMIT {
        return Err("invalid ELF entry point");
    }

    let e_phoff = read_u64(bytes, 32)? as usize;
    let e_phentsize = read_u16(bytes, 54)? as usize;
    let e_phnum = read_u16(bytes, 56)? as usize;
    if e_phentsize < 56 {
        return Err("invalid ELF program header size");
    }

    let hhdm = pmm::hhdm_offset();
    let page_u64 = PAGE_SIZE as u64;

    for i in 0..e_phnum {
        let ph_off = e_phoff
            .checked_add(i * e_phentsize)
            .ok_or("ELF phdr offset overflow")?;
        let p_type = read_u32(bytes, ph_off)?;
        if p_type != PT_LOAD {
            continue;
        }

        let p_flags = read_u32(bytes, ph_off + 4)?;
        let p_offset = read_u64(bytes, ph_off + 8)?;
        let p_vaddr = read_u64(bytes, ph_off + 16)?;
        let p_filesz = read_u64(bytes, ph_off + 32)?;
        let p_memsz = read_u64(bytes, ph_off + 40)?;

        if p_memsz == 0 {
            continue;
        }
        if (p_flags & PF_W) != 0 && (p_flags & PF_X) != 0 {
            return Err("W^X violation: ELF PT_LOAD segment is both writable and executable");
        }
        if p_filesz > p_memsz {
            return Err("ELF segment filesz > memsz");
        }

        let seg_end = p_vaddr
            .checked_add(p_memsz)
            .ok_or("ELF segment vaddr overflow")?;
        if seg_end >= USER_ADDR_LIMIT {
            return Err("ELF segment exceeds lower-half user address limit");
        }
        let file_end = p_offset
            .checked_add(p_filesz)
            .ok_or("ELF segment file offset overflow")?;
        if (file_end as usize) > bytes.len() {
            return Err("ELF segment extends past image end");
        }

        let mut leaf_flags = PageTableFlags::empty();
        if (p_flags & PF_W) != 0 {
            leaf_flags |= PageTableFlags::WRITABLE;
        }
        if (p_flags & PF_X) == 0 {
            leaf_flags |= PageTableFlags::NO_EXECUTE;
        }

        let first_page = p_vaddr & !(page_u64 - 1);
        let last_page_end = (seg_end + page_u64 - 1) & !(page_u64 - 1);
        let mut page_va = first_page;

        while page_va < last_page_end {
            let frame = pmm::alloc_zeroed_frame().ok_or("OOM loading ELF segment")?;
            let page_end = page_va + page_u64;

            let file_va_start = p_vaddr;
            let file_va_end = p_vaddr + p_filesz;
            let copy_start = page_va.max(file_va_start);
            let copy_end = page_end.min(file_va_end);

            if copy_end > copy_start {
                let dst_off = (copy_start - page_va) as usize;
                let src_off = (p_offset + (copy_start - p_vaddr)) as usize;
                let len = (copy_end - copy_start) as usize;
                let dst_ptr = (hhdm
                    .wrapping_add(frame.start_address().as_u64())
                    .wrapping_add(dst_off as u64)) as *mut u8;
                // SAFETY: `frame` is freshly allocated & exclusively owned; bounds validated above.
                unsafe {
                    core::ptr::copy_nonoverlapping(bytes.as_ptr().add(src_off), dst_ptr, len);
                }
            }

            space.map_user_page(VirtAddr::new(page_va), frame, leaf_flags)?;
            page_va += page_u64;
        }
    }

    // Allocate and map Ring 3 user stack (W^X: WRITABLE | NO_EXECUTE).
    let stack_pages = USER_STACK_SIZE / PAGE_SIZE;
    let stack_base = USER_STACK_TOP - USER_STACK_SIZE as u64;
    let stack_flags = PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
    for i in 0..stack_pages {
        let frame = pmm::alloc_zeroed_frame().ok_or("OOM allocating user stack")?;
        let va = VirtAddr::new(stack_base + (i * PAGE_SIZE) as u64);
        space.map_user_page(va, frame, stack_flags)?;
    }

    Ok(LoadedElf {
        entry_rip,
        user_rsp: USER_STACK_TOP - 16,
    })
}
