//! H.264 Constrained Baseline Level 3.1 resolution solver, bitrate estimator, and SPS checker.

use crate::ProtocolError;

pub const MIN_FPS: f64 = 1.0;
pub const MAX_FPS: f64 = 30.0;
pub const DEFAULT_FPS: f64 = 10.0;

pub const MIN_ENCODED_DIM: u32 = 16;
pub const H264_L31_MAX_FS: u32 = 3_600;
pub const H264_L31_MAX_MBPS: u32 = 108_000;
pub const H264_L31_MAX_AXIS_PX: u32 = 2_704; // floor(sqrt(3600 * 8)) * 16
pub const H264_L31_SHORT_CAP_PX: u32 = 2_160;

pub fn validate_fps(fps: f64) -> Result<f64, ProtocolError> {
    if !fps.is_finite() || !(MIN_FPS..=MAX_FPS).contains(&fps) {
        return Err(ProtocolError::InvalidFps(fps));
    }
    Ok(fps)
}

#[inline]
pub fn macroblocks(w: u32, h: u32) -> u32 {
    w.div_ceil(16) * h.div_ceil(16)
}

fn round_even_clamped(v: f64, max_dim: u32) -> u32 {
    let max_even = (max_dim & !1).max(MIN_ENCODED_DIM);
    let even = ((v / 2.0).round() as i64 * 2).clamp(i64::from(MIN_ENCODED_DIM), i64::from(max_even));
    even as u32
}

/// Computes even-aligned encoded dimensions that strictly satisfy H.264 Level 3.1
/// macroblock-per-frame (`MaxFS <= 3600`), macroblock-per-second (`MaxMBPS <= 108000`),
/// and per-axis caps (safe for ultrawide displays such as 3840x1080).
pub fn compute_encoded_dimensions(
    src_w: u32,
    src_h: u32,
    max_width: u32,
    fps: f64,
) -> Result<(u32, u32), ProtocolError> {
    if src_w == 0 || src_h == 0 {
        return Err(ProtocolError::InvalidDimensions(src_w, src_h));
    }
    let fps = validate_fps(fps)?;

    let (limit_w, limit_h) = if src_w >= src_h {
        (H264_L31_MAX_AXIS_PX, H264_L31_SHORT_CAP_PX)
    } else {
        (H264_L31_SHORT_CAP_PX, H264_L31_MAX_AXIS_PX)
    };

    let mut scale = 1.0_f64;
    if max_width > 0 {
        let cap_w = max_width.max(MIN_ENCODED_DIM) & !1;
        if src_w > cap_w {
            scale = scale.min(f64::from(cap_w) / f64::from(src_w));
        }
    }
    scale = scale
        .min(f64::from(limit_w) / f64::from(src_w))
        .min(f64::from(limit_h) / f64::from(src_h));

    let max_mbs = H264_L31_MAX_FS
        .min((f64::from(H264_L31_MAX_MBPS) / fps.max(1.0)).floor() as u32)
        .max(1);

    let mut w = round_even_clamped(f64::from(src_w) * scale, limit_w);
    let mut h = round_even_clamped(f64::from(src_h) * scale, limit_h);

    if macroblocks(w, h) > max_mbs {
        let area_budget = f64::from(max_mbs) * 256.0;
        let current_area = f64::from(w) * f64::from(h);
        let ratio = (area_budget / current_area).sqrt().min(1.0);
        scale *= ratio;
        w = round_even_clamped(f64::from(src_w) * scale, limit_w);
        h = round_even_clamped(f64::from(src_h) * scale, limit_h);
    }

    // Residual step-down loop for 16px macroblock rounding boundaries.
    let aspect = f64::from(src_w) / f64::from(src_h);
    while macroblocks(w, h) > max_mbs && (w > MIN_ENCODED_DIM || h > MIN_ENCODED_DIM) {
        if w >= h && w > MIN_ENCODED_DIM {
            w = (w - 2).max(MIN_ENCODED_DIM);
            h = round_even_clamped(f64::from(w) / aspect, limit_h);
        } else if h > MIN_ENCODED_DIM {
            h = (h - 2).max(MIN_ENCODED_DIM);
            w = round_even_clamped(f64::from(h) * aspect, limit_w);
        } else {
            break;
        }
    }

    Ok((w, h))
}

/// Estimates target H.264 bitrate in bits per second, clamped to 250 kbps ..= 8 Mbps.
pub fn target_bitrate_bps(w: u32, h: u32, fps: f64) -> u32 {
    let pixels = f64::from(w) * f64::from(h);
    let raw = (pixels * fps.max(1.0).powf(0.6) * 0.85).round();
    raw.clamp(250_000.0, 8_000_000.0) as u32
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpsInfo {
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub level_idc: u8,
}

impl SpsInfo {
    /// Checks H.264 Baseline profile (`profile_idc == 66`) at Level <= 3.1 (`level_idc <= 31`).
    /// Covers both `42001f` (Apple VideoToolbox Baseline 3.1) and `42e01f` (Constrained Baseline 3.1).
    pub fn is_baseline_l31(self) -> bool {
        self.profile_idc == 66 && self.level_idc <= 31
    }

    /// Checks Constrained Baseline (`profile_idc == 66` + `constraint_set1_flag` `0x40`) at Level <= 3.1.
    pub fn is_constrained_baseline_l31(self) -> bool {
        self.is_baseline_l31() && (self.constraint_flags & 0x40) != 0
    }
}

/// Scans an Annex-B bitstream for the first SPS NAL unit (type 7) and extracts profile/level.
pub fn parse_annex_b_sps(annex_b: &[u8]) -> Option<SpsInfo> {
    let mut i = 0;
    while i + 4 < annex_b.len() {
        let start_len = if annex_b[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if annex_b[i..].starts_with(&[0, 0, 1]) {
            3
        } else {
            i += 1;
            continue;
        };
        let nal_start = i + start_len;
        if nal_start + 3 < annex_b.len() {
            let nal_type = annex_b[nal_start] & 0x1F;
            if nal_type == 7 {
                return Some(SpsInfo {
                    profile_idc: annex_b[nal_start + 1],
                    constraint_flags: annex_b[nal_start + 2],
                    level_idc: annex_b[nal_start + 3],
                });
            }
        }
        i = nal_start + 1;
    }
    None
}

/// Checks whether an Annex-B access unit contains an IDR slice (NAL type 5).
pub fn annex_b_has_idr(annex_b: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < annex_b.len() {
        let start_len = if annex_b[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if annex_b[i..].starts_with(&[0, 0, 1]) {
            3
        } else {
            i += 1;
            continue;
        };
        let nal_start = i + start_len;
        if nal_start < annex_b.len() && (annex_b[nal_start] & 0x1F) == 5 {
            return true;
        }
        i = nal_start + 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ultrawide_3840x1080_satisfies_level31() {
        let (w_cap, h_cap) = compute_encoded_dimensions(3840, 1080, 1280, 10.0).unwrap();
        assert_eq!((w_cap, h_cap), (1280, 360));
        assert!(macroblocks(w_cap, h_cap) <= H264_L31_MAX_FS);

        let (w_uncapped, h_uncapped) = compute_encoded_dimensions(3840, 1080, 0, 30.0).unwrap();
        assert!(macroblocks(w_uncapped, h_uncapped) <= H264_L31_MAX_FS);
        assert!(macroblocks(w_uncapped, h_uncapped) * 30 <= H264_L31_MAX_MBPS);
        assert_eq!(w_uncapped % 2, 0);
        assert_eq!(h_uncapped % 2, 0);
        let ratio_err = ((f64::from(w_uncapped) / f64::from(h_uncapped)) - (3840.0 / 1080.0)).abs();
        assert!(ratio_err < 0.05, "aspect drifted: {w_uncapped}x{h_uncapped}");
    }

    #[test]
    fn rejects_invalid_fps_and_zero_dims() {
        assert!(validate_fps(0.0).is_err());
        assert!(validate_fps(31.0).is_err());
        assert!(validate_fps(f64::NAN).is_err());
        assert!(compute_encoded_dimensions(0, 1080, 1280, 10.0).is_err());
    }

    #[test]
    fn parses_sps_constrained_baseline_l31() {
        let buf = [0, 0, 0, 1, 0x67, 0x42, 0xE0, 0x1F, 0x99, 0, 0, 0, 1, 0x65, 0x88];
        let sps = parse_annex_b_sps(&buf).unwrap();
        assert!(sps.is_constrained_baseline_l31());
        assert!(annex_b_has_idr(&buf));
    }
}
