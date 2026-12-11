//! Collision queries the simulation needs from the world.
//! Implemented on the voxel grid in production; tests implement a mock.
//! `step()` may only touch the world through this trait (plan ARCHITECTURE).

use glam::{IVec3, Vec3};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RayHit {
    pub point: Vec3,
    pub normal: Vec3,
    pub dist: f32,
    pub voxel: IVec3,
    /// Palette id of the hit voxel (0 = empty, never returned).
    pub palette: u8,
    pub no_grapple: bool,
}

/// Tolerance (metres) used when comparing a surface height with a probe
/// height, so a probe sitting exactly on a voxel face (within float noise)
/// counts as being *on* that face rather than just below it.
const SURFACE_EPS: f32 = 1e-4;

pub trait WorldQuery {
    /// Is the voxel cell at grid coords solid (palette != 0 and not a
    /// designated pass-through)? Out of bounds = solid below y=0, empty above.
    fn is_solid(&self, voxel: IVec3) -> bool;
    /// Voxel tagged NoGrapple (grapple anchors forbidden).
    fn is_no_grapple(&self, voxel: IVec3) -> bool {
        let _ = voxel;
        false
    }
    /// Palette id at grid coords, 0 = empty.
    fn palette_at(&self, voxel: IVec3) -> u8 {
        if self.is_solid(voxel) { 1 } else { 0 }
    }

    /// Amanatides & Woo DDA raycast on the voxel grid. `dir` need not be
    /// normalized; `max_dist` is in world units along normalized dir.
    /// Default implementation works for any is_solid grid (voxel size from
    /// `voxel_size()`), so mocks get correct rays for free.
    ///
    /// Semantics (pinned by the tests in this file):
    /// - If the origin cell itself is solid, the ray hits it at distance 0
    ///   with a zero normal (there is no entry face). Callers such as grapple
    ///   validation offset the eye out of the surface, so this only happens
    ///   for a penetrated origin, where reporting a hit is the safe answer.
    /// - An origin exactly on a voxel boundary facing the neighbouring cell
    ///   hits that neighbour at distance 0 (the boundary is crossed
    ///   immediately); the neighbour is *not* skipped.
    /// - Exact diagonal ties (two `t_max` equal) step X before Y before Z,
    ///   one axis at a time, so both side cells at a corner are checked
    ///   before the diagonal cell. A ray passing exactly through a corner
    ///   point is measure-zero in gameplay; the choice is deterministic.
    /// - A hit whose entry distance exceeds `max_dist` is not reported:
    ///   the ray returns `None` as soon as the next boundary crossing is
    ///   beyond `max_dist`.
    fn raycast(&self, origin: Vec3, dir: Vec3, max_dist: f32) -> Option<RayHit> {
        let d = dir.normalize_or_zero();
        if d == Vec3::ZERO || max_dist <= 0.0 || max_dist.is_nan() {
            return None;
        }
        let vs = self.voxel_size();
        if vs <= 0.0 || !vs.is_finite() {
            return None;
        }
        let inv = 1.0 / vs;
        let mut cell = IVec3::new(
            (origin.x * inv).floor() as i32,
            (origin.y * inv).floor() as i32,
            (origin.z * inv).floor() as i32,
        );
        // Origin already inside a solid cell: hit at distance 0.
        if self.is_solid(cell) {
            return Some(RayHit {
                point: origin,
                normal: Vec3::ZERO,
                dist: 0.0,
                voxel: cell,
                palette: self.palette_at(cell),
                no_grapple: self.is_no_grapple(cell),
            });
        }
        let step = IVec3::new(
            if d.x > 0.0 {
                1
            } else if d.x < 0.0 {
                -1
            } else {
                0
            },
            if d.y > 0.0 {
                1
            } else if d.y < 0.0 {
                -1
            } else {
                0
            },
            if d.z > 0.0 {
                1
            } else if d.z < 0.0 {
                -1
            } else {
                0
            },
        );
        let t_delta = Vec3::new(
            if step.x == 0 {
                f32::INFINITY
            } else {
                vs / d.x.abs()
            },
            if step.y == 0 {
                f32::INFINITY
            } else {
                vs / d.y.abs()
            },
            if step.z == 0 {
                f32::INFINITY
            } else {
                vs / d.z.abs()
            },
        );
        // Distance along the ray to the first boundary on each axis.
        // step > 0: fraction of the current cell still ahead of the origin.
        // step < 0: fraction already behind the cell's low face; an origin
        // exactly on a boundary yields 0 (cross immediately).
        let first_boundary = |o: f32, s: i32| -> f32 {
            let g = o * inv;
            let frac = if s > 0 {
                g.floor() + 1.0 - g
            } else if s < 0 {
                g - g.floor()
            } else {
                return f32::INFINITY;
            };
            // g.floor()+1-g can round to 0..=1; clamp tiny negatives.
            frac.max(0.0) * vs
        };
        let mut t_max = Vec3::new(
            first_boundary(origin.x, step.x) / d.x.abs().max(f32::MIN_POSITIVE),
            first_boundary(origin.y, step.y) / d.y.abs().max(f32::MIN_POSITIVE),
            first_boundary(origin.z, step.z) / d.z.abs().max(f32::MIN_POSITIVE),
        );
        // Step budget: a ray can cross at most ~3 cells per voxel of travel
        // (one per axis); the old fixed 512 truncated long hitscan rays.
        let budget = ((max_dist * inv).ceil() * 3.0) as usize;
        let max_steps = budget.saturating_add(16).min(1_000_000);
        for _ in 0..max_steps {
            // Smallest t_max wins; ties resolve X, then Y, then Z.
            let (axis, dist) = if t_max.x <= t_max.y && t_max.x <= t_max.z {
                (0, t_max.x)
            } else if t_max.y <= t_max.z {
                (1, t_max.y)
            } else {
                (2, t_max.z)
            };
            if dist > max_dist {
                return None;
            }
            let normal = match axis {
                0 => {
                    cell.x += step.x;
                    t_max.x += t_delta.x;
                    Vec3::new(-step.x as f32, 0.0, 0.0)
                }
                1 => {
                    cell.y += step.y;
                    t_max.y += t_delta.y;
                    Vec3::new(0.0, -step.y as f32, 0.0)
                }
                _ => {
                    cell.z += step.z;
                    t_max.z += t_delta.z;
                    Vec3::new(0.0, 0.0, -step.z as f32)
                }
            };
            if self.is_solid(cell) {
                return Some(RayHit {
                    point: origin + d * dist,
                    normal,
                    dist,
                    voxel: cell,
                    palette: self.palette_at(cell),
                    no_grapple: self.is_no_grapple(cell),
                });
            }
        }
        None
    }

    /// True when nothing solid blocks the straight segment `from -> to`
    /// before reaching `to` (within one voxel of slack, for targets at a
    /// cell centre vs its face). No hit within the segment counts as
    /// clear; a zero-length segment is trivially clear. Grapple-range /
    /// distance limiting is the caller's job (check `to - from` first).
    /// A segment beginning inside a solid voxel hits at distance 0 in
    /// the DDA and therefore reads blocked.
    /// Slack is clamped to 0 for non-positive/non-finite voxel sizes so
    /// a degenerate mock cannot turn the comparison inside-out.
    fn has_line_of_sight(&self, from: Vec3, to: Vec3) -> bool {
        let delta = to - from;
        let dist = delta.length();
        if dist == 0.0 || !dist.is_finite() {
            return dist == 0.0;
        }
        let vs = self.voxel_size();
        let slack = if vs.is_finite() && vs > 0.0 { vs } else { 0.0 };
        match self.raycast(from, delta, dist) {
            Some(hit) => hit.dist >= dist - slack,
            None => true,
        }
    }

    /// World size of one voxel cell in metres. Grids override; mocks default
    /// to the plan's 0.25 m world voxel.
    fn voxel_size(&self) -> f32 {
        crate::voxel::VOXEL_SIZE
    }

    /// Highest solid surface Y (world metres) directly under `pos` xz,
    /// searching down from `from_y`. None if nothing within 4 m.
    /// Used for ground probes/step-up. Default: scan voxels.
    ///
    /// Semantics (pinned by tests): the returned surface top is the highest
    /// solid-voxel top that is **at or below** `from_y` (within
    /// `SURFACE_EPS`). A voxel whose top lies *above* `from_y` never counts,
    /// even when `from_y` is inside that voxel — the scan starts at the
    /// voxel below the one containing `from_y` and walks down at most 4 m.
    /// For a continuous solid column this means an interior voxel top below
    /// `from_y` can be returned; callers needing a true ledge surface must
    /// check that the voxel above the returned top is empty (movement does).
    fn ground_height(&self, xz: Vec3, from_y: f32) -> Option<f32> {
        let vs = self.voxel_size();
        if vs <= 0.0
            || !vs.is_finite()
            || !from_y.is_finite()
            || !xz.x.is_finite()
            || !xz.z.is_finite()
        {
            return None;
        }
        let cx = (xz.x / vs).floor() as i32;
        let cz = (xz.z / vs).floor() as i32;
        // First candidate: voxel containing from_y (its top is above
        // from_y and gets skipped), then straight down, at most 4 m.
        // i64 y (clamped per-cell to i32) mirrors ground_height_within:
        // saturating casts for absurd from_y cannot overflow i32 here.
        let mut y = (from_y / vs).floor() as i64;
        let limit = from_y - 4.0 - SURFACE_EPS;
        loop {
            let cy = y.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            let top = (cy as f32 + 1.0) * vs;
            if top < limit {
                return None;
            }
            if top <= from_y + SURFACE_EPS && self.is_solid(IVec3::new(cx, cy, cz)) {
                return Some(top);
            }
            if y <= i32::MIN as i64 {
                return None;
            }
            y -= 1;
        }
    }

    /// Like [`WorldQuery::ground_height`] (same at-or-below-`from_y`
    /// semantics, including `SURFACE_EPS`), but searches down at most
    /// `max_down_m` metres instead of the fixed 4 m: no surface with top
    /// below `from_y - max_down_m - SURFACE_EPS` is considered, so a
    /// surface exactly `max_down_m` below `from_y` still counts.
    /// `max_down_m <= 0` or NaN yields `None`; `f32::INFINITY` searches
    /// until a solid voxel is found (or the bottom of the i32 cell
    /// range). Additive default method: existing impls inherit it, and
    /// `ground_height` keeps its upstream 4 m behaviour unchanged.
    fn ground_height_within(&self, xz: Vec3, from_y: f32, max_down_m: f32) -> Option<f32> {
        let vs = self.voxel_size();
        if vs <= 0.0
            || !vs.is_finite()
            || !from_y.is_finite()
            || !xz.x.is_finite()
            || !xz.z.is_finite()
            || max_down_m.is_nan()
            || max_down_m <= 0.0
        {
            return None;
        }
        let cx = (xz.x / vs).floor() as i32;
        let cz = (xz.z / vs).floor() as i32;
        // Same scan as ground_height, with 4.0 replaced by max_down_m.
        // i64 y (clamped per-cell to i32) only guards the unbounded
        // (+inf range) case against i32 underflow; normal ranges are
        // identical to ground_height's.
        let limit = from_y - max_down_m - SURFACE_EPS;
        let mut y = (from_y / vs).floor() as i64;
        loop {
            let cy = y.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            let top = (cy as f32 + 1.0) * vs;
            if top < limit {
                return None;
            }
            if top <= from_y + SURFACE_EPS && self.is_solid(IVec3::new(cx, cy, cz)) {
                return Some(top);
            }
            if y <= i32::MIN as i64 {
                return None;
            }
            y -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voxel::VoxelGrid;

    /// 80x40x80 voxels (20 m x 10 m x 20 m), empty except what a test adds.
    fn world() -> VoxelGrid {
        VoxelGrid::empty(IVec3::new(80, 40, 80))
    }

    fn cell_centre(c: IVec3) -> Vec3 {
        Vec3::new(
            (c.x as f32 + 0.5) * VOXEL,
            (c.y as f32 + 0.5) * VOXEL,
            (c.z as f32 + 0.5) * VOXEL,
        )
    }
    const VOXEL: f32 = 0.25;

    #[test]
    fn line_of_sight_clear_blocked_and_degenerate() {
        let origin = cell_centre(IVec3::new(20, 20, 20));
        let far = cell_centre(IVec3::new(30, 20, 20));
        let mut w = world();
        assert!(w.has_line_of_sight(origin, far));
        assert!(w.has_line_of_sight(origin, origin));
        assert!(!w.has_line_of_sight(origin, Vec3::NAN));
        // Wall voxel midway blocks the far point...
        w.set(IVec3::new(24, 20, 20), 1);
        assert!(!w.has_line_of_sight(origin, far));
        // ...but the wall cell centre itself is reachable (face hit is
        // within one voxel of the centre distance).
        assert!(w.has_line_of_sight(origin, cell_centre(IVec3::new(24, 20, 20))));
        // Origin inside a solid cell: the DDA hits at distance 0, so
        // the segment reads blocked even leaving through empty space.
        let mut inside = world();
        inside.set(IVec3::new(20, 20, 20), 1);
        assert!(!inside.has_line_of_sight(origin, cell_centre(IVec3::new(30, 20, 20))));
        // Zero-length segment inside the solid is trivially clear
        // (early return before any raycast).
        assert!(inside.has_line_of_sight(origin, origin));
        // Non-finite origins read blocked (segment length is NaN/inf,
        // failing the finiteness guard before any raycast).
        assert!(!inside.has_line_of_sight(Vec3::NAN, origin));
        assert!(!inside.has_line_of_sight(Vec3::new(f32::INFINITY, 0.0, 0.0), origin));
    }

    #[test]
    fn axis_rays_hit_with_correct_voxel_dist_and_normal() {
        // centre row/col cell (20,20,20); one solid neighbour per direction.
        let centre = IVec3::new(20, 20, 20);
        let origin = cell_centre(centre);
        let cases: [(IVec3, Vec3, Vec3); 6] = [
            (IVec3::new(24, 20, 20), Vec3::X, Vec3::new(-1.0, 0.0, 0.0)),
            (
                IVec3::new(16, 20, 20),
                Vec3::NEG_X,
                Vec3::new(1.0, 0.0, 0.0),
            ),
            (IVec3::new(20, 24, 20), Vec3::Y, Vec3::new(0.0, -1.0, 0.0)),
            (
                IVec3::new(20, 16, 20),
                Vec3::NEG_Y,
                Vec3::new(0.0, 1.0, 0.0),
            ),
            (IVec3::new(20, 20, 24), Vec3::Z, Vec3::new(0.0, 0.0, -1.0)),
            (
                IVec3::new(20, 20, 16),
                Vec3::NEG_Z,
                Vec3::new(0.0, 0.0, 1.0),
            ),
        ];
        for (target, dir, normal) in cases {
            let mut w = world();
            w.set(target, 3);
            // Entry face is 3.5 cells from the centre cell centre minus half
            // a cell: centre->target centre = 4 cells, face is 0.5 closer.
            let expected = 3.5 * VOXEL;
            let hit = w
                .raycast(origin, dir, 10.0)
                .unwrap_or_else(|| panic!("no hit toward {target:?}"));
            assert_eq!(hit.voxel, target, "dir {dir:?}");
            assert_eq!(hit.normal, normal, "dir {dir:?}");
            assert!(
                (hit.dist - expected).abs() < 1e-4,
                "dir {dir:?} dist {}",
                hit.dist
            );
            assert_eq!(hit.palette, 3);
            assert!(!hit.no_grapple);
        }
    }

    #[test]
    fn diagonal_ray_hits_diagonal_voxel() {
        let mut w = world();
        w.set(IVec3::new(25, 25, 20), 5);
        let origin = cell_centre(IVec3::new(20, 20, 20));
        let hit = w
            .raycast(origin, Vec3::new(1.0, 1.0, 0.0), 10.0)
            .expect("diagonal hit");
        assert_eq!(hit.voxel, IVec3::new(25, 25, 20));
        // Enters the target cell at its corner (1.25,1.25) in cell units:
        // from centre (20.5,20.5) cells to (21..25 boundary at 25) = 4.5
        // cells along each axis => dist = 4.5 * VOXEL * sqrt(2).
        let expected = 4.5 * VOXEL * std::f32::consts::SQRT_2;
        assert!(
            (hit.dist - expected).abs() < 1e-3,
            "dist {} want {expected}",
            hit.dist
        );
    }

    #[test]
    fn diagonal_corner_tie_steps_x_before_y() {
        // Exact 45-degree ray: t_max ties resolve X before Y, one axis
        // at a time, so at corner (25,25) the ray enters the X-side
        // cell (25,24) first (hit normal -X) and never enters the
        // Y-side cell (24,25).
        let origin = cell_centre(IVec3::new(20, 20, 20));
        let dir = Vec3::new(1.0, 1.0, 0.0);
        let mut w = world();
        w.set(IVec3::new(25, 24, 20), 5);
        let hit = w.raycast(origin, dir, 10.0).expect("x-side corner hit");
        assert_eq!(hit.voxel, IVec3::new(25, 24, 20));
        assert_eq!(hit.normal, Vec3::new(-1.0, 0.0, 0.0));
        let expected = 4.5 * VOXEL * std::f32::consts::SQRT_2;
        assert!((hit.dist - expected).abs() < 1e-3, "dist {}", hit.dist);

        let mut w2 = world();
        w2.set(IVec3::new(24, 25, 20), 5);
        assert!(w2.raycast(origin, dir, 10.0).is_none());
    }

    #[test]
    fn origin_adjacent_and_on_boundary() {
        let mut w = world();
        w.set(IVec3::new(24, 20, 20), 2);
        // 1 cm in front of the +x face of cell 24 (face at x = 24*0.25 = 6.0).
        let origin = Vec3::new(
            6.0 - 0.01,
            cell_centre(IVec3::new(20, 20, 20)).y,
            cell_centre(IVec3::new(20, 20, 20)).z,
        );
        let hit = w.raycast(origin, Vec3::X, 5.0).expect("adjacent hit");
        assert_eq!(hit.voxel, IVec3::new(24, 20, 20));
        assert!((hit.dist - 0.01).abs() < 0.002, "dist {}", hit.dist);

        // Origin exactly on the boundary (x=6.0), facing -x into a solid
        // neighbour cell 23: must hit at distance 0, not tunnel through.
        let mut w2 = world();
        w2.set(IVec3::new(23, 20, 20), 4);
        let w = &w2;
        let on_face = Vec3::new(6.0, origin.y, origin.z);
        let hit = w.raycast(on_face, Vec3::NEG_X, 5.0).expect("boundary hit");
        assert_eq!(hit.voxel, IVec3::new(23, 20, 20));
        assert!(hit.dist.abs() < 1e-4, "dist {}", hit.dist);
    }

    #[test]
    fn origin_inside_solid_hits_at_zero() {
        let mut w = world();
        w.set(IVec3::new(20, 20, 20), 7);
        let hit = w
            .raycast(cell_centre(IVec3::new(20, 20, 20)), Vec3::X, 5.0)
            .expect("inside hit");
        assert_eq!(hit.dist, 0.0);
        assert_eq!(hit.voxel, IVec3::new(20, 20, 20));
        assert_eq!(hit.normal, Vec3::ZERO);
    }

    #[test]
    fn raycast_passes_through_water_to_solid_bed_below() {
        // Water is not solid (VoxelGrid::is_solid excludes
        // WATER_PALETTE_ID), so the DDA enters the water cell at
        // (20, 20, 20) without hitting it and continues through the
        // empty gap at y=19 to the solid bed at (20, 18, 20).
        let mut w = world();
        w.set(IVec3::new(20, 20, 20), crate::voxel::WATER_PALETTE_ID);
        w.set(IVec3::new(20, 18, 20), 7);
        assert!(!w.is_solid(IVec3::new(20, 20, 20)));
        assert!(w.is_solid(IVec3::new(20, 18, 20)));

        let origin = cell_centre(IVec3::new(20, 24, 20));
        let hit = w
            .raycast(origin, Vec3::NEG_Y, 10.0)
            .expect("ray through water hits bed");
        assert_eq!(hit.voxel, IVec3::new(20, 18, 20));
        assert_eq!(hit.palette, 7);
        assert_eq!(hit.normal, Vec3::new(0.0, 1.0, 0.0));
        // Bed top face is at (18 + 1) * VOXEL = 4.75; origin.y is
        // (24.5) * VOXEL = 6.125, so dist = 6.125 - 4.75 = 1.375.
        let expected = origin.y - 4.75;
        assert!(
            (hit.dist - expected).abs() < 1e-4,
            "dist {} want {expected}",
            hit.dist
        );
        assert!(
            (hit.point.y - 4.75).abs() < 1e-4,
            "point {:?} want y=4.75",
            hit.point
        );
        assert!(!hit.no_grapple);
    }

    #[test]
    fn raycast_passes_through_water_to_solid_sideways() {
        // Horizontal rotation of the vertical case above: same water
        // exclusion, same 1.375 distance to the solid's entry face.
        let mut w = world();
        w.set(IVec3::new(20, 20, 20), crate::voxel::WATER_PALETTE_ID);
        w.set(IVec3::new(18, 20, 20), 7);
        assert!(!w.is_solid(IVec3::new(20, 20, 20)));
        assert!(w.is_solid(IVec3::new(18, 20, 20)));

        let origin = cell_centre(IVec3::new(24, 20, 20));
        let hit = w
            .raycast(origin, Vec3::NEG_X, 10.0)
            .expect("ray through water hits solid");
        assert_eq!(hit.voxel, IVec3::new(18, 20, 20));
        assert_eq!(hit.palette, 7);
        assert_eq!(hit.normal, Vec3::new(1.0, 0.0, 0.0));
        // Entry face is at (18 + 1) * VOXEL = 4.75; origin.x is
        // (24.5) * VOXEL = 6.125, so dist = 6.125 - 4.75 = 1.375.
        let expected = origin.x - 4.75;
        assert!(
            (hit.dist - expected).abs() < 1e-4,
            "dist {} want {expected}",
            hit.dist
        );
        assert!(
            (hit.point.x - 4.75).abs() < 1e-4,
            "point {:?} want x=4.75",
            hit.point
        );
        assert!(!hit.no_grapple);
    }

    #[test]
    fn raycast_from_inside_water_has_no_zero_hit() {
        // Origin inside a water voxel: is_solid(water)==false, so
        // the origin-inside-solid dist-0 hit does not fire; the ray
        // passes through and hits the bed solid 0.375 m below.
        let mut w = world();
        w.set(IVec3::new(20, 20, 20), crate::voxel::WATER_PALETTE_ID);
        w.set(IVec3::new(20, 18, 20), 7);
        assert!(!w.is_solid(IVec3::new(20, 20, 20)));
        assert!(w.is_solid(IVec3::new(20, 18, 20)));

        let origin = cell_centre(IVec3::new(20, 20, 20));
        let hit = w
            .raycast(origin, Vec3::NEG_Y, 10.0)
            .expect("ray from water hits bed");
        assert_eq!(hit.voxel, IVec3::new(20, 18, 20));
        assert_eq!(hit.palette, 7);
        assert_eq!(hit.normal, Vec3::new(0.0, 1.0, 0.0));
        // Origin y = 20.5*VOXEL = 5.125; bed entry face at
        // (18+1)*VOXEL = 4.75, so dist = 0.375 (no dist-0 hit).
        let expected = origin.y - 4.75;
        assert!(
            (hit.dist - expected).abs() < 1e-4,
            "dist {} want {expected}",
            hit.dist
        );
        assert!(
            (hit.point.y - 4.75).abs() < 1e-4,
            "point {:?} want y=4.75",
            hit.point
        );
        assert!(!hit.no_grapple);
    }

    #[test]
    fn raycast_origin_inside_solid_hits_at_zero() {
        // Origin cell itself solid: immediate dist-0 hit at the
        // origin point with zero normal and the cell's palette /
        // no-grapple flag, regardless of ray direction.
        let mut w = world();
        w.set(IVec3::new(20, 20, 20), 9);
        w.set_no_grapple(IVec3::new(20, 20, 20), true);
        let origin = cell_centre(IVec3::new(20, 20, 20));
        let hit = w
            .raycast(origin, Vec3::NEG_Y, 10.0)
            .expect("origin inside solid hits at zero");
        assert_eq!(hit.voxel, IVec3::new(20, 20, 20));
        assert_eq!(hit.palette, 9);
        assert!(hit.no_grapple);
        assert_eq!(hit.dist, 0.0);
        assert_eq!(hit.point, origin);
        assert_eq!(hit.normal, Vec3::ZERO);
    }

    #[test]
    fn max_dist_cut() {
        let mut w = world();
        w.set(IVec3::new(40, 20, 20), 1); // face at x=10.0, origin centre x=5.125
        let origin = cell_centre(IVec3::new(20, 20, 20));
        assert!(w.raycast(origin, Vec3::X, 2.0).is_none());
        let hit = w.raycast(origin, Vec3::X, 6.0).expect("in-range hit");
        assert!(
            (hit.dist - (10.0 - origin.x)).abs() < 1e-4,
            "dist {}",
            hit.dist
        );
        // Exactly at the boundary distance counts as in range.
        assert!(w.raycast(origin, Vec3::X, hit.dist).is_some());
    }

    #[test]
    fn no_grapple_flag_and_palette_reported() {
        let mut w = world();
        w.set(IVec3::new(24, 20, 20), 8);
        w.set_no_grapple(IVec3::new(24, 20, 20), true);
        let origin = cell_centre(IVec3::new(20, 20, 20));
        let hit = w.raycast(origin, Vec3::X, 10.0).expect("hit");
        assert!(hit.no_grapple);
        assert_eq!(hit.palette, 8);
    }

    #[test]
    fn miss_returns_none() {
        let w = world();
        let origin = cell_centre(IVec3::new(20, 20, 20));
        assert!(w.raycast(origin, Vec3::Y, 10.0).is_none());
        assert!(w.raycast(origin, Vec3::ZERO, 10.0).is_none());
        assert!(w.raycast(origin, Vec3::X, 0.0).is_none());
        // Guard branches: negative/NaN range and NaN direction
        // (normalize_or_zero collapses NaN to ZERO) all miss.
        assert!(w.raycast(origin, Vec3::X, -1.0).is_none());
        assert!(w.raycast(origin, Vec3::X, f32::NAN).is_none());
        assert!(w.raycast(origin, Vec3::NAN, 10.0).is_none());
        // Absurd range terminates via the 1M step budget instead of
        // scanning forever (empty +X lane in this world).
        assert!(w.raycast(origin, Vec3::X, 1e9).is_none());
    }

    #[test]
    fn ground_probes_reject_nonfinite_xz_and_extreme_y() {
        let w = world();
        assert_eq!(w.ground_height(Vec3::new(f32::NAN, 0.0, 0.0), 5.0), None);
        assert_eq!(
            w.ground_height(Vec3::new(0.0, 0.0, f32::INFINITY), 5.0),
            None
        );
        assert_eq!(
            w.ground_height_within(Vec3::new(f32::NEG_INFINITY, 0.0, 0.0), 5.0, 4.0),
            None
        );
        // Absurd finite from_y must not overflow/panic in the scan loop.
        assert_eq!(w.ground_height(Vec3::new(0.0, 0.0, 0.0), -1e30), None);
        assert_eq!(w.ground_height(Vec3::new(0.0, 0.0, 0.0), 1e30), None);
        // Huge-but-finite xz saturates the cell cast out of grid: the
        // probes scan the (empty) saturated column and miss fast.
        assert_eq!(w.ground_height(Vec3::new(1e30, 0.0, -1e30), 5.0), None);
        // With an unbounded range the out-of-grid column still finds
        // the implicit y<0 floor (WorldQuery::is_solid semantics).
        assert_eq!(
            w.ground_height_within(Vec3::new(1e30, 0.0, 1e30), 5.0, f32::INFINITY),
            Some(0.0)
        );
        assert_eq!(
            w.ground_height_within(Vec3::new(0.0, 0.0, 0.0), -1e30, 4.0),
            None
        );
    }

    #[test]
    fn ground_height_highest_below_semantics() {
        let mut w = world();
        // Floor top at y=1.0 (voxels 0..3).
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
        // Pedestal column at cell (10, *, 10): solid voxels 0..7 => top 2.0.
        w.fill_box(IVec3::new(10, 0, 10), IVec3::new(10, 7, 10), 5);

        // Above everything over the pedestal: its top, not the floor.
        let g = w
            .ground_height(Vec3::new(2.625, 0.0, 2.625), 5.0)
            .expect("pedestal top");
        assert!((g - 2.0).abs() < 1e-4, "g={g}");

        // Over plain floor.
        let g = w
            .ground_height(Vec3::new(5.125, 0.0, 5.125), 5.0)
            .expect("floor");
        assert!((g - 1.0).abs() < 1e-4, "g={g}");

        // Exactly on a surface returns that surface.
        let g = w
            .ground_height(Vec3::new(5.125, 0.0, 5.125), 1.0)
            .expect("on floor");
        assert!((g - 1.0).abs() < 1e-4, "g={g}");

        // from_y inside the top floor voxel (top 1.25 > from_y 1.1): the
        // surface above from_y must NOT be returned; highest below is 1.0.
        let g = w
            .ground_height(Vec3::new(5.125, 0.0, 5.125), 1.1)
            .expect("below from_y");
        assert!((g - 1.0).abs() < 1e-4, "g={g} must be <= 1.1");

        // Nothing within 4 m below from_y => None.
        assert!(
            w.ground_height(Vec3::new(5.125, 0.0, 5.125), 10.0)
                .is_none()
        );
    }
}

/// Tests for the additive `ground_height_within` default method.
/// (Upstream raycast / `ground_height` semantics are pinned by the
/// `tests` module above.)
#[cfg(test)]
mod ground_within_tests {
    use super::*;

    struct OnlySolids(Vec<IVec3>);

    impl WorldQuery for OnlySolids {
        fn is_solid(&self, voxel: IVec3) -> bool {
            self.0.contains(&voxel)
        }
    }

    fn column(xz_y: i32) -> OnlySolids {
        OnlySolids(vec![IVec3::new(2, xz_y, 2)])
    }

    #[test]
    fn within_finds_ground_beyond_4m_and_respects_range() {
        // Only solid is voxel y=0 (surface 0.25 m), ~19.75 m below from_y.
        let world = column(0);
        let xz = Vec3::new(0.625, 0.0, 0.625);
        assert_eq!(world.ground_height(xz, 20.0), None); // upstream 4 m scan
        assert_eq!(world.ground_height_within(xz, 20.0, 4.0), None);
        assert_eq!(world.ground_height_within(xz, 20.0, 32.0), Some(0.25));
        assert_eq!(world.ground_height_within(xz, 20.0, 0.0), None);
        assert_eq!(world.ground_height_within(xz, 20.0, -1.0), None);
        assert_eq!(world.ground_height_within(xz, 20.0, f32::NAN), None);

        // A surface exactly max_down_m below from_y counts (top 4.0 is
        // 16 m below 20.0); 15 m of range does not reach it.
        let world = column(15);
        assert_eq!(world.ground_height_within(xz, 20.0, 16.0), Some(4.0));
        assert_eq!(world.ground_height_within(xz, 20.0, 15.0), None);
        // Upstream ground_height caps at exactly 4 m: a surface
        // exactly 4 m below counts, one just beyond does not.
        assert_eq!(world.ground_height(xz, 8.0), Some(4.0));
        assert_eq!(world.ground_height(xz, 8.01), None);
    }

    #[test]
    fn within_at_or_below_semantics_match_ground_height() {
        // Only solid is voxel y=2 (surface 0.75 m, spans 0.5..0.75).
        let world = column(2);
        let xz = Vec3::new(0.625, 0.0, 0.625);
        // Exactly on the surface counts.
        assert_eq!(world.ground_height_within(xz, 0.75, 2.0), Some(0.75));
        // Zero drop yields None by contract (guard runs before the
        // scan), even when exactly on the surface.
        assert_eq!(world.ground_height_within(xz, 0.75, 0.0), None);
        // from_y inside the voxel: its top (0.75) is above from_y and
        // must not be returned; nothing solid below it either.
        assert_eq!(world.ground_height_within(xz, 0.6, 2.0), None);
        assert_eq!(world.ground_height(xz, 0.6), None);
    }
}
