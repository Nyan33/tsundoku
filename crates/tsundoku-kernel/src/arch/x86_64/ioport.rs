//! I/O port capability descriptor enforced via the hardware x86_64 TSS IOPB.

/// Grants a Ring 3 driver node permission to execute `in`/`out` on `[base, base + count)`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct IoPortCap {
    pub base: u16,
    pub count: u16,
}

impl IoPortCap {
    pub const fn single(port: u16) -> Self {
        Self {
            base: port,
            count: 1,
        }
    }

    #[allow(dead_code)]
    pub const fn range(base: u16, count: u16) -> Self {
        Self { base, count }
    }
}
