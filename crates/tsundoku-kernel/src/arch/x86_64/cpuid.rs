//! Real hardware `CPUID` telemetry probing for `Hon` (brand string, vendor, features, hypervisor).

use core::arch::x86_64::__cpuid;

/// Bit flags packed into `QuerySysInfo(8).value1 >> 32`.
pub const FEAT_SSE2: u32 = 1 << 0;
pub const FEAT_SSE42: u32 = 1 << 1;
pub const FEAT_AVX: u32 = 1 << 2;
pub const FEAT_AES: u32 = 1 << 3;
pub const FEAT_RDRAND: u32 = 1 << 4;
pub const FEAT_PCID: u32 = 1 << 5;
pub const FEAT_HYPERVISOR: u32 = 1 << 6;
pub const FEAT_X2APIC: u32 = 1 << 7;

#[derive(Copy, Clone, Debug)]
pub struct CpuInfo {
    pub vendor: [u8; 12],
    pub brand: [u8; 48],
    pub hypervisor: [u8; 12],
    pub features: u32,
    pub logical_cpus: u16,
    pub family: u8,
    pub model: u8,
}

/// Probes the physical/virtual x86_64 CPU directly via `CPUID` instructions.
pub fn probe() -> CpuInfo {
    let leaf0 = __cpuid(0);
    let mut vendor = [0u8; 12];
    vendor[0..4].copy_from_slice(&leaf0.ebx.to_le_bytes());
    vendor[4..8].copy_from_slice(&leaf0.edx.to_le_bytes());
    vendor[8..12].copy_from_slice(&leaf0.ecx.to_le_bytes());

    let leaf1 = __cpuid(1);
    let base_model = ((leaf1.eax >> 4) & 0xF) as u8;
    let base_family = ((leaf1.eax >> 8) & 0xF) as u8;
    let ext_model = ((leaf1.eax >> 16) & 0xF) as u8;
    let ext_family = ((leaf1.eax >> 20) & 0xFF) as u8;
    let family = if base_family == 0xF {
        base_family.saturating_add(ext_family)
    } else {
        base_family
    };
    let model = if base_family == 0x6 || base_family == 0xF {
        base_model | (ext_model << 4)
    } else {
        base_model
    };
    let logical_cpus = (((leaf1.ebx >> 16) & 0xFF) as u16).max(1);

    let mut features = 0u32;
    if (leaf1.edx & (1 << 26)) != 0 {
        features |= FEAT_SSE2;
    }
    if (leaf1.ecx & (1 << 20)) != 0 {
        features |= FEAT_SSE42;
    }
    if (leaf1.ecx & (1 << 28)) != 0 {
        features |= FEAT_AVX;
    }
    if (leaf1.ecx & (1 << 25)) != 0 {
        features |= FEAT_AES;
    }
    if (leaf1.ecx & (1 << 30)) != 0 {
        features |= FEAT_RDRAND;
    }
    if (leaf1.ecx & (1 << 17)) != 0 {
        features |= FEAT_PCID;
    }
    if (leaf1.ecx & (1 << 31)) != 0 {
        features |= FEAT_HYPERVISOR;
    }
    if (leaf1.ecx & (1 << 21)) != 0 {
        features |= FEAT_X2APIC;
    }

    let mut hypervisor = [0u8; 12];
    if (features & FEAT_HYPERVISOR) != 0 {
        let hv = __cpuid(0x4000_0000);
        hypervisor[0..4].copy_from_slice(&hv.ebx.to_le_bytes());
        hypervisor[4..8].copy_from_slice(&hv.ecx.to_le_bytes());
        hypervisor[8..12].copy_from_slice(&hv.edx.to_le_bytes());
    }

    let mut brand = [0u8; 48];
    let ext0 = __cpuid(0x8000_0000);
    if ext0.eax >= 0x8000_0004 {
        for (idx, leaf) in [0x8000_0002u32, 0x8000_0003, 0x8000_0004].iter().enumerate() {
            let r = __cpuid(*leaf);
            let off = idx * 16;
            brand[off..off + 4].copy_from_slice(&r.eax.to_le_bytes());
            brand[off + 4..off + 8].copy_from_slice(&r.ebx.to_le_bytes());
            brand[off + 8..off + 12].copy_from_slice(&r.ecx.to_le_bytes());
            brand[off + 12..off + 16].copy_from_slice(&r.edx.to_le_bytes());
        }
    } else {
        brand[..12].copy_from_slice(&vendor);
    }

    CpuInfo {
        vendor,
        brand,
        hypervisor,
        features,
        logical_cpus,
        family,
        model,
    }
}

/// Packs 16 bytes into two little-endian `u64` words for `QuerySysInfo`.
#[inline]
pub fn pack_16(bytes: &[u8]) -> (u64, u64) {
    let mut b0 = [0u8; 8];
    let mut b1 = [0u8; 8];
    let n0 = bytes.len().min(8);
    b0[..n0].copy_from_slice(&bytes[..n0]);
    if bytes.len() > 8 {
        let n1 = (bytes.len() - 8).min(8);
        b1[..n1].copy_from_slice(&bytes[8..8 + n1]);
    }
    (u64::from_le_bytes(b0), u64::from_le_bytes(b1))
}
