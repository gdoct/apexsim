//! Baked ground heightfield: the height of whatever the client renders at a
//! world position (road surface, verge, runoff, terrain).
//!
//! The track editor's `ats-export` writes `<Track>.ground.msgpack` next to the
//! track YAML while it bakes the Unreal scene, sampling the same ground model
//! the client draws. The sim reads it so a car that leaves the asphalt sits on
//! the grass the player sees rather than staying at road height (or dropping
//! onto a neighbouring section's elevation when the nearest-centerline search
//! hands over). It is optional: without the sidecar the centerline elevation
//! is used everywhere, as before.

use std::path::Path;

/// The sidecar's type, from the formats crate
/// (`apexsim-lib/formats/src/ground.rs`): a row-major grid of ground
/// heights in centimetres, in the server frame (metres, +X forward at the
/// start line, +Y left, +Z up). What the sim asks of it is
/// [`GroundQuery`].
pub use apexsim_formats::ground::{GroundHeightfield, GROUND_SIDECAR_VERSION};

use apexsim_formats::MAX_COORD_M;

/// The most columns or rows a heightfield may have: 262 km at the 4 m the
/// exporter samples at (the largest real circuit needs about 1 600), and
/// far below 2^24, past which [`GroundQuery::sample`]'s `f32` cell maths
/// would round past the last sample.
const MAX_SIDE: u32 = 1 << 16;

#[derive(Debug, thiserror::Error)]
pub enum GroundLoadError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("decode error: {0}")]
    Decode(#[from] rmp_serde::decode::Error),
    #[error("invalid heightfield: {0}")]
    Invalid(String),
}

/// The server's reading of a [`GroundHeightfield`]: loading and checking
/// the sidecar, and the height under a point.
/// The sidecar's path is the crate's `GroundHeightfield::sidecar_path`.
pub trait GroundQuery: Sized {
    fn load(path: &Path) -> Result<Self, GroundLoadError>;
    /// The sidecar's bytes, decoded and checked as [`Self::load`] does.
    fn from_bytes(bytes: &[u8]) -> Result<Self, GroundLoadError>;
    fn validate(&self) -> Result<(), GroundLoadError>;
    /// Bilinearly interpolated ground height in metres. Positions outside
    /// the grid clamp to its edge so the surface is continuous everywhere;
    /// the exporter pads the grid well past the track so this only matters
    /// for a car that has left the world entirely.
    fn sample(&self, x: f32, y: f32) -> f32;
}

#[inline]
fn height_at_cell(field: &GroundHeightfield, col: usize, row: usize) -> f32 {
    field.heights_cm[row * field.cols as usize + col] as f32 * 0.01
}

impl GroundQuery for GroundHeightfield {
    fn load(path: &Path) -> Result<Self, GroundLoadError> {
        <Self as GroundQuery>::from_bytes(&std::fs::read(path)?)
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, GroundLoadError> {
        let field: Self = rmp_serde::from_slice(bytes)?;
        field.validate()?;
        Ok(field)
    }

    fn validate(&self) -> Result<(), GroundLoadError> {
        if self.version != GROUND_SIDECAR_VERSION {
            return Err(GroundLoadError::Invalid(format!(
                "unsupported version {}",
                self.version
            )));
        }
        if self.cols < 2 || self.rows < 2 {
            return Err(GroundLoadError::Invalid("grid smaller than 2x2".into()));
        }
        if self.cols > MAX_SIDE || self.rows > MAX_SIDE {
            return Err(GroundLoadError::Invalid(format!(
                "a {}x{} grid is past {MAX_SIDE} samples a side",
                self.cols, self.rows
            )));
        }
        if !(self.cell_m.is_finite() && self.cell_m > 0.0) {
            return Err(GroundLoadError::Invalid(
                "cell size must be positive".into(),
            ));
        }
        let in_world = |v: f32| v.abs() <= MAX_COORD_M;
        if !(in_world(self.origin_x) && in_world(self.origin_y)) {
            return Err(GroundLoadError::Invalid(format!(
                "origin ({}, {}) is not within {MAX_COORD_M} m",
                self.origin_x, self.origin_y
            )));
        }
        let expected = self.cols as usize * self.rows as usize;
        if self.heights_cm.len() != expected {
            return Err(GroundLoadError::Invalid(format!(
                "{} samples for a {}x{} grid",
                self.heights_cm.len(),
                self.cols,
                self.rows
            )));
        }
        Ok(())
    }

    fn sample(&self, x: f32, y: f32) -> f32 {
        let max_col = (self.cols - 1) as f32;
        let max_row = (self.rows - 1) as f32;
        let fx = ((x - self.origin_x) / self.cell_m).clamp(0.0, max_col);
        let fy = ((y - self.origin_y) / self.cell_m).clamp(0.0, max_row);
        let c0 = fx.floor().min(max_col - 1.0) as usize;
        let r0 = fy.floor().min(max_row - 1.0) as usize;
        let tx = fx - c0 as f32;
        let ty = fy - r0 as f32;
        let h00 = height_at_cell(self, c0, r0);
        let h10 = height_at_cell(self, c0 + 1, r0);
        let h01 = height_at_cell(self, c0, r0 + 1);
        let h11 = height_at_cell(self, c0 + 1, r0 + 1);
        let top = h00 + (h10 - h00) * tx;
        let bottom = h01 + (h11 - h01) * tx;
        top + (bottom - top) * ty
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field() -> GroundHeightfield {
        GroundHeightfield {
            version: 1,
            origin_x: -10.0,
            origin_y: -10.0,
            cell_m: 10.0,
            cols: 3,
            rows: 2,
            // row 0: 0 m, 1 m, 2 m ; row 1: 10 m, 11 m, 12 m
            heights_cm: vec![0, 100, 200, 1000, 1100, 1200],
        }
    }

    #[test]
    fn samples_bilinearly() {
        let f = field();
        assert!((f.sample(-10.0, -10.0) - 0.0).abs() < 1e-5);
        assert!((f.sample(0.0, -10.0) - 1.0).abs() < 1e-5);
        assert!((f.sample(-5.0, -10.0) - 0.5).abs() < 1e-5);
        assert!((f.sample(-5.0, -5.0) - 5.5).abs() < 1e-5);
        assert!((f.sample(10.0, 0.0) - 12.0).abs() < 1e-5);
    }

    #[test]
    fn clamps_outside_the_grid() {
        let f = field();
        assert!((f.sample(-100.0, -100.0) - 0.0).abs() < 1e-5);
        assert!((f.sample(100.0, 100.0) - 12.0).abs() < 1e-5);
    }

    #[test]
    fn rejects_mismatched_sizes() {
        let mut f = field();
        f.heights_cm.pop();
        assert!(f.validate().is_err());
    }

    #[test]
    fn rejects_grids_too_wide_and_origins_far_away() {
        // 2^24 + 1 columns would round past the last sample in `sample`.
        let mut f = field();
        f.cols = (1 << 24) + 1;
        assert!(f.validate().is_err());
        let mut f = field();
        f.origin_x = 1.0e12;
        assert!(f.validate().is_err());
        let mut f = field();
        f.origin_y = f32::NAN;
        assert!(f.validate().is_err());
        assert!(field().validate().is_ok());
    }

    #[test]
    fn sidecar_path_uses_the_track_stem() {
        let p = GroundHeightfield::sidecar_path(Path::new(
            "../apexsim-content/tracks/default/Monzarella/Monzarella.yaml",
        ));
        assert!(p.ends_with("Monzarella.ground.msgpack"));
    }

    #[test]
    fn msgpack_roundtrip_named() {
        let f = field();
        let bytes = rmp_serde::to_vec_named(&f).unwrap();
        let back: GroundHeightfield = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(f, back);
    }
}
