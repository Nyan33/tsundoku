//! Hardware entropy source (`RDRAND` + `RDTSC` SplitMix64 mixer) for Tsundoku OS (`Hon`).

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::hal;

static HAS_RDRAND: AtomicBool = AtomicBool::new(false);
static STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

/// Probes `CPUID.1:ECX[30]` (`RDRAND`) and seeds the fallback SplitMix64 entropy pool.
pub fn init() -> bool {
    let res = core::arch::x86_64::__cpuid(1);
    let supported = (res.ecx & (1 << 30)) != 0;
    HAS_RDRAND.store(supported, Ordering::Release);

    let tsc = hal::read_tsc();
    STATE.fetch_xor(tsc.wrapping_mul(0xBF58_476D_1CE4_E5B9), Ordering::SeqCst);
    supported
}

/// Returns a 64-bit high-entropy random word (hardware `RDRAND` mixed with TSC state when available).
pub fn next_u64() -> u64 {
    let mut hw = 0u64;
    let mut got_hw = false;
    if HAS_RDRAND.load(Ordering::Acquire) {
        for _ in 0..8 {
            // SAFETY: CPUID confirmed `RDRAND` support.
            if unsafe { core::arch::x86_64::_rdrand64_step(&mut hw) } == 1 {
                got_hw = true;
                break;
            }
        }
    }

    let tsc = hal::read_tsc();
    let prev = STATE.fetch_add(0x9E37_79B9_7F4A_7C15 ^ tsc, Ordering::SeqCst);
    let mut z = prev.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    let mixed = z ^ (z >> 31);

    if got_hw { hw ^ mixed } else { mixed }
}
