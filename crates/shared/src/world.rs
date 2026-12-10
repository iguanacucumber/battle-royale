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
    fn raycast(&self, origin: Vec3, dir: Vec3, max_dist: f32) -> Option<RayHit> {
        let d = dir.normalize_or_zero();
        if d == Vec3::ZERO || max_dist <= 0.0 {
            return None;
        }
        let vs = self.voxel_size();
        let inv = 1.0 / vs;
        let mut cell = IVec3::new(
            origin.x.mul_add(inv, origin.x.signum() * 0.0).floor() as i32,
            (origin.y * inv).floor() as i32,
            (origin.z * inv).floor() as i32,
        );
        // floor() above is exact in f32 for our coordinate ranges (< 2^20 cells).
        cell.x = (origin.x * inv).floor() as i32;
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
                (vs / d.x.abs())
            },
            if step.y == 0 {
                f32::INFINITY
            } else {
                (vs / d.y.abs())
            },
            if step.z == 0 {
                f32::INFINITY
            } else {
                (vs / d.z.abs())
            },
        );
        let frac = |o: f32, s: i32| -> f32 {
            let g = o * inv;
            if s > 0 {
                (g.floor() + 1.0 - g) * vs
            } else if s < 0 {
                (g - g.floor()) * vs
            } else {
                f32::INFINITY
            }
        };
        let mut t_max = Vec3::new(
            if step.x == 0 {
                f32::INFINITY
            } else {
                frac(origin.x, step.x) / d.x.abs().max(f32::MIN_POSITIVE)
            },
            if step.y == 0 {
                f32::INFINITY
            } else {
                frac(origin.y, step.y) / d.y.abs().max(f32::MIN_POSITIVE)
            },
            if step.z == 0 {
                f32::INFINITY
            } else {
                frac(origin.z, step.z) / d.z.abs().max(f32::MIN_POSITIVE)
            },
        );
        let mut dist = 0.0f32;
        let mut normal = Vec3::ZERO;
        for _ in 0..512 {
            if self.is_solid(cell) && dist > 0.0 {
                return Some(RayHit {
                    point: origin + d * dist,
                    normal,
                    dist,
                    voxel: cell,
                    palette: self.palette_at(cell),
                    no_grapple: self.is_no_grapple(cell),
                });
            }
            if t_max.x < t_max.y && t_max.x < t_max.z {
                cell.x += step.x;
                dist = t_max.x;
                t_max.x += t_delta.x;
                normal = Vec3::new(-step.x as f32, 0.0, 0.0);
            } else if t_max.y < t_max.z {
                cell.y += step.y;
                dist = t_max.y;
                t_max.y += t_delta.y;
                normal = Vec3::new(0.0, -step.y as f32, 0.0);
            } else {
                cell.z += step.z;
                dist = t_max.z;
                t_max.z += t_delta.z;
                normal = Vec3::new(0.0, 0.0, -step.z as f32);
            }
            if dist > max_dist {
                return None;
            }
        }
        None
    }

    /// World size of one voxel cell in metres. Grids override; mocks default
    /// to the plan's 0.25 m world voxel.
    fn voxel_size(&self) -> f32 {
        crate::voxel::VOXEL_SIZE
    }

    /// Highest solid surface Y (world metres) directly under `pos` xz,
    /// searching down from `from_y`. None if nothing within 4 m.
    /// Used for ground probes/step-up. Default: scan voxels.
    fn ground_height(&self, xz: Vec3, from_y: f32) -> Option<f32> {
        let vs = self.voxel_size();
        let cx = (xz.x / vs).floor() as i32;
        let cz = (xz.z / vs).floor() as i32;
        let top = (from_y / vs).ceil() as i32;
        // Highest solid surface strictly below from_y (scan down).
        let mut best: Option<f32> = None;
        for y in (top - 64)..top {
            if self.is_solid(IVec3::new(cx, y, cz)) {
                best = Some((y + 1) as f32 * vs);
            }
        }
        best
    }
}
