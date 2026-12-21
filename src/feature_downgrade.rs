//! Direct3D 12 hardware feature downgrading for `ID3D12Device::CheckFeatureSupport`.
//!
//! Clamps driver-reported capabilities after the real D3D12 runtime populates the
//! output structure:
//! - `D3D12_FEATURE_D3D12_OPTIONS4`: disables `Native16BitShaderOpsSupported` (FP16)
//! - `D3D12_FEATURE_D3D12_OPTIONS5`: disables `RaytracingTier` (bonus profile parity)
//! - `D3D12_FEATURE_D3D12_OPTIONS6`: disables Variable Rate Shading (`VariableShadingRateTier`,
//!   `AdditionalShadingRatesSupported`, `PerPrimitiveShadingRateSupportedWithViewportIndexing`,
//!   `ShadingRateImageTileSize`)
//! - `D3D12_FEATURE_D3D12_OPTIONS7`: disables `MeshShaderTier` (which covers both Mesh and
//!   Amplification Shaders — `D3D12_FEATURE_DATA_D3D12_OPTIONS7` has no separate
//!   `AmplificationShaderTier` field in the Direct3D 12 SDK / `windows-0.62.2`) and
//!   `SamplerFeedbackTier`
//! - `D3D12_FEATURE_SHADER_MODEL`: clamps `HighestShaderModel` (`6.0` on Maxwell 2.0,
//!   `6.2` on Pascal)
//! - `D3D12_FEATURE_FEATURE_LEVELS`: clamps `MaxSupportedFeatureLevel` (to `12_1`)

use core::sync::atomic::{AtomicU32, Ordering};

use crate::config::{FeatureLevel, GpuProfile};

// D3D_SHADER_MODEL numeric encodings (identical to Windows SDK / windows-0.62.2).
pub const SM_5_1: i32 = 0x51;
pub const SM_6_0: i32 = 0x60;
pub const SM_6_1: i32 = 0x61;
pub const SM_6_2: i32 = 0x62;
pub const SM_6_3: i32 = 0x63;
pub const SM_6_4: i32 = 0x64;
pub const SM_6_5: i32 = 0x65;
pub const SM_6_6: i32 = 0x66;
pub const SM_6_7: i32 = 0x67;
pub const SM_6_8: i32 = 0x68;
pub const SM_6_9: i32 = 0x69;

// D3D_FEATURE_LEVEL numeric encodings (identical to Windows SDK / windows-0.62.2).
pub const FL_11_0: i32 = 0xB000;
pub const FL_11_1: i32 = 0xB100;
pub const FL_12_0: i32 = 0xC000;
pub const FL_12_1: i32 = 0xC100;
pub const FL_12_2: i32 = 0xC200;

pub const BIT_OPTIONS4: u32 = 1 << 0;
pub const BIT_OPTIONS5: u32 = 1 << 1;
pub const BIT_OPTIONS6: u32 = 1 << 2;
pub const BIT_OPTIONS7: u32 = 1 << 3;
pub const BIT_SHADER_MODEL: u32 = 1 << 4;
pub const BIT_FEATURE_LEVELS: u32 = 1 << 5;
pub const BIT_MESH_SHADERS: u32 = 1 << 6;
pub const BIT_SAMPLER_FEEDBACK: u32 = 1 << 7;

static BLOCKED_FEATURES_MASK: AtomicU32 = AtomicU32::new(0);

#[inline]
pub fn record_blocked_bit(bit: u32) {
    BLOCKED_FEATURES_MASK.fetch_or(bit, Ordering::Relaxed);
}

pub fn blocked_features_bits() -> u32 {
    BLOCKED_FEATURES_MASK.load(Ordering::Relaxed)
}

/// Formats the list of hardware features blocked during the session (plus
/// configured profile restrictions if the game never queried them).
pub fn format_blocked_features_list(blocked_bits: u32, profile: &GpuProfile) -> (String, String) {
    let mut intercepted = Vec::new();
    if (blocked_bits & BIT_OPTIONS4) != 0 {
        intercepted.push("FP16".to_string());
    }
    if (blocked_bits & BIT_OPTIONS6) != 0 {
        intercepted.push("VRS".to_string());
    }
    if (blocked_bits & BIT_MESH_SHADERS) != 0 {
        intercepted.push("Mesh Shaders".to_string());
    }
    if (blocked_bits & BIT_SAMPLER_FEEDBACK) != 0 {
        intercepted.push("Sampler Feedback".to_string());
    }
    if (blocked_bits & BIT_OPTIONS5) != 0 {
        intercepted.push("Raytracing".to_string());
    }
    if (blocked_bits & BIT_SHADER_MODEL) != 0 {
        intercepted.push(format!("Shader Model <= {}", profile.max_shader_model));
    }
    if (blocked_bits & BIT_FEATURE_LEVELS) != 0 {
        intercepted.push(format!("Feature Level <= {}", profile.max_feature_level.as_str()));
    }

    let mut policy = Vec::new();
    if !profile.supports_fp16 {
        policy.push("FP16".to_string());
    }
    if !profile.supports_vrs {
        policy.push("VRS".to_string());
    }
    if !profile.supports_mesh_shaders {
        policy.push("Mesh Shaders".to_string());
    }
    if !profile.supports_sampler_feedback {
        policy.push("Sampler Feedback".to_string());
    }
    if !profile.supports_raytracing {
        policy.push("Raytracing".to_string());
    }
    policy.push(format!("Shader Model <= {}", profile.max_shader_model));
    policy.push(format!("Feature Level <= {}", profile.max_feature_level.as_str()));

    let intercepted_str = if intercepted.is_empty() {
        "none queried/blocked during session".to_string()
    } else {
        intercepted.join(", ")
    };
    (intercepted_str, policy.join(", "))
}

#[derive(Default)]
pub struct LogOnceMask(AtomicU32);

impl LogOnceMask {
    pub const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    /// Returns `true` only on the first call for a given bit flag.
    pub fn claim(&self, bit: u32) -> bool {
        (self.0.fetch_or(bit, Ordering::Relaxed) & bit) == 0
    }
}

pub fn parse_shader_model(s: &str) -> i32 {
    match s.trim().to_ascii_lowercase().as_str() {
        "5.1" | "5_1" | "sm5.1" | "sm_5_1" => SM_5_1,
        "6.0" | "6_0" | "sm6.0" | "sm_6_0" => SM_6_0,
        "6.1" | "6_1" | "sm6.1" | "sm_6_1" => SM_6_1,
        "6.2" | "6_2" | "sm6.2" | "sm_6_2" => SM_6_2,
        "6.3" | "6_3" | "sm6.3" | "sm_6_3" => SM_6_3,
        "6.4" | "6_4" | "sm6.4" | "sm_6_4" => SM_6_4,
        "6.5" | "6_5" | "sm6.5" | "sm_6_5" => SM_6_5,
        "6.6" | "6_6" | "sm6.6" | "sm_6_6" => SM_6_6,
        "6.7" | "6_7" | "sm6.7" | "sm_6_7" => SM_6_7,
        "6.8" | "6_8" | "sm6.8" | "sm_6_8" => SM_6_8,
        "6.9" | "6_9" | "sm6.9" | "sm_6_9" => SM_6_9,
        _ => SM_6_0,
    }
}

pub fn shader_model_name(sm: i32) -> &'static str {
    match sm {
        SM_5_1 => "5.1",
        SM_6_0 => "6.0",
        SM_6_1 => "6.1",
        SM_6_2 => "6.2",
        SM_6_3 => "6.3",
        SM_6_4 => "6.4",
        SM_6_5 => "6.5",
        SM_6_6 => "6.6",
        SM_6_7 => "6.7",
        SM_6_8 => "6.8",
        SM_6_9 => "6.9",
        _ => "unknown",
    }
}

pub fn feature_level_value(fl: FeatureLevel) -> i32 {
    match fl {
        FeatureLevel::D3D11_0 => FL_11_0,
        FeatureLevel::D3D11_1 => FL_11_1,
        FeatureLevel::D3D12_0 => FL_12_0,
        FeatureLevel::D3D12_1 => FL_12_1,
        FeatureLevel::D3D12_2 => FL_12_2,
    }
}

pub fn feature_level_name(fl: i32) -> &'static str {
    match fl {
        FL_11_0 => "11_0",
        FL_11_1 => "11_1",
        FL_12_0 => "12_0",
        FL_12_1 => "12_1",
        FL_12_2 => "12_2",
        _ => "other",
    }
}

/// Clamps `driver_sm` down to `cap_sm`. Returns `Some((old, new))` only when modified.
pub fn clamp_shader_model(driver_sm: i32, cap_sm: i32) -> Option<(i32, i32)> {
    if driver_sm > cap_sm {
        Some((driver_sm, cap_sm))
    } else {
        None
    }
}

/// Clamps `driver_max` to at most `cap`, picking the highest entry in `requested`
/// that does not exceed `cap` when `requested` is non-empty (exact D3D12 spec rule).
pub fn clamp_feature_level(driver_max: i32, requested: &[i32], cap: i32) -> Option<(i32, i32)> {
    if driver_max <= cap {
        return None;
    }
    let chosen = if requested.is_empty() {
        cap
    } else {
        requested
            .iter()
            .copied()
            .filter(|&fl| fl <= cap)
            .max()
            .unwrap_or(cap)
    };
    Some((driver_max, chosen))
}

/// Evaluates whether a bitmask flag should trigger a one-time log message.
pub fn claim_log_once(mask: &LogOnceMask, feature_id: i32) -> bool {
    let bit = match feature_id {
        2 => BIT_FEATURE_LEVELS,
        7 => BIT_SHADER_MODEL,
        23 => BIT_OPTIONS4,
        27 => BIT_OPTIONS5,
        30 => BIT_OPTIONS6,
        32 => BIT_OPTIONS7,
        _ => return false,
    };
    mask.claim(bit)
}

#[cfg(windows)]
mod win_impl {
    use core::ffi::c_void;
    use core::mem::size_of;

    use windows::core::BOOL;
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL;
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_FEATURE, D3D12_FEATURE_D3D12_OPTIONS4, D3D12_FEATURE_D3D12_OPTIONS5,
        D3D12_FEATURE_D3D12_OPTIONS6, D3D12_FEATURE_D3D12_OPTIONS7,
        D3D12_FEATURE_DATA_D3D12_OPTIONS4, D3D12_FEATURE_DATA_D3D12_OPTIONS5,
        D3D12_FEATURE_DATA_D3D12_OPTIONS6, D3D12_FEATURE_DATA_D3D12_OPTIONS7,
        D3D12_FEATURE_DATA_FEATURE_LEVELS, D3D12_FEATURE_DATA_SHADER_MODEL,
        D3D12_FEATURE_FEATURE_LEVELS, D3D12_FEATURE_SHADER_MODEL,
        D3D12_MESH_SHADER_TIER_NOT_SUPPORTED, D3D12_RAYTRACING_TIER_NOT_SUPPORTED,
        D3D12_SAMPLER_FEEDBACK_TIER_NOT_SUPPORTED,
        D3D12_VARIABLE_SHADING_RATE_TIER_NOT_SUPPORTED, D3D_SHADER_MODEL,
    };

    use super::{
        claim_log_once, clamp_feature_level, clamp_shader_model, feature_level_name,
        feature_level_value, parse_shader_model, record_blocked_bit, shader_model_name,
        LogOnceMask, BIT_FEATURE_LEVELS, BIT_MESH_SHADERS, BIT_OPTIONS4, BIT_OPTIONS5,
        BIT_OPTIONS6, BIT_SAMPLER_FEEDBACK, BIT_SHADER_MODEL,
    };
    use crate::config;
    use crate::logger;

    static LOGGED_FEATURES: LogOnceMask = LogOnceMask::new();

    /// Maximum requested array length read from `D3D12_FEATURE_DATA_FEATURE_LEVELS`.
    const MAX_REQUESTED_LEVELS: usize = 64;

    /// Applies profile-driven capability downgrades to the buffer populated by the
    /// real `ID3D12Device::CheckFeatureSupport` call.
    pub unsafe fn apply_feature_downgrade(
        feature: D3D12_FEATURE,
        p_data: *mut c_void,
        data_size: u32,
    ) {
        if p_data.is_null() {
            return;
        }
        let cfg = config::get();
        if !cfg.emulation.enabled || !cfg.emulation.clamp_feature_support {
            return;
        }
        let profile = &cfg.profile;
        let len = data_size as usize;

        match feature {
            D3D12_FEATURE_D3D12_OPTIONS4 => {
                if len < size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS4>() || profile.supports_fp16 {
                    return;
                }
                let data = unsafe { &mut *(p_data as *mut D3D12_FEATURE_DATA_D3D12_OPTIONS4) };
                let was_fp16 = data.Native16BitShaderOpsSupported.as_bool();
                data.Native16BitShaderOpsSupported = BOOL(0);
                if was_fp16 {
                    record_blocked_bit(BIT_OPTIONS4);
                }
                if claim_log_once(&LOGGED_FEATURES, feature.0) {
                    logger::info(&format!(
                        "CheckFeatureSupport(OPTIONS4): Native16BitShaderOpsSupported (FP16) {was_fp16} -> false (profile=`{}`)",
                        profile.id
                    ));
                }
            }
            D3D12_FEATURE_D3D12_OPTIONS5 => {
                if len < size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS5>()
                    || profile.supports_raytracing
                {
                    return;
                }
                let data = unsafe { &mut *(p_data as *mut D3D12_FEATURE_DATA_D3D12_OPTIONS5) };
                let prev_rt = data.RaytracingTier.0;
                data.RaytracingTier = D3D12_RAYTRACING_TIER_NOT_SUPPORTED;
                if prev_rt != 0 {
                    record_blocked_bit(BIT_OPTIONS5);
                }
                if claim_log_once(&LOGGED_FEATURES, feature.0) {
                    logger::info(&format!(
                        "CheckFeatureSupport(OPTIONS5): RaytracingTier {prev_rt} -> 0 (NOT_SUPPORTED, profile=`{}`)",
                        profile.id
                    ));
                }
            }
            D3D12_FEATURE_D3D12_OPTIONS6 => {
                if len < size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS6>() || profile.supports_vrs {
                    return;
                }
                let data = unsafe { &mut *(p_data as *mut D3D12_FEATURE_DATA_D3D12_OPTIONS6) };
                let prev_tier = data.VariableShadingRateTier.0;
                let prev_add = data.AdditionalShadingRatesSupported.as_bool();
                data.VariableShadingRateTier = D3D12_VARIABLE_SHADING_RATE_TIER_NOT_SUPPORTED;
                data.AdditionalShadingRatesSupported = BOOL(0);
                data.PerPrimitiveShadingRateSupportedWithViewportIndexing = BOOL(0);
                data.ShadingRateImageTileSize = 0;
                if prev_tier != 0 || prev_add {
                    record_blocked_bit(BIT_OPTIONS6);
                }
                if claim_log_once(&LOGGED_FEATURES, feature.0) {
                    logger::info(&format!(
                        "CheckFeatureSupport(OPTIONS6): VRS disabled (VariableShadingRateTier {prev_tier} -> 0, AdditionalShadingRatesSupported {prev_add} -> false, profile=`{}`)",
                        profile.id
                    ));
                }
            }
            D3D12_FEATURE_D3D12_OPTIONS7 => {
                if len < size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS7>() {
                    return;
                }
                let data = unsafe { &mut *(p_data as *mut D3D12_FEATURE_DATA_D3D12_OPTIONS7) };
                let prev_mesh = data.MeshShaderTier.0;
                let prev_sf = data.SamplerFeedbackTier.0;
                let mut changed = false;

                if !profile.supports_mesh_shaders {
                    data.MeshShaderTier = D3D12_MESH_SHADER_TIER_NOT_SUPPORTED;
                    if prev_mesh != 0 {
                        record_blocked_bit(BIT_MESH_SHADERS);
                    }
                    changed = true;
                }
                if !profile.supports_sampler_feedback {
                    data.SamplerFeedbackTier = D3D12_SAMPLER_FEEDBACK_TIER_NOT_SUPPORTED;
                    if prev_sf != 0 {
                        record_blocked_bit(BIT_SAMPLER_FEEDBACK);
                    }
                    changed = true;
                }

                if changed && claim_log_once(&LOGGED_FEATURES, feature.0) {
                    logger::info(&format!(
                        "CheckFeatureSupport(OPTIONS7): MeshShaderTier {prev_mesh} -> {}, SamplerFeedbackTier {prev_sf} -> {} (profile=`{}`)",
                        data.MeshShaderTier.0, data.SamplerFeedbackTier.0, profile.id
                    ));
                }
            }
            D3D12_FEATURE_SHADER_MODEL => {
                if len < size_of::<D3D12_FEATURE_DATA_SHADER_MODEL>() {
                    return;
                }
                let data = unsafe { &mut *(p_data as *mut D3D12_FEATURE_DATA_SHADER_MODEL) };
                let cap_sm = parse_shader_model(&profile.max_shader_model);
                let prev_sm = data.HighestShaderModel.0;
                let final_sm = match clamp_shader_model(prev_sm, cap_sm) {
                    Some((_, clamped)) => {
                        data.HighestShaderModel = D3D_SHADER_MODEL(clamped);
                        record_blocked_bit(BIT_SHADER_MODEL);
                        clamped
                    }
                    None => prev_sm,
                };
                if claim_log_once(&LOGGED_FEATURES, feature.0) {
                    logger::info(&format!(
                        "CheckFeatureSupport(SHADER_MODEL): HighestShaderModel {} (0x{prev_sm:X}) -> {} (0x{final_sm:X}, cap={}, profile=`{}`)",
                        shader_model_name(prev_sm),
                        shader_model_name(final_sm),
                        shader_model_name(cap_sm),
                        profile.id
                    ));
                }
            }
            D3D12_FEATURE_FEATURE_LEVELS => {
                if len < size_of::<D3D12_FEATURE_DATA_FEATURE_LEVELS>() {
                    return;
                }
                let data = unsafe { &mut *(p_data as *mut D3D12_FEATURE_DATA_FEATURE_LEVELS) };
                let cap_fl = feature_level_value(profile.max_feature_level);
                let prev_fl = data.MaxSupportedFeatureLevel.0;

                let mut req_buf = [0i32; MAX_REQUESTED_LEVELS];
                let req_slice = if !data.pFeatureLevelsRequested.is_null()
                    && data.NumFeatureLevels > 0
                {
                    let count = (data.NumFeatureLevels as usize).min(MAX_REQUESTED_LEVELS);
                    for (dst, i) in req_buf.iter_mut().take(count).zip(0..count) {
                        *dst = unsafe { (*data.pFeatureLevelsRequested.add(i)).0 };
                    }
                    &req_buf[..count]
                } else {
                    &[]
                };

                let final_fl = match clamp_feature_level(prev_fl, req_slice, cap_fl) {
                    Some((_, clamped)) => {
                        data.MaxSupportedFeatureLevel = D3D_FEATURE_LEVEL(clamped);
                        record_blocked_bit(BIT_FEATURE_LEVELS);
                        clamped
                    }
                    None => prev_fl,
                };
                if claim_log_once(&LOGGED_FEATURES, feature.0) {
                    logger::info(&format!(
                        "CheckFeatureSupport(FEATURE_LEVELS): MaxSupportedFeatureLevel {} (0x{prev_fl:X}) -> {} (0x{final_fl:X}, cap={}, profile=`{}`)",
                        feature_level_name(prev_fl),
                        feature_level_name(final_fl),
                        feature_level_name(cap_fl),
                        profile.id
                    ));
                }
            }
            _ => {}
        }
    }
}

#[cfg(windows)]
pub use win_impl::apply_feature_downgrade;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_clamps_shader_models() {
        assert_eq!(parse_shader_model("6.0"), SM_6_0);
        assert_eq!(parse_shader_model("6.2"), SM_6_2);
        assert_eq!(parse_shader_model("SM_6_5"), SM_6_5);
        assert_eq!(parse_shader_model("invalid"), SM_6_0);

        assert_eq!(clamp_shader_model(SM_6_8, SM_6_0), Some((SM_6_8, SM_6_0)));
        assert_eq!(clamp_shader_model(SM_6_8, SM_6_2), Some((SM_6_8, SM_6_2)));
        assert_eq!(clamp_shader_model(SM_6_0, SM_6_2), None);
        assert_eq!(clamp_shader_model(SM_6_0, SM_6_0), None);
    }

    #[test]
    fn clamps_feature_level_using_requested_array() {
        let req = [FL_12_2, FL_12_1, FL_12_0, FL_11_0];
        assert_eq!(clamp_feature_level(FL_12_2, &req, FL_12_1), Some((FL_12_2, FL_12_1)));
        assert_eq!(clamp_feature_level(FL_12_1, &req, FL_12_1), None);

        // If the game only asked for [12_2, 11_1], clamping to 12_1 must return 11_1.
        let sparse = [FL_12_2, FL_11_1];
        assert_eq!(
            clamp_feature_level(FL_12_2, &sparse, FL_12_1),
            Some((FL_12_2, FL_11_1))
        );
        // Empty requested slice falls back to cap.
        assert_eq!(clamp_feature_level(FL_12_2, &[], FL_12_1), Some((FL_12_2, FL_12_1)));
    }

    #[test]
    fn log_once_mask_deduplicates_per_feature_type() {
        let mask = LogOnceMask::new();
        assert!(claim_log_once(&mask, 23)); // OPTIONS4
        assert!(!claim_log_once(&mask, 23));
        assert!(claim_log_once(&mask, 30)); // OPTIONS6
        assert!(!claim_log_once(&mask, 30));
        assert!(claim_log_once(&mask, 32)); // OPTIONS7
        assert!(claim_log_once(&mask, 7)); // SHADER_MODEL
        assert!(claim_log_once(&mask, 2)); // FEATURE_LEVELS
        assert!(!claim_log_once(&mask, 999)); // unhandled
    }

    #[test]
    fn formats_blocked_features_for_summary() {
        let profile = GpuProfile::from_preset("gtx960_4gb").unwrap();
        let (none_hit, policy) = format_blocked_features_list(0, &profile);
        assert!(none_hit.contains("none queried"));
        assert!(policy.contains("FP16"));
        assert!(policy.contains("VRS"));
        assert!(policy.contains("Mesh Shaders"));
        assert!(policy.contains("Shader Model <= 6.0"));

        let bits = BIT_OPTIONS4 | BIT_OPTIONS6 | BIT_MESH_SHADERS | BIT_SHADER_MODEL;
        let (hit, _) = format_blocked_features_list(bits, &profile);
        assert_eq!(hit, "FP16, VRS, Mesh Shaders, Shader Model <= 6.0");
    }
}
