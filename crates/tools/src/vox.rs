//! MagicaVoxel `.vox` importer (map milestone 0B): `.vox` bytes -> [`VoxModel`]
//! -> [`VoxelGrid`] + dump, for offline map building.
//!
//! Format (from the MagicaVoxel spec, implemented from first principles;
//! std-only, no external crates):
//! - Header: magic `"VOX "` (4 bytes) + version `i32` little-endian.
//! - Then a sequence of chunks. Chunk layout: 4-byte ASCII id,
//!   `content_len: i32` LE, `children_len: i32` LE, `content_len` bytes of
//!   content, then `children_len` bytes holding nested chunks.
//! - `MAIN` wraps the model: a `SIZE` chunk (x, y, z as `i32` LE) and an
//!   `XYZI` chunk (`num_voxels: i32` LE, then per voxel `x, y, z, color_index`
//!   as `u8`s). A top-level `RGBA` chunk (256 x RGBA `u8`s = 1024 bytes)
//!   carries the palette.
//!
//! Robustness: `.vox` files are external data. Every length is checked
//! (negative lengths, lengths past end of input, arithmetic overflow) and
//! reported as a typed [`VoxError`]; this module never panics on malformed
//! input. Slices are only taken after bounds checks pass.
//!
//! ASSUMPTIONS (verify against a real MagicaVoxel export if in doubt):
//! - Accepted versions are 150 and 200 only; anything else is
//!   [`VoxError::UnsupportedVersion`] rather than a guess at the layout.
//! - `RGBA` entries are stored verbatim, indexed by file order:
//!   `palette[i]` is the i-th RGBA entry. No +/-1 index remapping is applied
//!   (some indexed formats treat palette index 0 specially / 1-based --
//!   here the renderer-side agent embeds `VoxModel::palette` as-is and can
//!   adjust at meshing time; grid ids are the raw `.vox` indices regardless).
//! - Multi-model files: only the FIRST `SIZE`/`XYZI` pair wins; later pairs
//!   are ignored (v1, documented limitation).
//! - `RGBA` is normally a top-level sibling of `MAIN`, but one inside
//!   `MAIN` is also honoured, and `SIZE`/`XYZI` at top level (no `MAIN`)
//!   are tolerated as a fallback.
//! - Unknown chunk ids are skipped, but their declared lengths must still
//!   fit inside the input.
//! - Duplicate voxel coordinates: all entries stay in `VoxModel::voxels`
//!   (file order); in the grid the LAST one wins (sequential `set`).
//! - A voxel outside `SIZE` bounds rejects the whole file with
//!   [`VoxError::VoxelOutOfBounds`] (chosen over clipping: silent clipping
//!   would hide corrupt exporter files).

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use glam::IVec3;
use shared::voxel::VoxelGrid;

/// Maximum accepted voxel count of a model (`256^3`). Guards `SIZE` chunks
/// that declare absurd dimensions from forcing giant allocations in
/// [`to_grid`]; real single-model `.vox` scenes are far below this.
pub const MAX_GRID_VOXELS: u64 = 1 << 24;

/// Header size of the dump written by the CLI: 3 x `i32` LE grid dims.
pub const DUMP_HEADER_BYTES: usize = 3 * 4;

/// One voxel as stored in an `XYZI` chunk, in `.vox` coordinates
/// (z-up in the source model; see [`to_grid`] for the axis mapping).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Voxel {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    /// Raw `.vox` palette index, kept verbatim (0 = empty in the grid).
    pub color: u8,
}

/// A parsed `.vox` model: the first model in the file (see module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoxModel {
    /// Model size in `.vox` axis order `[x, y, z]`.
    pub size: [u32; 3],
    /// Voxels in file order (duplicates and color-0 entries kept as-is).
    pub voxels: Vec<Voxel>,
    /// 256 RGBA palette entries. From the `RGBA` chunk when present;
    /// otherwise a documented default: entry 0 = `[0, 0, 0, 0]`
    /// (transparent black), entry `i > 0` = grey `[i, i, i, 255]`.
    pub palette: [[u8; 4]; 256],
    /// True when `palette` came from an `RGBA` chunk, false for the default.
    pub palette_from_rgba_chunk: bool,
}

/// Typed parse failures. Parsing external data must error, never panic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoxError {
    /// First 4 bytes were not `"VOX "`.
    BadMagic,
    /// Header version is not one of the supported versions (150, 200).
    UnsupportedVersion(i32),
    /// Input ended before a declared structure was complete.
    Truncated,
    /// A required chunk (`"SIZE"` / `"XYZI"`) was never found.
    MissingChunk(&'static str),
    /// A declared length was negative or internally inconsistent.
    /// The payload names where (e.g. `"chunk header"`, `"XYZI numVoxels"`).
    InvalidLength(&'static str),
    /// `SIZE` was negative, or so large it exceeds [`MAX_GRID_VOXELS`].
    InvalidSize,
    /// A voxel coordinate lies outside `SIZE` (`.vox` coords, rejected).
    VoxelOutOfBounds { x: u32, y: u32, z: u32 },
}

impl fmt::Display for VoxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VoxError::BadMagic => write!(f, "bad magic: expected \"VOX \""),
            VoxError::UnsupportedVersion(v) => {
                write!(f, "unsupported .vox version {v} (expected 150 or 200)")
            }
            VoxError::Truncated => write!(f, "truncated .vox data"),
            VoxError::MissingChunk(name) => write!(f, "missing required chunk {name}"),
            VoxError::InvalidLength(ctx) => write!(f, "invalid length in {ctx}"),
            VoxError::InvalidSize => write!(f, "invalid SIZE chunk (negative or too large)"),
            VoxError::VoxelOutOfBounds { x, y, z } => {
                write!(f, "voxel ({x}, {y}, {z}) outside SIZE bounds")
            }
        }
    }
}

impl std::error::Error for VoxError {}

/// One chunk header + payload slices borrowed from the input.
struct Chunk<'a> {
    id: [u8; 4],
    content: &'a [u8],
    children: &'a [u8],
}

fn i32_le(bytes: &[u8]) -> Result<i32, VoxError> {
    let s = bytes.get(0..4).ok_or(VoxError::Truncated)?;
    let arr: [u8; 4] = s.try_into().map_err(|_| VoxError::Truncated)?;
    Ok(i32::from_le_bytes(arr))
}

/// Read the chunk at `offset`; returns the chunk and the offset just past it,
/// or `Ok(None)` when `offset` is exactly at end of input. All length maths
/// is checked: negative lengths are [`VoxError::InvalidLength`], anything
/// running past the input is [`VoxError::Truncated`].
fn read_chunk<'a>(bytes: &'a [u8], offset: usize) -> Result<Option<(Chunk<'a>, usize)>, VoxError> {
    if offset == bytes.len() {
        return Ok(None);
    }
    if offset > bytes.len() {
        return Err(VoxError::Truncated);
    }
    let header_end = offset
        .checked_add(12)
        .ok_or(VoxError::Truncated)?;
    let header = bytes.get(offset..header_end).ok_or(VoxError::Truncated)?;
    let mut id = [0u8; 4];
    id.copy_from_slice(
        header
            .get(0..4)
            .ok_or(VoxError::Truncated)?,
    );
    let content_len = i32_le(header.get(4..8).ok_or(VoxError::Truncated)?)?;
    let children_len = i32_le(header.get(8..12).ok_or(VoxError::Truncated)?)?;
    if content_len < 0 || children_len < 0 {
        return Err(VoxError::InvalidLength("chunk header"));
    }
    let content_start = header_end;
    let content_end = content_start
        .checked_add(usize::try_from(content_len).map_err(|_| VoxError::Truncated)?)
        .ok_or(VoxError::Truncated)?;
    let children_end = content_end
        .checked_add(usize::try_from(children_len).map_err(|_| VoxError::Truncated)?)
        .ok_or(VoxError::Truncated)?;
    let content = bytes
        .get(content_start..content_end)
        .ok_or(VoxError::Truncated)?;
    let children = bytes
        .get(content_end..children_end)
        .ok_or(VoxError::Truncated)?;
    Ok(Some((
        Chunk {
            id,
            content,
            children,
        },
        children_end,
    )))
}

/// Parse `.vox` bytes into a [`VoxModel`]. See the module docs for the
/// format handling and assumptions. Never panics on malformed input.
pub fn parse_vox(bytes: &[u8]) -> Result<VoxModel, VoxError> {
    // Header: magic + version (8 bytes).
    let magic = bytes.get(0..4).ok_or(VoxError::Truncated)?;
    if magic != b"VOX " {
        return Err(VoxError::BadMagic);
    }
    let version = i32_le(bytes.get(4..8).ok_or(VoxError::Truncated)?)?;
    if version != 150 && version != 200 {
        return Err(VoxError::UnsupportedVersion(version));
    }

    let mut size_content: Option<&[u8]> = None;
    let mut xyzi_content: Option<&[u8]> = None;
    let mut rgba_content: Option<&[u8]> = None;

    // Top-level chunk walk.
    let mut offset = 8usize;
    while let Some((chunk, next)) = read_chunk(bytes, offset)? {
        offset = next;
        if chunk.id == *b"MAIN" {
            // Model chunks live in MAIN's children. First SIZE/XYZI wins.
            let mut child_offset = 0usize;
            while let Some((child, child_next)) = read_chunk(chunk.children, child_offset)? {
                child_offset = child_next;
                if child.id == *b"SIZE" && size_content.is_none() {
                    size_content = Some(child.content);
                } else if child.id == *b"XYZI" && xyzi_content.is_none() {
                    xyzi_content = Some(child.content);
                } else if child.id == *b"RGBA" && rgba_content.is_none() {
                    rgba_content = Some(child.content);
                }
                // Unknown children (PACK, MATT, TMAT, ...) are skipped;
                // read_chunk already validated their lengths.
            }
        } else if chunk.id == *b"RGBA" && rgba_content.is_none() {
            rgba_content = Some(chunk.content);
        } else if chunk.id == *b"SIZE" && size_content.is_none() {
            // Tolerated fallback for MAIN-less files (see module docs).
            size_content = Some(chunk.content);
        } else if chunk.id == *b"XYZI" && xyzi_content.is_none() {
            xyzi_content = Some(chunk.content);
        }
        // All other top-level chunks are ignored.
    }

    // SIZE: 3 x i32 LE.
    let size_bytes = size_content.ok_or(VoxError::MissingChunk("SIZE"))?;
    if size_bytes.len() < 12 {
        return Err(VoxError::Truncated);
    }
    let mut size = [0u32; 3];
    for (i, slot) in size.iter_mut().enumerate() {
        let v = i32_le(
            size_bytes
                .get(i * 4..i * 4 + 4)
                .ok_or(VoxError::Truncated)?,
        )?;
        if v < 0 {
            return Err(VoxError::InvalidSize);
        }
        *slot = u32::try_from(v).map_err(|_| VoxError::InvalidSize)?;
    }
    // Guard against absurd declared sizes before anything allocates.
    let mut product: u64 = 1;
    for &d in &size {
        if u64::from(d) > MAX_GRID_VOXELS {
            return Err(VoxError::InvalidSize);
        }
        product = product
            .checked_mul(u64::from(d))
            .ok_or(VoxError::InvalidSize)?;
    }
    if product > MAX_GRID_VOXELS {
        return Err(VoxError::InvalidSize);
    }

    // XYZI: num_voxels i32 LE, then 4 bytes per voxel (x, y, z, color_index).
    let xyzi = xyzi_content.ok_or(VoxError::MissingChunk("XYZI"))?;
    if xyzi.len() < 4 {
        return Err(VoxError::Truncated);
    }
    let num_voxels = i32_le(xyzi.get(0..4).ok_or(VoxError::Truncated)?)?;
    if num_voxels < 0 {
        return Err(VoxError::InvalidLength("XYZI numVoxels"));
    }
    let num_voxels = usize::try_from(num_voxels).map_err(|_| VoxError::Truncated)?;
    let expected = 4usize
        .checked_add(num_voxels.checked_mul(4).ok_or(VoxError::Truncated)?)
        .ok_or(VoxError::Truncated)?;
    if xyzi.len() < expected {
        return Err(VoxError::Truncated);
    }
    // `expected <= xyzi.len()` bounds this allocation by the input size.
    let mut voxels = Vec::with_capacity(num_voxels);
    for i in 0..num_voxels {
        let rec = xyzi
            .get(4 + i * 4..4 + i * 4 + 4)
            .ok_or(VoxError::Truncated)?;
        let voxel = Voxel {
            x: u32::from(rec[0]),
            y: u32::from(rec[1]),
            z: u32::from(rec[2]),
            color: rec[3],
        };
        if voxel.x >= size[0] || voxel.y >= size[1] || voxel.z >= size[2] {
            return Err(VoxelOutOfBounds {
                x: voxel.x,
                y: voxel.y,
                z: voxel.z,
            });
        }
        voxels.push(voxel);
    }

    // Palette: RGBA chunk verbatim, else the documented default greys.
    let (palette, palette_from_rgba_chunk) = match rgba_content {
        Some(rgba) => {
            if rgba.len() < 1024 {
                return Err(VoxError::Truncated);
            }
            let mut palette = [[0u8; 4]; 256];
            for (i, entry) in palette.iter_mut().enumerate() {
                let rec = rgba
                    .get(i * 4..i * 4 + 4)
                    .ok_or(VoxError::Truncated)?;
                entry.copy_from_slice(rec);
            }
            (palette, true)
        }
        None => (default_palette(), false),
    };

    Ok(VoxModel {
        size,
        voxels,
        palette,
        palette_from_rgba_chunk,
    })
}

/// Default palette when a file has no `RGBA` chunk: entry 0 transparent
/// black, entry `i > 0` the grey `[i, i, i, 255]`.
fn default_palette() -> [[u8; 4]; 256] {
    let mut palette = [[0u8; 4]; 256];
    for (i, entry) in palette.iter_mut().enumerate().skip(1) {
        let g = u8::try_from(i).unwrap_or(255);
        *entry = [g, g, g, 255];
    }
    palette
}

/// Convert a parsed model to the game's y-up [`VoxelGrid`].
///
/// Axis mapping: MagicaVoxel is z-up, `VoxelGrid` is y-up, so a `.vox`
/// voxel `(x, y, z)` lands at grid `(x, z, y)` and the grid dims are
/// `(size.x, size.z, size.y)`. The `.vox` color index is kept verbatim as
/// the grid palette id (1..=255); color 0 stays empty. The RGBA palette is
/// NOT part of `VoxelGrid`: callers embed `model.palette` alongside the
/// grid (e.g. the format/meshing agent) so palette id `i` resolves to
/// `model.palette[i as usize]`.
///
/// Models produced by [`parse_vox`] always convert cleanly. A hand-built
/// model whose size exceeds [`MAX_GRID_VOXELS`] yields an empty grid
/// instead of panicking (defensive; the signature cannot return `Result`).
pub fn to_grid(model: &VoxModel) -> VoxelGrid {
    let dims64 = [
        i64::from(model.size[0]),
        i64::from(model.size[2]),
        i64::from(model.size[1]),
    ];
    let mut product: i64 = 1;
    for &d in &dims64 {
        match product.checked_mul(d) {
            Some(p) => product = p,
            None => return VoxelGrid::empty(IVec3::ZERO),
        }
    }
    if dims64.iter().any(|&d| d < 0 || d > i64::try_from(MAX_GRID_VOXELS).unwrap_or(i64::MAX))
        || product < 0
        || product > i64::try_from(MAX_GRID_VOXELS).unwrap_or(i64::MAX)
    {
        return VoxelGrid::empty(IVec3::ZERO);
    }
    let dims = IVec3::new(
        i32::try_from(dims64[0]).unwrap_or(0),
        i32::try_from(dims64[1]).unwrap_or(0),
        i32::try_from(dims64[2]).unwrap_or(0),
    );
    let mut grid = VoxelGrid::empty(dims);
    for v in &model.voxels {
        if v.color == 0 {
            continue; // color 0 stays empty (see docs above)
        }
        // Axis swap: grid (x, y, z) = (vox.x, vox.z, vox.y).
        let gx = i32::try_from(v.x).unwrap_or(-1);
        let gy = i32::try_from(v.z).unwrap_or(-1);
        let gz = i32::try_from(v.y).unwrap_or(-1);
        grid.set(IVec3::new(gx, gy, gz), v.color);
    }
    grid
}

/// Serialize a grid to the CLI dump format:
/// dims (3 x `i32` LE, grid order x/y/z after axis mapping), then the voxel
/// bytes in `VoxelGrid` row-major order (`x + y*dims.x + z*dims.x*dims.y`),
/// then one `no_grapple` byte per voxel (1 = no-grapple, 0 = grappleable),
/// same order. Total length is `12 + 2 * voxel_count` for a well-formed
/// grid. No palette is included; embed `VoxModel::palette` separately.
pub fn dump_bytes(grid: &VoxelGrid) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        DUMP_HEADER_BYTES + grid.voxels.len() + grid.no_grapple.len(),
    );
    for d in [grid.dims.x, grid.dims.y, grid.dims.z] {
        out.extend_from_slice(&d.to_le_bytes());
    }
    out.extend_from_slice(&grid.voxels);
    for &ng in &grid.no_grapple {
        out.push(u8::from(ng));
    }
    out
}

/// Write [`dump_bytes`] for `grid` to `path`.
pub fn write_dump(grid: &VoxelGrid, path: &Path) -> std::io::Result<()> {
    std::fs::write(path, dump_bytes(grid))
}

/// CLI entry for `vox <file.vox> [out.dump]`. `args` is the full argv
/// (`args[1]` is `"vox"`). Returns the process exit code: 0 ok, 1 read or
/// parse/write failure, 2 usage error. Prints stats always on success:
/// `.vox` size, grid dims, voxel counts, distinct palette ids (excluding
/// color 0), and palette source (`RGBA chunk` vs the default greys).
pub fn run(args: &[String]) -> i32 {
    let Some(path) = args.get(2) else {
        eprintln!("usage: vox <file.vox> [out.dump]");
        return 2;
    };
    if args.get(4).is_some() {
        eprintln!("usage: vox <file.vox> [out.dump]");
        return 2;
    }
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("vox: cannot read {path}: {e}");
            return 1;
        }
    };
    let model = match parse_vox(&bytes) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("vox: {path}: {e}");
            return 1;
        }
    };
    let grid = to_grid(&model);
    let distinct: BTreeSet<u8> = model
        .voxels
        .iter()
        .map(|v| v.color)
        .filter(|&c| c != 0)
        .collect();
    let non_empty = grid.voxels.iter().filter(|&&c| c != 0).count();
    println!("vox: {path}");
    println!(
        "  model size (vox x,y,z): {}x{}x{}",
        model.size[0], model.size[1], model.size[2]
    );
    println!(
        "  grid dims (x,y,z): {}x{}x{}",
        grid.dims.x, grid.dims.y, grid.dims.z
    );
    println!(
        "  voxels: {} in model, {non_empty} non-empty in grid",
        model.voxels.len()
    );
    println!(
        "  distinct palette ids: {} (excluding 0)",
        distinct.len()
    );
    if model.palette_from_rgba_chunk {
        println!("  palette source: RGBA chunk");
    } else {
        println!("  palette source: default greys (no RGBA chunk)");
    }
    if let Some(out) = args.get(3) {
        match write_dump(&grid, Path::new(out)) {
            Ok(()) => {
                println!("  wrote dump: {out} ({} bytes)", dump_bytes(&grid).len());
            }
            Err(e) => {
                eprintln!("vox: cannot write {out}: {e}");
                return 1;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- synthetic .vox builder (no downloaded files, per asset policy) ----

    fn chunk(id: &str, content: &[u8], children: &[u8]) -> Vec<u8> {
        assert_eq!(id.len(), 4, "chunk ids are 4 bytes");
        let mut out = Vec::new();
        out.extend_from_slice(id.as_bytes());
        out.extend_from_slice(&(content.len() as i32).to_le_bytes());
        out.extend_from_slice(&(children.len() as i32).to_le_bytes());
        out.extend_from_slice(content);
        out.extend_from_slice(children);
        out
    }

    fn size_chunk(x: i32, y: i32, z: i32) -> Vec<u8> {
        let mut content = Vec::new();
        for v in [x, y, z] {
            content.extend_from_slice(&v.to_le_bytes());
        }
        chunk("SIZE", &content, &[])
    }

    fn xyzi_chunk(voxels: &[(u8, u8, u8, u8)]) -> Vec<u8> {
        let mut content = Vec::new();
        content.extend_from_slice(&(voxels.len() as i32).to_le_bytes());
        for &(x, y, z, c) in voxels {
            content.extend_from_slice(&[x, y, z, c]);
        }
        chunk("XYZI", &content, &[])
    }

    fn rgba_chunk(entries: &[(usize, [u8; 4])]) -> Vec<u8> {
        let mut content = vec![0u8; 1024];
        for &(i, rgba) in entries {
            content[i * 4..i * 4 + 4].copy_from_slice(&rgba);
        }
        chunk("RGBA", &content, &[])
    }

    /// Wrap `main_children` in a MAIN chunk with the given version,
    /// followed by any extra top-level chunks.
    fn vox_file(version: i32, main_children: &[u8], top_level_extra: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"VOX ");
        out.extend_from_slice(&version.to_le_bytes());
        out.extend_from_slice(&chunk("MAIN", &[], main_children));
        out.extend_from_slice(top_level_extra);
        out
    }

    fn one_voxel_file() -> Vec<u8> {
        let mut children = size_chunk(2, 2, 2);
        children.extend_from_slice(&xyzi_chunk(&[(1, 1, 1, 7)]));
        vox_file(150, &children, &[])
    }

    #[test]
    fn one_voxel_parses_and_converts() {
        let model = parse_vox(&one_voxel_file()).expect("valid 1-voxel file");
        assert_eq!(model.size, [2, 2, 2]);
        assert_eq!(
            model.voxels,
            vec![Voxel {
                x: 1,
                y: 1,
                z: 1,
                color: 7
            }]
        );
        assert!(!model.palette_from_rgba_chunk);

        let grid = to_grid(&model);
        assert_eq!(grid.dims, IVec3::new(2, 2, 2));
        assert_eq!(grid.get(IVec3::new(1, 1, 1)), 7);
        assert_eq!(grid.voxels.iter().filter(|&&c| c != 0).count(), 1);
    }

    #[test]
    fn axis_mapping_swaps_y_and_z() {
        // Asymmetric model so a wrong mapping is visible:
        // vox size (x=4, y=5, z=6), single voxel at vox (1, 2, 3).
        let mut children = size_chunk(4, 5, 6);
        children.extend_from_slice(&xyzi_chunk(&[(1, 2, 3, 9)]));
        let bytes = vox_file(200, &children, &[]);
        let model = parse_vox(&bytes).expect("valid file");
        assert_eq!(model.size, [4, 5, 6]);

        let grid = to_grid(&model);
        // Grid dims = (vox.x, vox.z, vox.y); voxel lands at grid (1, 3, 2).
        assert_eq!(grid.dims, IVec3::new(4, 6, 5));
        assert_eq!(grid.get(IVec3::new(1, 3, 2)), 9);
        assert_eq!(grid.get(IVec3::new(1, 2, 3)), 0, "un-swapped cell must be empty");
    }

    #[test]
    fn rgba_chunk_palette_is_read_back_verbatim() {
        let rgba = rgba_chunk(&[(5, [10, 20, 30, 40]), (255, [1, 2, 3, 4])]);
        let mut children = size_chunk(1, 1, 1);
        children.extend_from_slice(&xyzi_chunk(&[(0, 0, 0, 5)]));
        let bytes = vox_file(150, &children, &rgba);
        let model = parse_vox(&bytes).expect("valid file");
        assert!(model.palette_from_rgba_chunk);
        assert_eq!(model.palette[5], [10, 20, 30, 40]);
        assert_eq!(model.palette[255], [1, 2, 3, 4]);
        assert_eq!(model.palette[0], [0, 0, 0, 0]);
    }

    #[test]
    fn default_palette_without_rgba_chunk() {
        let model = parse_vox(&one_voxel_file()).expect("valid file");
        assert!(!model.palette_from_rgba_chunk);
        assert_eq!(model.palette[0], [0, 0, 0, 0]);
        assert_eq!(model.palette[1], [1, 1, 1, 255]);
        assert_eq!(model.palette[200], [200, 200, 200, 255]);
    }

    #[test]
    fn bad_magic_is_rejected() {
        let mut bytes = one_voxel_file();
        bytes[0] = b'N';
        assert_eq!(parse_vox(&bytes), Err(VoxError::BadMagic));
        assert_eq!(parse_vox(b"NOPE12345678"), Err(VoxError::BadMagic));
    }

    #[test]
    fn unsupported_version_is_rejected() {
        let mut children = size_chunk(1, 1, 1);
        children.extend_from_slice(&xyzi_chunk(&[]));
        let bytes = vox_file(999, &children, &[]);
        assert_eq!(parse_vox(&bytes), Err(VoxError::UnsupportedVersion(999)));
    }

    #[test]
    fn truncated_inputs_error_without_panic() {
        // Empty and header-fragment inputs.
        assert_eq!(parse_vox(&[]), Err(VoxError::Truncated));
        assert_eq!(parse_vox(b"VOX "), Err(VoxError::Truncated));
        assert_eq!(parse_vox(b"VOX \x96\x00"), Err(VoxError::Truncated));
        // Header only: no chunks at all -> missing SIZE, not a panic.
        let header_only = b"VOX \x96\x00\x00\x00";
        assert_eq!(parse_vox(header_only), Err(VoxError::MissingChunk("SIZE")));
        // File cut mid-chunk.
        let full = one_voxel_file();
        let cut = &full[..full.len() - 3];
        assert!(matches!(parse_vox(cut), Err(VoxError::Truncated)));
        // XYZI claims 4 voxels but carries only 1 record.
        let mut content = Vec::new();
        content.extend_from_slice(&4i32.to_le_bytes());
        content.extend_from_slice(&[0, 0, 0, 1]);
        let mut children = size_chunk(2, 2, 2);
        children.extend_from_slice(&chunk("XYZI", &content, &[]));
        let bytes = vox_file(150, &children, &[]);
        assert_eq!(parse_vox(&bytes), Err(VoxError::Truncated));
        // SIZE chunk shorter than 12 bytes.
        let mut children = chunk("SIZE", &[1, 0, 0, 0], &[]);
        children.extend_from_slice(&xyzi_chunk(&[]));
        let bytes = vox_file(150, &children, &[]);
        assert_eq!(parse_vox(&bytes), Err(VoxError::Truncated));
    }

    #[test]
    fn declared_length_too_big_errors_without_panic() {
        // Chunk header declares content_len = i32::MAX on a tiny file.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"VOX ");
        bytes.extend_from_slice(&150i32.to_le_bytes());
        bytes.extend_from_slice(b"MAIN");
        bytes.extend_from_slice(&i32::MAX.to_le_bytes());
        bytes.extend_from_slice(&0i32.to_le_bytes());
        bytes.extend_from_slice(b"tiny");
        assert_eq!(parse_vox(&bytes), Err(VoxError::Truncated));
    }

    #[test]
    fn negative_chunk_length_errors_without_panic() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"VOX ");
        bytes.extend_from_slice(&150i32.to_le_bytes());
        bytes.extend_from_slice(b"MAIN");
        bytes.extend_from_slice(&(-1i32).to_le_bytes());
        bytes.extend_from_slice(&0i32.to_le_bytes());
        assert_eq!(
            parse_vox(&bytes),
            Err(VoxError::InvalidLength("chunk header"))
        );
    }

    #[test]
    fn voxel_outside_size_is_rejected_not_clipped() {
        // size 2x2x2, voxel at vox x=2 (one past the end).
        let mut children = size_chunk(2, 2, 2);
        children.extend_from_slice(&xyzi_chunk(&[(2, 0, 0, 1)]));
        let bytes = vox_file(150, &children, &[]);
        assert_eq!(
            parse_vox(&bytes),
            Err(VoxError::VoxelOutOfBounds { x: 2, y: 0, z: 0 })
        );
        // Also out of bounds on the z axis.
        let mut children = size_chunk(2, 2, 2);
        children.extend_from_slice(&xyzi_chunk(&[(0, 0, 5, 1)]));
        let bytes = vox_file(150, &children, &[]);
        assert_eq!(
            parse_vox(&bytes),
            Err(VoxError::VoxelOutOfBounds { x: 0, y: 0, z: 5 })
        );
    }

    #[test]
    fn missing_chunks_are_reported() {
        // MAIN with no children at all.
        let bytes = vox_file(150, &[], &[]);
        assert_eq!(parse_vox(&bytes), Err(VoxError::MissingChunk("SIZE")));
        // SIZE present, XYZI absent.
        let bytes = vox_file(150, &size_chunk(1, 1, 1), &[]);
        assert_eq!(parse_vox(&bytes), Err(VoxError::MissingChunk("XYZI")));
    }

    #[test]
    fn negative_size_is_rejected() {
        let mut children = size_chunk(-1, 2, 2);
        children.extend_from_slice(&xyzi_chunk(&[]));
        let bytes = vox_file(150, &children, &[]);
        assert_eq!(parse_vox(&bytes), Err(VoxError::InvalidSize));
    }

    #[test]
    fn color_zero_stays_empty_and_duplicates_last_wins() {
        let mut children = size_chunk(2, 2, 2);
        children.extend_from_slice(&xyzi_chunk(&[
            (0, 0, 0, 0), // color 0: kept in model, empty in grid
            (1, 1, 1, 3),
            (1, 1, 1, 4), // duplicate coordinate: last wins in grid
        ]));
        let bytes = vox_file(150, &children, &[]);
        let model = parse_vox(&bytes).expect("valid file");
        assert_eq!(model.voxels.len(), 3);
        let grid = to_grid(&model);
        assert_eq!(grid.get(IVec3::new(0, 0, 0)), 0);
        assert_eq!(grid.get(IVec3::new(1, 1, 1)), 4);
    }

    #[test]
    fn first_model_wins_in_multi_model_file() {
        let mut children = size_chunk(1, 1, 1);
        children.extend_from_slice(&xyzi_chunk(&[(0, 0, 0, 11)]));
        children.extend_from_slice(&size_chunk(3, 3, 3));
        children.extend_from_slice(&xyzi_chunk(&[(2, 2, 2, 22)]));
        let bytes = vox_file(150, &children, &[]);
        let model = parse_vox(&bytes).expect("valid file");
        assert_eq!(model.size, [1, 1, 1]);
        assert_eq!(model.voxels.len(), 1);
        assert_eq!(model.voxels[0].color, 11);
    }

    #[test]
    fn unknown_chunks_are_skipped() {
        // Unknown chunk before MAIN, unknown chunk inside MAIN.
        let mut children = chunk("TMAT", b"whatever", b"");
        children.extend_from_slice(&size_chunk(1, 1, 1));
        children.extend_from_slice(&xyzi_chunk(&[(0, 0, 0, 8)]));
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"VOX ");
        bytes.extend_from_slice(&150i32.to_le_bytes());
        bytes.extend_from_slice(&chunk("PACK", &1i32.to_le_bytes(), &[]));
        bytes.extend_from_slice(&vox_file(150, &children, &[])[8..]);
        let model = parse_vox(&bytes).expect("unknown chunks tolerated");
        assert_eq!(model.voxels[0].color, 8);
    }

    #[test]
    fn dump_bytes_layout_is_dims_then_voxels_then_no_grapple() {
        let model = parse_vox(&one_voxel_file()).expect("valid file");
        let mut grid = to_grid(&model); // dims 2x2x2 after mapping, voxel at (1,1,1)
        grid.set_no_grapple(IVec3::new(1, 1, 1), true);
        let dump = dump_bytes(&grid);
        assert_eq!(dump.len(), DUMP_HEADER_BYTES + 2 * 8);
        // Header: dims as 3 x i32 LE.
        assert_eq!(&dump[0..4], &2i32.to_le_bytes());
        assert_eq!(&dump[4..8], &2i32.to_le_bytes());
        assert_eq!(&dump[8..12], &2i32.to_le_bytes());
        // Voxel (1,1,1) is row-major index 1 + 1*2 + 1*4 = 7.
        assert_eq!(dump[12 + 7], 7);
        assert_eq!(dump[12..12 + 8].iter().filter(|&&c| c != 0).count(), 1);
        // no_grapple block mirrors the same order.
        let ng = &dump[12 + 8..];
        assert_eq!(ng[7], 1);
        assert_eq!(ng.iter().filter(|&&b| b != 0).count(), 1);
    }

    #[test]
    fn xyzi_before_size_still_parses() {
        // Chunk order inside MAIN is not assumed: SIZE may follow XYZI.
        let mut children = xyzi_chunk(&[(0, 0, 0, 6)]);
        children.extend_from_slice(&size_chunk(1, 1, 1));
        let bytes = vox_file(150, &children, &[]);
        let model = parse_vox(&bytes).expect("valid file");
        assert_eq!(model.size, [1, 1, 1]);
        assert_eq!(model.voxels[0].color, 6);
    }
}
