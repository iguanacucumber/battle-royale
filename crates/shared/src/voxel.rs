//! Static voxel map: `CHUNK_SIZE^3` chunks, palette-indexed voxels.
//! The grid IS the collision world (plan ART STYLE). No runtime editing in v1.

use crate::world::WorldQuery;
use glam::{IVec3, Vec3};

pub const VOXEL_SIZE: f32 = 0.25;
pub const CHUNK_SIZE: i32 = 32;

#[derive(Debug, Clone, PartialEq)]
pub struct VoxelGrid {
    /// Grid dimensions in voxels.
    pub dims: IVec3,
    /// Palette indices, row-major x + y*dims.x + z*dims.x*dims.y. 0 = empty.
    pub voxels: Vec<u8>,
    /// Voxels tagged NoGrapple (bitset parallel to voxels, 1 = no-grapple).
    pub no_grapple: Vec<bool>,
}

impl VoxelGrid {
    pub fn empty(dims: IVec3) -> Self {
        let n = (dims.x.max(0) * dims.y.max(0) * dims.z.max(0)) as usize;
        Self {
            dims,
            voxels: vec![0; n],
            no_grapple: vec![false; n],
        }
    }
    fn idx(&self, v: IVec3) -> Option<usize> {
        if v.x < 0
            || v.y < 0
            || v.z < 0
            || v.x >= self.dims.x
            || v.y >= self.dims.y
            || v.z >= self.dims.z
        {
            return None;
        }
        Some((v.x + v.y * self.dims.x + v.z * self.dims.x * self.dims.y) as usize)
    }
    pub fn get(&self, v: IVec3) -> u8 {
        self.idx(v).map(|i| self.voxels[i]).unwrap_or(0)
    }
    pub fn set(&mut self, v: IVec3, palette: u8) {
        if let Some(i) = self.idx(v) {
            self.voxels[i] = palette;
        }
    }
    pub fn set_no_grapple(&mut self, v: IVec3, val: bool) {
        if let Some(i) = self.idx(v) {
            self.no_grapple[i] = val;
        }
    }
    pub fn world_to_voxel(p: Vec3) -> IVec3 {
        IVec3::new(
            (p.x / VOXEL_SIZE).floor() as i32,
            (p.y / VOXEL_SIZE).floor() as i32,
            (p.z / VOXEL_SIZE).floor() as i32,
        )
    }
    /// Fill an axis-aligned box in voxel coords with a palette id.
    pub fn fill_box(&mut self, min: IVec3, max: IVec3, palette: u8) {
        for z in min.z..=max.z {
            for y in min.y..=max.y {
                for x in min.x..=max.x {
                    self.set(IVec3::new(x, y, z), palette);
                }
            }
        }
    }
}

impl WorldQuery for VoxelGrid {
    fn is_solid(&self, voxel: IVec3) -> bool {
        if voxel.y < 0 {
            return true;
        } // floor of the world
        self.get(voxel) != 0
    }
    fn is_no_grapple(&self, voxel: IVec3) -> bool {
        self.idx(voxel).map(|i| self.no_grapple[i]).unwrap_or(false)
    }
    fn palette_at(&self, voxel: IVec3) -> u8 {
        self.get(voxel)
    }
    fn voxel_size(&self) -> f32 {
        VOXEL_SIZE
    }
}
