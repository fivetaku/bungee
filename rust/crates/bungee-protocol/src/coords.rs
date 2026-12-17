//! Deterministic coordinate mapping between encoded video pixels and macOS global logical points.

use crate::ProtocolError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordSpace {
    /// Image pixels in `0..stream_width`, `0..stream_height`.
    FramePixels,
    /// Explicit normalized coordinates in `0.0..=1.0`.
    Normalized,
    /// Already in macOS global logical display points.
    LogicalPoints,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DisplayGeometry {
    pub id: u32,
    pub origin_x: f64,
    pub origin_y: f64,
    pub logical_w: f64,
    pub logical_h: f64,
    pub scale_factor: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Region {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CoordMapper {
    pub display: DisplayGeometry,
    pub region: Option<Region>,
    pub stream_w: u32,
    pub stream_h: u32,
}

impl CoordMapper {
    /// Returns the active logical rectangle (display bounds or optional sub-region).
    pub fn active_rect(&self) -> (f64, f64, f64, f64) {
        match self.region {
            Some(r) => (self.display.origin_x + r.x, self.display.origin_y + r.y, r.w, r.h),
            None => (
                self.display.origin_x,
                self.display.origin_y,
                self.display.logical_w,
                self.display.logical_h,
            ),
        }
    }

    /// Maps coordinates from `space` into macOS Quartz global logical points without Retina double-scaling.
    /// Rejects non-finite inputs and points outside the active capture bounds.
    pub fn map_to_logical(
        &self,
        x: f64,
        y: f64,
        space: CoordSpace,
    ) -> Result<(f64, f64), ProtocolError> {
        if !x.is_finite() || !y.is_finite() {
            return Err(ProtocolError::NonFiniteCoordinate);
        }
        let (ox, oy, aw, ah) = self.active_rect();
        if aw <= 0.0 || ah <= 0.0 || self.stream_w == 0 || self.stream_h == 0 {
            return Err(ProtocolError::InvalidDimensions(self.stream_w, self.stream_h));
        }

        let (lx, ly) = match space {
            CoordSpace::FramePixels => {
                let sw = f64::from(self.stream_w);
                let sh = f64::from(self.stream_h);
                if x < 0.0 || x > sw || y < 0.0 || y > sh {
                    return Err(ProtocolError::OutOfBounds(x, y));
                }
                let rx = ((x / sw) * aw).round().clamp(0.0, (aw - 1.0).max(0.0));
                let ry = ((y / sh) * ah).round().clamp(0.0, (ah - 1.0).max(0.0));
                (ox + rx, oy + ry)
            }
            CoordSpace::Normalized => {
                if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
                    return Err(ProtocolError::OutOfBounds(x, y));
                }
                let rx = (x * aw).round().clamp(0.0, (aw - 1.0).max(0.0));
                let ry = (y * ah).round().clamp(0.0, (ah - 1.0).max(0.0));
                (ox + rx, oy + ry)
            }
            CoordSpace::LogicalPoints => {
                if x < ox || x >= ox + aw || y < oy || y >= oy + ah {
                    return Err(ProtocolError::OutOfBounds(x, y));
                }
                (x, y)
            }
        };

        Ok((lx, ly))
    }
}

/// Converts a scroll delta in pixels to discrete scroll ticks (`-100..=100`).
/// Promotes non-zero finite sub-tick deltas to `±1` in the sign direction.
pub fn scroll_px_to_ticks(delta_px: f64) -> Result<i32, ProtocolError> {
    if !delta_px.is_finite() {
        return Err(ProtocolError::NonFiniteCoordinate);
    }
    if delta_px == 0.0 {
        return Ok(0);
    }
    let rounded = (delta_px / 40.0).round() as i32;
    let promoted = if rounded == 0 {
        if delta_px > 0.0 { 1 } else { -1 }
    } else {
        rounded
    };
    Ok(promoted.clamp(-100, 100))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_mapper() -> CoordMapper {
        CoordMapper {
            display: DisplayGeometry {
                id: 1,
                origin_x: 0.0,
                origin_y: 0.0,
                logical_w: 3840.0,
                logical_h: 1080.0,
                scale_factor: 2.0,
            },
            region: None,
            stream_w: 1280,
            stream_h: 360,
        }
    }

    #[test]
    fn maps_frame_pixels_without_retina_double_scaling_or_normalization_guess() {
        let m = sample_mapper();
        // Pixel (1, 0) MUST NOT be mistaken for normalized (100%, 0%)!
        let (lx, ly) = m.map_to_logical(1.0, 0.0, CoordSpace::FramePixels).unwrap();
        assert_eq!((lx, ly), (3.0, 0.0));

        // Midpoint maps cleanly to logical center (1920, 540), NOT 3840/1080 * 2.0.
        let (cx, cy) = m.map_to_logical(640.0, 180.0, CoordSpace::FramePixels).unwrap();
        assert_eq!((cx, cy), (1920.0, 540.0));
    }

    #[test]
    fn rejects_out_of_bounds_and_non_finite() {
        let m = sample_mapper();
        assert!(m.map_to_logical(1281.0, 10.0, CoordSpace::FramePixels).is_err());
        assert!(m.map_to_logical(f64::NAN, 10.0, CoordSpace::FramePixels).is_err());
    }

    #[test]
    fn scroll_promotes_subtick_and_clamps() {
        assert_eq!(scroll_px_to_ticks(0.0).unwrap(), 0);
        assert_eq!(scroll_px_to_ticks(-5.0).unwrap(), -1);
        assert_eq!(scroll_px_to_ticks(5.0).unwrap(), 1);
        assert_eq!(scroll_px_to_ticks(-99999.0).unwrap(), -100);
        assert!(scroll_px_to_ticks(f64::INFINITY).is_err());
    }
}
