//! 64-bit `SYSCALL`/`SYSRET` MSR configuration and fast Ring 3 -> Ring 0 entry trampoline.

use core::arch::naked_asm;
use core::cell::UnsafeCell;

use tsundoku_abi::{AbiError, SYS_DEBUG_LOG_NR, SYS_SYNC_NR};
use x86_64::VirtAddr;
use x86_64::registers::model_specific::{Efer, EferFlags, GsBase, KernelGsBase, LStar, SFMask, Star};
use x86_64::registers::rflags::RFlags;

use super::gdt;
use super::smp::{self, MAX_CPUS};

const USER_ADDR_LIMIT: u64 = 0x0000_8000_0000_0000;

/// Per-CPU syscall scratch area pointed to by `IA32_KERNEL_GS_BASE`.
#[repr(C)]
struct CpuSyscallData {
    kernel_rsp: u64, // offset 0
    user_rsp: u64,   // offset 8
}

struct SyncSyscallData(UnsafeCell<CpuSyscallData>);

// SAFETY: Entry `i` is accessed exclusively by CPU `i` with interrupts disabled.
unsafe impl Sync for SyncSyscallData {}

static CPU_SYSCALL_DATA: [SyncSyscallData; MAX_CPUS] = [const {
    SyncSyscallData(UnsafeCell::new(CpuSyscallData {
        kernel_rsp: 0,
        user_rsp: 0,
    }))
}; MAX_CPUS];

/// Initializes `EFER.SCE`, `STAR`, `LSTAR`, `SFMASK`, and `KERNEL_GS_BASE` on BSP (CPU 0).
pub fn init() {
    init_cpu(0);
}

/// Initializes `SYSCALL`/`SYSRET` MSRs and per-CPU `KERNEL_GS_BASE` for `cpu_idx`.
pub fn init_cpu(cpu_idx: usize) {
    let idx = cpu_idx.min(MAX_CPUS - 1);
    let sel = gdt::selectors();

    // SAFETY: Standard x86_64 SYSCALL/SYSRET MSR setup matching our GDT descriptor layout.
    unsafe {
        Efer::update(|flags| flags.insert(EferFlags::SYSTEM_CALL_EXTENSIONS));
        Star::write(
            sel.user_code,
            sel.user_data,
            sel.kernel_code,
            sel.kernel_data,
        )
        .expect("GDT selectors must match x86_64 STAR layout");
        LStar::write(VirtAddr::from_ptr(syscall_entry as *const ()));
        SFMask::write(
            RFlags::INTERRUPT_FLAG | RFlags::DIRECTION_FLAG | RFlags::TRAP_FLAG,
        );
        GsBase::write(VirtAddr::zero());
        KernelGsBase::write(VirtAddr::from_ptr(CPU_SYSCALL_DATA[idx].0.get()));
    }
}

/// Updates the Ring 0 kernel stack pointer loaded on `syscall` entry for this CPU's active task.
pub fn set_kernel_rsp(rsp: u64) {
    super::without_interrupts(|| {
        let idx = smp::current_cpu_idx();
        // SAFETY: Interrupts disabled; entry `idx` is owned exclusively by this CPU.
        unsafe {
            (*CPU_SYSCALL_DATA[idx].0.get()).kernel_rsp = rsp;
        }
    });
}

/// Naked `syscall` entry trampoline.
///
/// Invariant: Outside the 5-instruction `swapgs` window (where `IF=0` via `SFMASK`),
/// `GS_BASE == 0` and `KERNEL_GS_BASE == &CPU_SYSCALL_DATA` always holds across both
/// Ring 0 and Ring 3, avoiding any `SWAPGS` mismatch when preempting across `iretq`/`sysretq`.
#[unsafe(naked)]
extern "C" fn syscall_entry() {
    naked_asm!(
        // Atomically switch to per-task Ring 0 stack and save user RSP onto it.
        "swapgs",
        "mov gs:[8], rsp",
        "mov rsp, gs:[0]",
        "push qword ptr gs:[8]",
        "swapgs",

        // Save SYSRET return state, callee-saved GPRs, and caller-saved GPRs so `syscall`
        // strictly preserves every user register except `rax` (return), `rcx` (RIP), `r11` (RFLAGS).
        "push rcx",
        "push r11",
        "push rbx",
        "push rbp",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "push rdi",
        "push rsi",
        "push rdx",
        "push r8",
        "push r9",
        "push r10",
        "sub rsp, 8", // 16 * 8 = 128 bytes -> 16-byte aligned before `call`

        // Remap Tsundoku syscall ABI (rax=nr, rdi=a1, rsi=a2, rdx=a3) -> SysV C args.
        "mov rcx, rdx",
        "mov rdx, rsi",
        "mov rsi, rdi",
        "mov rdi, rax",
        "call {dispatch}",

        // Restore state with interrupts disabled before returning to Ring 3.
        "cli",
        "add rsp, 8",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rdx",
        "pop rsi",
        "pop rdi",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        "pop r11",
        "pop rcx",
        "pop rsp",
        "sysretq",
        dispatch = sym rust_syscall_dispatch,
    );
}

extern "C" fn rust_syscall_dispatch(nr: u64, arg1: u64, arg2: u64, arg3: u64) -> i64 {
    match nr {
        SYS_SYNC_NR => crate::ipc::handle_sys_sync(arg1, arg2 as u32, arg3),
        SYS_DEBUG_LOG_NR => handle_debug_log(arg1, arg2),
        _ => AbiError::InvalidArg.to_syscall_ret(),
    }
}

fn handle_debug_log(ptr: u64, len: u64) -> i64 {
    if ptr == 0 || len == 0 || len > 256 {
        return AbiError::InvalidArg.to_syscall_ret();
    }
    let Some(end) = ptr.checked_add(len) else {
        return AbiError::BadAddress.to_syscall_ret();
    };
    if end >= USER_ADDR_LIMIT {
        return AbiError::BadAddress.to_syscall_ret();
    }

    let mut buf = [0u8; 256];
    let n = len as usize;
    // SAFETY: Lower-half user pointer in currently active user CR3; bounded to `<= 256` bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(ptr as *const u8, buf.as_mut_ptr(), n);
    }

    let node_name = crate::sched::current_node_name();
    if let Ok(msg) = core::str::from_utf8(&buf[..n]) {
        crate::kprintln!("[USER:{node_name}] {msg}");
        crate::ipc::observe_user_debug_log(&node_name, msg);
    }
    0
}
