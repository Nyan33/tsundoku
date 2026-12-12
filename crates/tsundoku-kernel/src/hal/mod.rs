//! Hardware Abstraction Layer (HAL) surface for architecture-neutral kernel code.

#[allow(unused_imports)]
pub use crate::arch::current::{
    breakpoint, cpuid_has_pcid, disable_interrupts, enable_interrupts, halt, hcf, read_rsp,
    read_tsc, serial, without_interrupts,
};
#[allow(unused_imports)]
pub use crate::arch::current::debug_exit::{QemuExitCode, exit_qemu};

#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => {{
        $crate::hal::serial::_print(core::format_args!($($arg)*));
    }};
}

#[macro_export]
macro_rules! kprintln {
    () => {{
        $crate::kprint!("\n");
    }};
    ($($arg:tt)*) => {{
        $crate::hal::serial::_print(core::format_args!("{}\n", core::format_args!($($arg)*)));
    }};
}

#[macro_export]
macro_rules! klog {
    ($tag:expr, $($arg:tt)*) => {{
        $crate::kprintln!("[{}] {}", $tag, core::format_args!($($arg)*));
    }};
}

#[macro_export]
macro_rules! kpanic_println {
    ($($arg:tt)*) => {{
        // SAFETY: Used exclusively on fatal fault / panic paths before halting or exiting QEMU.
        unsafe {
            $crate::hal::serial::_force_unlock_print(core::format_args!(
                "{}\n",
                core::format_args!($($arg)*)
            ));
        }
    }};
}
