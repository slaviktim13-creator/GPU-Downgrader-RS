//! Shared pure helpers for DXGI adapter passport spoofing and VRAM budget clamping,
//! kept platform-independent so they can be unit-tested on non-Windows hosts too.

use crate::config::GpuProfile;

pub const NVIDIA_VENDOR_ID: u32 = 0x10DE;
pub const DXGI_ADAPTER_FLAG_SOFTWARE_BIT: u32 = 0x02;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdapterPassportSnapshot {
    pub vendor_id: u32,
    pub device_id: u32,
    pub sub_sys_id: u32,
    pub revision: u32,
    pub dedicated_video_memory: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdapterDescMutation {
    pub original: AdapterPassportSnapshot,
    pub reported: AdapterPassportSnapshot,
    pub spoofed: bool,
}

pub fn is_nvidia_discrete(vendor_id: u32, adapter_flags: u32) -> bool {
    vendor_id == NVIDIA_VENDOR_ID && (adapter_flags & DXGI_ADAPTER_FLAG_SOFTWARE_BIT) == 0
}

/// Writes `text` into a 128-element UTF-16 `DXGI_ADAPTER_DESC::Description` buffer,
/// zero-filling all trailing slots and never splitting a UTF-16 surrogate pair.
pub fn write_description_utf16(dst: &mut [u16; 128], text: &str) {
    dst.fill(0);
    let mut pos = 0usize;
    let max_units = dst.len() - 1; // Reserve final u16 for null terminator.
    for ch in text.chars() {
        let needed = ch.len_utf16();
        if pos + needed > max_units {
            break;
        }
        let mut encoded = [0u16; 2];
        let units = ch.encode_utf16(&mut encoded);
        dst[pos..pos + units.len()].copy_from_slice(units);
        pos += units.len();
    }
}

pub fn format_utf16_z(src: &[u16; 128]) -> String {
    let end = src.iter().position(|&c| c == 0).unwrap_or(src.len());
    String::from_utf16_lossy(&src[..end])
}

/// Overwrites adapter descriptor fields in place when spoofing is enabled.
/// Returns original and reported snapshots for structured logging.
pub fn apply_adapter_passport(
    description: &mut [u16; 128],
    vendor_id: &mut u32,
    device_id: &mut u32,
    sub_sys_id: &mut u32,
    revision: &mut u32,
    dedicated_video_memory: &mut usize,
    profile: &GpuProfile,
    apply_spoof: bool,
) -> AdapterDescMutation {
    let original = AdapterPassportSnapshot {
        vendor_id: *vendor_id,
        device_id: *device_id,
        sub_sys_id: *sub_sys_id,
        revision: *revision,
        dedicated_video_memory: *dedicated_video_memory,
    };

    if apply_spoof {
        write_description_utf16(description, &profile.description);
        *vendor_id = profile.vendor_id;
        *device_id = profile.device_id;
        *sub_sys_id = profile.sub_sys_id;
        *revision = profile.revision;
        *dedicated_video_memory =
            usize::try_from(profile.dedicated_video_memory_bytes()).unwrap_or(usize::MAX);
    }

    let reported = AdapterPassportSnapshot {
        vendor_id: *vendor_id,
        device_id: *device_id,
        sub_sys_id: *sub_sys_id,
        revision: *revision,
        dedicated_video_memory: *dedicated_video_memory,
    };

    AdapterDescMutation {
        original,
        reported,
        spoofed: apply_spoof,
    }
}

/// Applies the emulated VRAM budget and tracked D3D12 usage for
/// `DXGI_MEMORY_SEGMENT_GROUP_LOCAL` (`segment_group == 0`).
pub fn apply_vram_budget_clamp(
    segment_group: i32,
    budget: &mut u64,
    current_usage: &mut u64,
    available_for_reservation: &mut u64,
    tracked_usage_bytes: u64,
    profile: &GpuProfile,
) -> bool {
    const DXGI_MEMORY_SEGMENT_GROUP_LOCAL_VAL: i32 = 0;
    if segment_group != DXGI_MEMORY_SEGMENT_GROUP_LOCAL_VAL {
        return false;
    }

    let target_budget = profile.budget_video_memory_bytes();
    *budget = target_budget;
    *current_usage = tracked_usage_bytes;

    let max_reservation = target_budget / 2;
    if *available_for_reservation > max_reservation {
        *available_for_reservation = max_reservation;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_only_discrete_nvidia_adapters() {
        assert!(is_nvidia_discrete(0x10DE, 0));
        assert!(!is_nvidia_discrete(0x10DE, DXGI_ADAPTER_FLAG_SOFTWARE_BIT));
        assert!(!is_nvidia_discrete(0x8086, 0)); // Intel
        assert!(!is_nvidia_discrete(0x1002, 0)); // AMD
        assert!(!is_nvidia_discrete(0x1414, DXGI_ADAPTER_FLAG_SOFTWARE_BIT)); // WARP
    }

    #[test]
    fn write_description_zero_fills_and_preserves_utf16_surrogate_boundaries() {
        let mut buf = [0xFFFFu16; 128];
        write_description_utf16(&mut buf, "NVIDIA GeForce GTX 960");
        assert_eq!(format_utf16_z(&buf), "NVIDIA GeForce GTX 960");
        assert!(buf[22..].iter().all(|&c| c == 0));

        // 126 ASCII chars + 1 emoji (2 UTF-16 units) = 128 units -> emoji must NOT be split.
        let mut long = "A".repeat(126);
        long.push('😀');
        write_description_utf16(&mut buf, &long);
        let decoded = format_utf16_z(&buf);
        assert_eq!(decoded.len(), 126);
        assert_eq!(buf[126], 0);
        assert_eq!(buf[127], 0);
    }

    #[test]
    fn applies_gtx970_passport_and_budget_clamp() {
        let profile = GpuProfile::from_preset("gtx970_35_05").unwrap();
        let mut desc = [0u16; 128];
        write_description_utf16(&mut desc, "NVIDIA GeForce RTX 4090");
        let mut vendor = 0x10DE;
        let mut device = 0x2684;
        let mut subsys = 0x1234_5678;
        let mut rev = 0xA1;
        let mut vram = 24usize * 1024 * 1024 * 1024;

        let res = apply_adapter_passport(
            &mut desc,
            &mut vendor,
            &mut device,
            &mut subsys,
            &mut rev,
            &mut vram,
            &profile,
            true,
        );
        assert!(res.spoofed);
        assert_eq!(format_utf16_z(&desc), "NVIDIA GeForce GTX 970");
        assert_eq!(device, 0x13C2);
        assert_eq!(subsys, 0x3683_1458);
        assert_eq!(vram, 4096usize * 1024 * 1024);
        assert_eq!(res.original.device_id, 0x2684);

        let mut budget = 23u64 * 1024 * 1024 * 1024;
        let mut usage = 512u64 * 1024 * 1024;
        let mut avail = 12u64 * 1024 * 1024 * 1024;
        let tracked = 768u64 * 1024 * 1024;
        assert!(apply_vram_budget_clamp(
            0,
            &mut budget,
            &mut usage,
            &mut avail,
            tracked,
            &profile
        ));
        assert_eq!(budget, 3584 * 1024 * 1024);
        assert_eq!(avail, 1792 * 1024 * 1024);
        assert_eq!(usage, tracked);

        // Non-local (shared system memory) segment must remain unchanged.
        let mut non_local_budget = 16u64 * 1024 * 1024 * 1024;
        assert!(!apply_vram_budget_clamp(
            1,
            &mut non_local_budget,
            &mut usage,
            &mut avail,
            tracked,
            &profile
        ));
        assert_eq!(non_local_budget, 16u64 * 1024 * 1024 * 1024);
    }
}
