#![no_std]

//! Userspace runtime primitives for Tsundoku OS Patchbay graph nodes.

pub use tsundoku_abi as abi;
pub use tsundoku_abi::{AbiError, MsgSlot, PortId, SchemaId, SyncFlags, SYS_SYNC_NR, WaitMask};

/// Invokes the single Tsundoku OS synchronization syscall (`sys_sync`).
///
/// On bare-metal `x86_64` (`target_os = "none"`), executes the `syscall`
/// instruction using the System V / Tsundoku register convention:
/// - `rax` = `SYS_SYNC_NR` (0)
/// - `rdi` = `wait_mask`
/// - `rsi` = `flags`
/// - `rdx` = `timeout_ns`
///
/// On host targets (for unit tests), returns `Err(AbiError::WouldBlock)` unless
/// `SyncFlags::NOTIFY_ONLY` is passed (in which case it returns `Ok(WaitMask::EMPTY)`).
#[inline]
pub fn sys_sync(
    wait_mask: WaitMask,
    flags: SyncFlags,
    timeout_ns: u64,
) -> Result<WaitMask, AbiError> {
    #[cfg(all(target_arch = "x86_64", target_os = "none"))]
    {
        let raw_ret: i64;
        // SAFETY: `syscall` enters Ring 0 `sys_sync` handler preserving all
        // callee-saved registers; x86_64 hardware overwrites `rcx` and `r11`.
        unsafe {
            core::arch::asm!(
                "syscall",
                in("rax") SYS_SYNC_NR,
                in("rdi") wait_mask.0,
                in("rsi") flags.bits() as u64,
                in("rdx") timeout_ns,
                lateout("rax") raw_ret,
                out("rcx") _,
                out("r11") _,
                options(nostack),
            );
        }
        AbiError::decode_syscall_ret(raw_ret)
    }

    #[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
    {
        let _ = (wait_mask, timeout_ns);
        if flags.contains(SyncFlags::NOTIFY_ONLY) {
            Ok(WaitMask::EMPTY)
        } else {
            Err(AbiError::WouldBlock)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_stub_respects_notify_only_vs_wait() {
        assert_eq!(
            sys_sync(WaitMask::EMPTY, SyncFlags::NOTIFY_ONLY, 0),
            Ok(WaitMask::EMPTY)
        );
        assert_eq!(
            sys_sync(WaitMask::bit(0).unwrap(), SyncFlags::WAIT_ANY, 1000),
            Err(AbiError::WouldBlock)
        );
    }
}
