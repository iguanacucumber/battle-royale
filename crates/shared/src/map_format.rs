//! Static map file format **BRMP v1** (`plan.md` ART STYLE / milestone 0B):
//! one palette (max 256 colors, index 0 reserved = empty), a whole voxel
//! grid stored row-major, a packed no-grapple bitset, and spawn/loot points.
//! Server and client load the *identical* bytes through [`decode_map`] /
//! [`load_map`]; this module is the single definition of that format.
//!
//! # Byte layout (v1)
//!
//! All integers are little-endian, no padding/alignment anywhere.
//! Variable-length sections are length-prefixed so every read can be
//! bounds-checked before allocating.
//!
//! | # | Field | Type | Notes |
//! |---|---|---|---|
//! | 1 | magic | 4 bytes ASCII `BRMP` | `0x42 0x52 0x4D 0x50` |
//! | 2 | format version | `u16` LE | currently [`MAP_FORMAT_VERSION`] = 1 |
//! | 3 | name length | `u32` LE | byte length of field 4 |
//! | 4 | name | UTF-8 bytes | map display name |
//! | 5 | dims | 3 x `i32` LE | x, y, z voxel counts, each `>= 0` |
//! | 6 | palette length | `u32` LE | entry count, `0..=256` |
//! | 7 | palette | `len * 4` bytes | RGBA per entry, in index order; index 0 is reserved empty (transparent by convention) |
//! | 8 | voxel count | `u64` LE | RLE-expanded voxel count; for a valid map equals `dims.x*dims.y*dims.z` |
//! | 9 | RLE byte length | `u32` LE | byte length of field 10 |
//! | 10 | voxel RLE runs | runs of 5 bytes | see below |
//! | 11 | no-grapple byte length | `u32` LE | `ceil(voxel_count / 8)` |
//! | 12 | no-grapple bits | `len` bytes | see below |
//! | 13 | spawn count | `u32` LE | point count |
//! | 14 | spawn points | `count * 12` bytes | 3 x `i32` LE per point, cm-quantized (below) |
//! | 15 | loot count | `u32` LE | point count (0 via [`MapData::from_grid`], which leaves loot empty) |
//! | 16 | loot points | `count * 12` bytes | same encoding as spawns |
//!
//! The file ends exactly after field 16. Trailing bytes are rejected
//! ([`MapFormatError::TrailingBytes`]).
//!
//! # Voxel RLE (field 10)
//!
//! A run is `(count: u32 LE, value: u8)` — 5 bytes. `value` is a palette
//! index (0 = empty). The expanded sequence is the voxel array in the same
//! row-major order as [`crate::VoxelGrid::voxels`]: index
//! `x + y*dims.x + z*dims.x*dims.y` (x fastest). A run of 300 identical
//! voxels is a single run (count crosses 256 freely; count is `u32`, not
//! `u8`). Canonical form required by the decoder (so that
//! `encode(decode(x)) == x` for valid `x`):
//!
//! - no zero counts, no overrun/underrun: run counts sum to exactly field 8;
//! - maximal runs: two adjacent runs must not carry the same value
//!   (the encoder never emits that; the decoder rejects it as
//!   [`MapFormatError::InvalidRle`]).
//!
//! # No-grapple bits (field 12)
//!
//! One bit per voxel, same row-major order. Voxel `i` is byte `i / 8`,
//! bit `i % 8` (LSB-first); bit set = no-grapple. Padding bits in the final
//! byte beyond `voxel_count` must be zero (decoder rejects non-zero padding
//! as [`MapFormatError::InvalidLength`]; canonical in-memory data — e.g.
//! from [`MapData::from_grid`] or decoding — has them zero, and
//! [`encode_map`] writes the packed bytes as stored).
//!
//! # Point quantization (fields 14, 16)
//!
//! Spawn/loot coordinates (metres) are stored as `i32` centimetres:
//! `round(coord * 100)`, decoded as `cm / 100`. Error is at most 5 mm per
//! component. Rust's saturating float-to-int cast applies, so a `NaN`
//! coordinate encodes as 0 and an out-of-range coordinate saturates.
//! Byte-exact `encode(decode(x)) == x` holds for quantized values whose
//! centimetre integer is exactly representable in `f32` — in practice any
//! real map coordinate (`|cm| < 2^24`, i.e. `|coord| < 167,772.16 m`).
//!
//! # Versioning & errors
//!
//! [`decode_map`] rejects any version other than 1 with
//! [`MapFormatError::UnsupportedVersion`]; incompatible layout changes must
//! bump the version, never reinterpret v1 bytes. Decoding never panics on
//! malformed/truncated input: every read is bounds-checked, length fields
//! are validated against the remaining input (and the palette cap) before
//! allocating, and the voxel buffer is allocated with `try_reserve_exact`
//! only after the RLE counts have been validated against `dims`.
//! Map files are untrusted-ish (the server loads them), so treat any
//! [`MapFormatError`] as "refuse this map", not as a crash.
//!
//! # Chunking note
//!
//! `plan.md` stores the world in 32x32x32 chunks (`CHUNK_SIZE`). v1 encodes
//! the whole grid in one RLE stream; chunking is a meshing/culling concern
//! layered on `dims` by the renderer, not a per-chunk record in this file.
//!
//! # Integration notes
//!
//! - `vox-import` / `mapgen` agents: build a [`MapData`] (or a
//!   [`crate::VoxelGrid`] + palette/spawns via [`MapData::from_grid`]) and
//!   call [`encode_map`] / [`save_map`]. Do not hand-roll writers — the RLE
//!   and padding rules above are enforced by the decoder.
//! - `from_grid` copies the palette as the full index table (index 0
//!   included) but forces entry 0 to `[0, 0, 0, 0]` and synthesizes it when
//!   the supplied palette is empty; `loot_points` starts empty there.
//! - [`encode_map`] is infallible by signature and assumes a valid
//!   [`MapData`] (see [`MapData::validate`]); e.g. a palette longer than
//!   256 encodes verbatim and is then rejected by [`decode_map`].
//!   [`save_map`] validates first and refuses to write such a file.
//! - Determinism check for shipping a map: `encode_map(&decode_map(bytes)?)
//!   == bytes`, and server/client can compare the file bytes (or a hash of
//!   them) to guarantee identical map data.

use crate::VoxelGrid;
use glam::IVec3;
use std::fmt;
use std::path::Path;

/// Magic bytes at the start of every BRMP file.
pub const MAP_MAGIC: [u8; 4] = *b"BRMP";
/// Current (and only) BRMP format version written by [`encode_map`].
pub const MAP_FORMAT_VERSION: u16 = 1;
/// Maximum palette entries, including the reserved empty index 0.
pub const MAX_PALETTE_COLORS: usize = 256;
/// Spawn/loot quantization: stored units per metre (centimetres).
pub const POINT_SCALE_PER_METRE: f32 = 100.0;

/// Errors returned by the BRMP codec, conversions and file helpers.
///
/// Decoding malformed input always lands here, never in a panic.
#[derive(Debug)]
pub enum MapFormatError {
    /// First 4 bytes are not `BRMP`.
    BadMagic,
    /// Format version other than [`MAP_FORMAT_VERSION`].
    UnsupportedVersion(u16),
    /// Input ended before a complete field/section could be read.
    Truncated,
    /// RLE section is malformed: byte length not a multiple of 5, a zero
    /// run count, adjacent runs with the same value, or run counts that
    /// overrun/underrun the voxel count implied by `dims`.
    InvalidRle,
    /// A stored length disagrees with `dims` (voxel count, no-grapple byte
    /// length, non-zero no-grapple padding bits, or a `dims` product that
    /// overflows `u64` / cannot be allocated).
    InvalidLength,
    /// Palette length above [`MAX_PALETTE_COLORS`]. Payload is the
    /// offending entry count.
    PaletteTooLarge(u32),
    /// A negative grid dimension. Payload is `[x, y, z]`.
    InvalidDims([i32; 3]),
    /// Map name is not valid UTF-8.
    InvalidUtf8,
    /// Extra bytes after the last expected field.
    TrailingBytes,
    /// [`MapData::to_grid`] / [`MapData::validate`]: `voxels` or the packed
    /// `no_grapple` length does not match `dims`.
    LengthMismatch,
    /// [`MapData::validate`]: a spawn/loot point has a non-finite coordinate.
    NonFinitePoint,
    /// Filesystem failure in [`load_map`] / [`save_map`].
    Io(std::io::Error),
}

impl PartialEq for MapFormatError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::BadMagic, Self::BadMagic) => true,
            (Self::UnsupportedVersion(a), Self::UnsupportedVersion(b)) => a == b,
            (Self::Truncated, Self::Truncated) => true,
            (Self::InvalidRle, Self::InvalidRle) => true,
            (Self::InvalidLength, Self::InvalidLength) => true,
            (Self::PaletteTooLarge(a), Self::PaletteTooLarge(b)) => a == b,
            (Self::InvalidDims(a), Self::InvalidDims(b)) => a == b,
            (Self::InvalidUtf8, Self::InvalidUtf8) => true,
            (Self::TrailingBytes, Self::TrailingBytes) => true,
            (Self::LengthMismatch, Self::LengthMismatch) => true,
            (Self::NonFinitePoint, Self::NonFinitePoint) => true,
            (Self::Io(a), Self::Io(b)) => {
                a.kind() == b.kind() && a.raw_os_error() == b.raw_os_error()
            }
            _ => false,
        }
    }
}

impl fmt::Display for MapFormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic => write!(f, "bad magic: not a BRMP map file"),
            Self::UnsupportedVersion(v) => {
                write!(
                    f,
                    "unsupported BRMP format version {v} (expected {MAP_FORMAT_VERSION})"
                )
            }
            Self::Truncated => write!(f, "truncated map file"),
            Self::InvalidRle => write!(f, "invalid voxel RLE stream"),
            Self::InvalidLength => write!(f, "invalid length field in map file"),
            Self::PaletteTooLarge(n) => {
                write!(f, "palette has {n} entries, max is {MAX_PALETTE_COLORS}")
            }
            Self::InvalidDims(d) => write!(f, "invalid map dimensions {d:?}"),
            Self::InvalidUtf8 => write!(f, "map name is not valid UTF-8"),
            Self::TrailingBytes => write!(f, "trailing bytes after end of map file"),
            Self::LengthMismatch => write!(f, "map field lengths do not match dims"),
            Self::NonFinitePoint => write!(f, "spawn/loot point has a non-finite coordinate"),
            Self::Io(e) => write!(f, "map file I/O error: {e}"),
        }
    }
}

impl std::error::Error for MapFormatError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for MapFormatError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// In-memory static map: `dims` voxel grid, palette-indexed, plus the
/// packed no-grapple bitset and spawn/loot points.
///
/// For a valid map, `voxels.len() == dims.x*dims.y*dims.z` (dims product)
/// and `no_grapple.len() == ceil(product / 8)`; see [`MapData::validate`].
#[derive(Debug, Clone, PartialEq)]
pub struct MapData {
    /// Map display name (UTF-8 in the file).
    pub name: String,
    /// Grid dimensions in voxels.
    pub dims: IVec3,
    /// RGBA color per palette index. Index 0 is reserved empty.
    /// At most [`MAX_PALETTE_COLORS`] entries.
    pub palette: Vec<[u8; 4]>,
    /// Palette indices, row-major `x + y*dims.x + z*dims.x*dims.y`. 0 = empty.
    pub voxels: Vec<u8>,
    /// Packed no-grapple bits, LSB-first per byte; voxel `i` is byte
    /// `i / 8`, bit `i % 8`. Length `ceil(voxels.len() / 8)` for a valid map.
    pub no_grapple: Vec<u8>,
    /// Spawn point positions in metres (cm-quantized in the file).
    pub spawn_points: Vec<[f32; 3]>,
    /// Loot point positions in metres. Empty in generated maps
    /// ([`MapData::from_grid`] leaves it empty); in `BR_MAP_FILE`
    /// mode a non-empty list is consumed by the server as the floor
    /// loot placement source (snapped to the grid surface, weapons
    /// cycled as for derived loot), falling back to grid-derived
    /// loot when empty.
    pub loot_points: Vec<[f32; 3]>,
}

impl MapData {
    /// Build from a [`VoxelGrid`] plus the palette table and spawn points.
    ///
    /// `palette` is the full index table including reserved index 0; entry 0
    /// is forced to `[0, 0, 0, 0]` (synthesized when `palette` is empty).
    /// `loot_points` starts empty. The grid is assumed well-formed
    /// (`voxels.len()` matches `dims`, `no_grapple` parallel to it); this
    /// constructor is infallible by signature, so use
    /// [`MapData::validate`] / [`save_map`] to check the result before
    /// writing, and keep `palette.len() <= 256`.
    pub fn from_grid(
        grid: &VoxelGrid,
        name: impl Into<String>,
        palette: Vec<[u8; 4]>,
        spawn_points: Vec<[f32; 3]>,
    ) -> Self {
        let mut palette = palette;
        if palette.is_empty() {
            palette.push([0, 0, 0, 0]);
        } else {
            palette[0] = [0, 0, 0, 0];
        }
        Self {
            name: name.into(),
            dims: grid.dims,
            palette,
            voxels: grid.voxels.clone(),
            no_grapple: pack_no_grapple(&grid.no_grapple, grid.voxels.len()),
            spawn_points,
            loot_points: Vec::new(),
        }
    }

    /// Convert back to the collision [`VoxelGrid`] (no-grapple bits
    /// unpacked to one `bool` per voxel). Validates dims, palette size and
    /// field lengths against `dims` first.
    pub fn to_grid(&self) -> Result<VoxelGrid, MapFormatError> {
        self.validate()?;
        Ok(VoxelGrid {
            dims: self.dims,
            voxels: self.voxels.clone(),
            no_grapple: unpack_no_grapple(&self.no_grapple, self.voxels.len()),
        })
    }

    /// Check the invariants [`decode_map`] enforces: non-negative dims,
    /// palette within [`MAX_PALETTE_COLORS`], `voxels` length equals the
    /// dims product, packed `no_grapple` length equals
    /// `ceil(product / 8)`, and every spawn/loot point is finite
    /// (decoded/in-file points are cm-quantized integers, so this only
    /// fires for in-memory data that never went through the codec).
    pub fn validate(&self) -> Result<(), MapFormatError> {
        let expected = voxel_count_for_dims(self.dims)?;
        if self.palette.len() > MAX_PALETTE_COLORS {
            let n = u32::try_from(self.palette.len()).unwrap_or(u32::MAX);
            return Err(MapFormatError::PaletteTooLarge(n));
        }
        if self.voxels.len() as u64 != expected {
            return Err(MapFormatError::LengthMismatch);
        }
        if self.no_grapple.len() as u64 != no_grapple_byte_len(expected) {
            return Err(MapFormatError::LengthMismatch);
        }
        for p in self.spawn_points.iter().chain(self.loot_points.iter()) {
            if !p.iter().all(|c| c.is_finite()) {
                return Err(MapFormatError::NonFinitePoint);
            }
        }
        Ok(())
    }
}

/// Encode a map to BRMP v1 bytes. Infallible: assumes a valid [`MapData`]
/// (see [`MapData::validate`]); invalid lengths are written verbatim and
/// will be rejected by [`decode_map`]. Encoding is canonical (maximal RLE
/// runs, zero no-grapple padding as stored, cm-quantized points), so
/// `encode_map(&decode_map(x)?) == x` for valid canonical `x`.
/// Validating encode: [`MapData::validate`] first, then [`encode_map`].
/// For callers holding bytes who would rather get a typed error than
/// write a file `decode_map` will later reject (`save_map` already
/// validates before writing).
pub fn try_encode_map(data: &MapData) -> Result<Vec<u8>, MapFormatError> {
    data.validate()?;
    Ok(encode_map(data))
}

pub fn encode_map(data: &MapData) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&MAP_MAGIC);
    out.extend_from_slice(&MAP_FORMAT_VERSION.to_le_bytes());

    let name = data.name.as_bytes();
    out.extend_from_slice(&len_u32(name.len()).to_le_bytes());
    out.extend_from_slice(name);

    for component in [data.dims.x, data.dims.y, data.dims.z] {
        out.extend_from_slice(&component.to_le_bytes());
    }

    out.extend_from_slice(&len_u32(data.palette.len()).to_le_bytes());
    for rgba in &data.palette {
        out.extend_from_slice(rgba);
    }

    // Stored count is the number of voxels actually RLE-encoded; the
    // decoder requires it to equal the dims product.
    out.extend_from_slice(&(data.voxels.len() as u64).to_le_bytes());
    let rle = encode_rle(&data.voxels);
    out.extend_from_slice(&len_u32(rle.len()).to_le_bytes());
    out.extend_from_slice(&rle);

    out.extend_from_slice(&len_u32(data.no_grapple.len()).to_le_bytes());
    out.extend_from_slice(&data.no_grapple);

    encode_points(&mut out, &data.spawn_points);
    encode_points(&mut out, &data.loot_points);
    out
}

/// Decode BRMP v1 bytes. Never panics on malformed input; see the module
/// docs for the layout and canonical-form rules.
pub fn decode_map(bytes: &[u8]) -> Result<MapData, MapFormatError> {
    let mut reader = Reader::new(bytes);

    if reader.take(4)? != MAP_MAGIC {
        return Err(MapFormatError::BadMagic);
    }
    let version = reader.u16()?;
    if version != MAP_FORMAT_VERSION {
        return Err(MapFormatError::UnsupportedVersion(version));
    }

    let name_len = reader.u32()? as usize;
    let name_bytes = reader.take(name_len)?;
    let name = String::from_utf8(name_bytes.to_vec()).map_err(|_| MapFormatError::InvalidUtf8)?;

    let dims_arr = [reader.i32()?, reader.i32()?, reader.i32()?];
    let dims = IVec3::from_array(dims_arr);
    // Negative dims are rejected before any product/alloc math.
    let expected_voxels = voxel_count_for_dims(dims)?;
    // Same allocation cap as VoxelGrid::empty: a tiny file must not be
    // able to claim a trillion-voxel grid (dims + one long RLE run).
    if expected_voxels > crate::MAX_GRID_CELLS as u64 {
        return Err(MapFormatError::InvalidDims(dims.to_array()));
    }

    let palette_len = reader.u32()?;
    if palette_len as usize > MAX_PALETTE_COLORS {
        return Err(MapFormatError::PaletteTooLarge(palette_len));
    }
    let mut palette = Vec::with_capacity(palette_len as usize);
    for _ in 0..palette_len {
        let rgba = reader.take(4)?;
        palette.push([rgba[0], rgba[1], rgba[2], rgba[3]]);
    }

    let stored_voxel_count = reader.u64()?;
    if stored_voxel_count != expected_voxels {
        return Err(MapFormatError::InvalidLength);
    }

    let rle_len = reader.u32()? as usize;
    let rle_bytes = reader.take(rle_len)?;
    // Validate every run (and the total) before allocating the voxel vec.
    let runs = decode_rle_runs(rle_bytes, expected_voxels)?;

    let expected_usize =
        usize::try_from(expected_voxels).map_err(|_| MapFormatError::InvalidLength)?;
    let mut voxels: Vec<u8> = Vec::new();
    voxels
        .try_reserve_exact(expected_usize)
        .map_err(|_| MapFormatError::InvalidLength)?;
    for (count, value) in &runs {
        let new_len = voxels.len() + *count as usize;
        voxels.resize(new_len, *value);
    }

    let no_grapple_len = reader.u64_len_u32()?;
    if no_grapple_len != no_grapple_byte_len(expected_voxels) {
        return Err(MapFormatError::InvalidLength);
    }
    let no_grapple_len_usize =
        usize::try_from(no_grapple_len).map_err(|_| MapFormatError::InvalidLength)?;
    let no_grapple = reader.take(no_grapple_len_usize)?.to_vec();
    // Padding bits past the last voxel must be zero (canonical form).
    if expected_voxels % 8 != 0
        && let Some(last) = no_grapple.last()
        && last >> ((expected_voxels % 8) as u32) != 0
    {
        return Err(MapFormatError::InvalidLength);
    }

    let spawn_points = read_points(&mut reader)?;
    let loot_points = read_points(&mut reader)?;

    if reader.remaining() != 0 {
        return Err(MapFormatError::TrailingBytes);
    }

    Ok(MapData {
        name,
        dims,
        palette,
        voxels,
        no_grapple,
        spawn_points,
        loot_points,
    })
}

fn io_with_path(path: &Path, e: std::io::Error) -> MapFormatError {
    MapFormatError::Io(std::io::Error::new(
        e.kind(),
        format!("{}: {e}", path.display()),
    ))
}

/// Load and decode a BRMP map file from `path`.
pub fn load_map(path: impl AsRef<Path>) -> Result<MapData, MapFormatError> {
    let bytes = std::fs::read(path.as_ref()).map_err(|e| io_with_path(path.as_ref(), e))?;
    decode_map(&bytes)
}

/// Validate and write `data` as a BRMP file at `path` atomically:
/// bytes go to a sibling `.tmp` file first and are then renamed over
/// the destination, so a failed/interrupted write never corrupts a
/// previously saved map (validation also runs before any file is
/// touched). Concurrent saves to the same path race on the shared
/// `.tmp` sibling; last rename wins.
pub fn save_map(path: impl AsRef<Path>, data: &MapData) -> Result<(), MapFormatError> {
    let bytes = try_encode_map(data)?;
    let dest = path.as_ref();
    let tmp = dest.with_extension("tmp");
    std::fs::write(&tmp, &bytes).map_err(|e| io_with_path(dest, e))?;
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(io_with_path(dest, e));
    }
    Ok(())
}

fn len_u32(len: usize) -> u32 {
    // Real lengths fit u32 by construction (in-memory vecs); saturate
    // rather than truncate/panic for absurd inputs.
    u32::try_from(len).unwrap_or(u32::MAX)
}

fn voxel_count_for_dims(dims: IVec3) -> Result<u64, MapFormatError> {
    if dims.x < 0 || dims.y < 0 || dims.z < 0 {
        return Err(MapFormatError::InvalidDims(dims.to_array()));
    }
    let (x, y, z) = (dims.x as u64, dims.y as u64, dims.z as u64);
    x.checked_mul(y)
        .and_then(|xy| xy.checked_mul(z))
        .ok_or(MapFormatError::InvalidLength)
}

fn no_grapple_byte_len(voxel_count: u64) -> u64 {
    // Avoids the `+ 7` overflow edge.
    voxel_count / 8 + u64::from(!voxel_count.is_multiple_of(8))
}

fn pack_no_grapple(flags: &[bool], count: usize) -> Vec<u8> {
    let mut out = vec![0u8; count.div_ceil(8)];
    for (i, flag) in flags.iter().take(count).enumerate() {
        if *flag {
            out[i / 8] |= 1 << (i % 8);
        }
    }
    out
}

fn unpack_no_grapple(packed: &[u8], count: usize) -> Vec<bool> {
    (0..count)
        .map(|i| {
            packed
                .get(i / 8)
                .map(|byte| (byte >> (i % 8)) & 1 == 1)
                .unwrap_or(false)
        })
        .collect()
}

fn encode_rle(voxels: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < voxels.len() {
        let value = voxels[i];
        let mut count = 1usize;
        while i + count < voxels.len() && voxels[i + count] == value {
            count += 1;
        }
        // Counts are u32; only a >4-billion single-value streak needs
        // splitting into multiple runs (which the canonical decoder then
        // rejects as non-maximal — far outside any v1 map).
        let mut remaining = count;
        while remaining > 0 {
            let chunk = remaining.min(u32::MAX as usize);
            out.extend_from_slice(&(chunk as u32).to_le_bytes());
            out.push(value);
            remaining -= chunk;
        }
        i += count;
    }
    out
}

fn decode_rle_runs(rle: &[u8], expected_voxels: u64) -> Result<Vec<(u32, u8)>, MapFormatError> {
    if !rle.len().is_multiple_of(5) {
        return Err(MapFormatError::InvalidRle);
    }
    // One run per 5 input bytes: capacity is bounded by the input size,
    // even when a count field claims billions of voxels.
    let mut runs = Vec::with_capacity(rle.len() / 5);
    let mut sum: u64 = 0;
    let mut prev_value: Option<u8> = None;
    let mut i = 0usize;
    while i < rle.len() {
        let chunk = &rle[i..i + 5];
        i += 5;
        let count = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let value = chunk[4];
        if count == 0 || prev_value == Some(value) {
            return Err(MapFormatError::InvalidRle);
        }
        sum = sum
            .checked_add(count as u64)
            .ok_or(MapFormatError::InvalidRle)?;
        if sum > expected_voxels {
            return Err(MapFormatError::InvalidRle);
        }
        prev_value = Some(value);
        runs.push((count, value));
    }
    if sum != expected_voxels {
        return Err(MapFormatError::InvalidRle);
    }
    Ok(runs)
}

fn quantize_coord(v: f32) -> i32 {
    // Saturating float->int cast: NaN -> 0, huge values -> i32::MAX/MIN.
    (v * POINT_SCALE_PER_METRE).round() as i32
}

fn dequantize_coord(q: i32) -> f32 {
    q as f32 / POINT_SCALE_PER_METRE
}

fn encode_points(out: &mut Vec<u8>, points: &[[f32; 3]]) {
    out.extend_from_slice(&len_u32(points.len()).to_le_bytes());
    for point in points {
        for component in point {
            out.extend_from_slice(&quantize_coord(*component).to_le_bytes());
        }
    }
}

fn read_points(reader: &mut Reader<'_>) -> Result<Vec<[f32; 3]>, MapFormatError> {
    let count = reader.u32()?;
    // Bound preallocation by bytes actually present; a bogus huge count
    // then fails fast with Truncated instead of allocating.
    let cap = (reader.remaining() / 12).min(count as usize);
    let mut points = Vec::with_capacity(cap);
    for _ in 0..count {
        let point = [
            dequantize_coord(reader.i32()?),
            dequantize_coord(reader.i32()?),
            dequantize_coord(reader.i32()?),
        ];
        points.push(point);
    }
    Ok(points)
}

/// Bounds-checked little-endian cursor. Every read that would pass the end
/// of input is [`MapFormatError::Truncated`]; there is no indexing path
/// that can panic (`pos <= bytes.len()` is an invariant).
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], MapFormatError> {
        let end = self.pos.checked_add(n).ok_or(MapFormatError::Truncated)?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or(MapFormatError::Truncated)?;
        self.pos = end;
        Ok(slice)
    }

    fn u16(&mut self) -> Result<u16, MapFormatError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, MapFormatError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Reads the no-grapple length, which is a `u32` field widened to `u64`
    /// for comparison against the expected byte count.
    fn u64_len_u32(&mut self) -> Result<u64, MapFormatError> {
        Ok(self.u32()? as u64)
    }

    fn u64(&mut self) -> Result<u64, MapFormatError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn i32(&mut self) -> Result<i32, MapFormatError> {
        let b = self.take(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Small well-formed grid: 512 voxels with a 300-long run of `1`
    /// (crosses 256), a 100-long run of `2`, zeros, and a short run of `3`.
    fn sample_grid() -> (VoxelGrid, Vec<[u8; 4]>) {
        let dims = IVec3::new(16, 16, 2);
        let mut voxels = vec![0u8; 512];
        voxels[0..300].fill(1);
        voxels[300..400].fill(2);
        voxels[500..503].fill(3);
        let mut no_grapple = vec![false; 512];
        for flag in no_grapple.iter_mut().take(10) {
            *flag = true; // crosses the first byte boundary (bit 8)
        }
        for i in [255usize, 256, 257, 511] {
            no_grapple[i] = true;
        }
        let palette = vec![
            [0, 0, 0, 0],
            [255, 0, 0, 255],
            [0, 255, 0, 128],
            [10, 20, 30, 40],
        ];
        (
            VoxelGrid {
                dims,
                voxels,
                no_grapple,
            },
            palette,
        )
    }

    fn sample_map() -> MapData {
        let (grid, palette) = sample_grid();
        MapData::from_grid(
            &grid,
            "test-map-λ",
            palette,
            vec![
                [0.0, 0.25, -1.234],
                [12.345, 2.5, 100.001],
                [-0.004, 0.0, std::f32::consts::PI],
            ],
        )
    }

    fn assert_points_close(actual: &[[f32; 3]], expected: &[[f32; 3]]) {
        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            for i in 0..3 {
                assert!(
                    (a[i] - e[i]).abs() <= 0.006,
                    "point component {a:?} vs {e:?} differs by more than cm tolerance"
                );
            }
        }
    }

    /// Hand-built raw v1 bytes for error-case tests. The stored voxel
    /// count, RLE runs and no-grapple section are supplied verbatim so
    /// individual invariants can be broken one at a time.
    fn raw_map_bytes(
        dims: [i32; 3],
        stored_voxel_count: u64,
        runs: &[(u32, u8)],
        no_grapple: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"BRMP");
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // name len
        for d in dims {
            out.extend_from_slice(&d.to_le_bytes());
        }
        out.extend_from_slice(&1u32.to_le_bytes()); // palette len
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&stored_voxel_count.to_le_bytes());
        let rle_len = (runs.len() * 5) as u32;
        out.extend_from_slice(&rle_len.to_le_bytes());
        for (count, value) in runs {
            out.extend_from_slice(&count.to_le_bytes());
            out.push(*value);
        }
        out.extend_from_slice(&(no_grapple.len() as u32).to_le_bytes());
        out.extend_from_slice(no_grapple);
        out.extend_from_slice(&0u32.to_le_bytes()); // spawn count
        out.extend_from_slice(&0u32.to_le_bytes()); // loot count
        out
    }

    #[test]
    fn round_trip_small_grid_with_long_runs() {
        let (grid, _palette) = sample_grid();
        let data = sample_map();
        let bytes = encode_map(&data);
        let decoded = decode_map(&bytes).unwrap();

        assert_eq!(decoded.name, "test-map-λ");
        assert_eq!(decoded.dims, grid.dims);
        assert_eq!(decoded.palette, data.palette);
        assert_eq!(decoded.voxels, grid.voxels);
        assert_eq!(decoded.no_grapple, data.no_grapple);
        assert!(decoded.loot_points.is_empty());
        assert_points_close(&decoded.spawn_points, &data.spawn_points);

        // The 300-long run crosses 256 and must survive as voxels.
        assert!(decoded.voxels[0..300].iter().all(|&v| v == 1));
        assert!(decoded.voxels[300..400].iter().all(|&v| v == 2));

        // Deterministic: re-encoding the decoded map reproduces the bytes.
        assert_eq!(encode_map(&decoded), bytes);

        // And the collision grid comes back identical.
        assert_eq!(decoded.to_grid().unwrap(), grid);
    }

    #[test]
    fn round_trip_exact_for_cm_quantized_points_and_loot() {
        // Points already on centimetre boundaries round-trip bit-exactly,
        // including loot. Palette alpha values are preserved.
        let mut data = sample_map();
        data.spawn_points = vec![[1.23, -4.56, 0.0], [100.0, 2.5, -0.01]];
        data.loot_points = vec![[7.89, 0.01, -42.42]];
        let bytes = encode_map(&data);
        assert_eq!(decode_map(&bytes).unwrap(), data);
    }

    /// Golden byte-layout pin for a minimal fixture, hand-derived from
    /// the module layout (not snapshotted from `encode_map` output):
    /// name "tiny" (4 bytes), dims 2x2x1 = 4 voxels `[1, 1, 0, 0]`
    /// (RLE runs `2x1`, `2x0`), a 2-entry palette, one spawn, one loot.
    /// Total = 4 magic + 2 version + 4 name_len + 4 name + 12 dims +
    /// 4 palette_len + 8 palette + 8 voxel_count + 4 rle_len +
    /// 10 RLE (2 runs x 5) + 4 no_grapple_len + 1 no_grapple +
    /// 4 spawn_count + 12 spawn + 4 loot_count + 12 loot = 97.
    /// Any silent change to field order, width, endianness, RLE run
    /// shape, or cm quantization breaks this test (and must bump the
    /// format version rather than reinterpret v1 bytes).
    #[test]
    fn golden_layout_minimal_fixture() {
        let grid = VoxelGrid {
            dims: IVec3::new(2, 2, 1),
            voxels: vec![1, 1, 0, 0],
            // Voxels 0 and 3 flagged: packed byte bits 0 and 3.
            no_grapple: vec![true, false, false, true],
        };
        let mut data = MapData::from_grid(
            &grid,
            "tiny",
            vec![[0, 0, 0, 0], [255, 0, 0, 255]],
            vec![[1.23, -4.56, 0.0]],
        );
        data.loot_points = vec![[7.89, 0.01, -42.42]];

        let bytes = encode_map(&data);
        assert_eq!(bytes.len(), 97);

        // Magic, version (u16 LE 1), name length (u32 LE 4), name.
        assert_eq!(&bytes[0..4], b"BRMP");
        assert_eq!(&bytes[4..6], &[1u8, 0]);
        assert_eq!(&bytes[6..10], &[4u8, 0, 0, 0]);
        assert_eq!(&bytes[10..14], b"tiny");
        // Dims: 3 x i32 LE (x=2, y=2, z=1).
        assert_eq!(&bytes[14..18], &[2u8, 0, 0, 0]);
        assert_eq!(&bytes[18..22], &[2u8, 0, 0, 0]);
        assert_eq!(&bytes[22..26], &[1u8, 0, 0, 0]);
        // Palette length (u32 LE 2) and RGBA entries in index order.
        assert_eq!(&bytes[26..30], &[2u8, 0, 0, 0]);
        assert_eq!(&bytes[30..38], &[0u8, 0, 0, 0, 255, 0, 0, 255]);
        // Stored voxel count (u64 LE 4), RLE byte length (u32 LE 10).
        assert_eq!(&bytes[38..46], &[4u8, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&bytes[46..50], &[10u8, 0, 0, 0]);
        // RLE runs of (count u32 LE, value u8): 2x1 then 2x0.
        assert_eq!(&bytes[50..55], &[2u8, 0, 0, 0, 1]);
        assert_eq!(&bytes[55..60], &[2u8, 0, 0, 0, 0]);
        // No-grapple length (u32 LE ceil(4/8)=1) and packed bits.
        assert_eq!(&bytes[60..64], &[1u8, 0, 0, 0]);
        assert_eq!(&bytes[64..65], &[0b0000_1001u8]);
        // Spawn section: count 1, point cm [123, -456, 0].
        assert_eq!(&bytes[65..69], &[1u8, 0, 0, 0]);
        assert_eq!(&bytes[69..73], &[123u8, 0, 0, 0]);
        assert_eq!(&bytes[73..77], &[56u8, 254, 255, 255]);
        assert_eq!(&bytes[77..81], &[0u8, 0, 0, 0]);
        // Loot section: count 1, point cm [789, 1, -4242].
        assert_eq!(&bytes[81..85], &[1u8, 0, 0, 0]);
        assert_eq!(&bytes[85..89], &[21u8, 3, 0, 0]);
        assert_eq!(&bytes[89..93], &[1u8, 0, 0, 0]);
        assert_eq!(&bytes[93..97], &[110u8, 239, 255, 255]);
    }

    /// Golden length/offset pin for [`sample_map`], hand-derived from
    /// the fixture fills: name "test-map-λ" is 11 UTF-8 bytes (9 ASCII +
    /// 2 for λ); dims 16x16x2 = 512 voxels; palette 4 entries;
    /// voxel fills give RLE runs 300x1, 100x2, 100x0 (indices
    /// 400..500 stay 0), 3x3, 9x0 (indices 503..512 stay 0) — 5 runs,
    /// 25 bytes, summing to 512. Total = 4 magic + 2 version +
    /// 4 name_len + 11 name + 12 dims + 4 palette_len + 16 palette +
    /// 8 voxel_count + 4 rle_len + 25 RLE + 4 no_grapple_len +
    /// 64 no_grapple (512/8) + 4 spawn_count + 36 spawns (3 x 12) +
    /// 4 loot_count + 0 loot = 202.
    #[test]
    fn golden_layout_sample_fixture_length_and_offsets() {
        let bytes = encode_map(&sample_map());
        assert_eq!(bytes.len(), 202);

        assert_eq!(&bytes[0..4], b"BRMP");
        assert_eq!(&bytes[4..6], &[1u8, 0]);
        assert_eq!(&bytes[6..10], &[11u8, 0, 0, 0]);
        assert_eq!(&bytes[10..21], "test-map-λ".as_bytes());
        // Dims at 21: x=16, y=16, z=2 (each i32 LE).
        assert_eq!(&bytes[21..25], &[16u8, 0, 0, 0]);
        assert_eq!(&bytes[25..29], &[16u8, 0, 0, 0]);
        assert_eq!(&bytes[29..33], &[2u8, 0, 0, 0]);
        // Palette length 4 at 33, then the 4 RGBA entries at 37..53.
        assert_eq!(&bytes[33..37], &[4u8, 0, 0, 0]);
        assert_eq!(
            &bytes[37..53],
            &[0u8, 0, 0, 0, 255, 0, 0, 255, 0, 255, 0, 128, 10, 20, 30, 40]
        );
        // Stored voxel count (u64 LE 512) at 53, RLE length 25 at 61.
        assert_eq!(&bytes[53..61], &[0u8, 2, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&bytes[61..65], &[25u8, 0, 0, 0]);
        // The five RLE runs at 65..90 (count u32 LE, value u8).
        assert_eq!(&bytes[65..70], &[44u8, 1, 0, 0, 1]); // 300 of 1
        assert_eq!(&bytes[70..75], &[100u8, 0, 0, 0, 2]);
        assert_eq!(&bytes[75..80], &[100u8, 0, 0, 0, 0]);
        assert_eq!(&bytes[80..85], &[3u8, 0, 0, 0, 3]);
        assert_eq!(&bytes[85..90], &[9u8, 0, 0, 0, 0]);
        // No-grapple byte length 64 at 90; payload at 94..158 holds
        // the fixture flags (voxels 0..10, 255, 256, 257, 511 set).
        assert_eq!(&bytes[90..94], &[64u8, 0, 0, 0]);
        assert_eq!(bytes[94], 0xFF); // voxels 0..8 all set
        assert_eq!(bytes[95], 0b11); // voxels 8, 9 set
        assert_eq!(bytes[125], 0x80); // voxel 255 = byte 31, bit 7
        assert_eq!(bytes[126], 0b11); // voxels 256, 257 = byte 32, bits 0-1
        assert_eq!(bytes[157], 0x80); // voxel 511 = byte 63, bit 7
        assert!(bytes[96..125].iter().all(|&b| b == 0));
        assert!(bytes[127..157].iter().all(|&b| b == 0));
        // Spawn count 3 at 158; first spawn cm [0, 25, -123] at 162.
        assert_eq!(&bytes[158..162], &[3u8, 0, 0, 0]);
        assert_eq!(&bytes[162..166], &[0u8, 0, 0, 0]);
        assert_eq!(&bytes[166..170], &[25u8, 0, 0, 0]);
        assert_eq!(&bytes[170..174], &[133u8, 255, 255, 255]);
        // Loot count 0 closes the file at 198 (spawn section spans
        // 162..198 = 3 points x 12 bytes, no trailing bytes).
        assert_eq!(&bytes[198..202], &[0u8, 0, 0, 0]);
    }

    #[test]
    fn empty_grid_round_trips() {
        let grid = VoxelGrid::empty(IVec3::ZERO);
        // Empty palette gets the synthesized reserved entry 0.
        let data = MapData::from_grid(&grid, "empty", vec![], vec![]);
        assert_eq!(data.palette, vec![[0, 0, 0, 0]]);
        let decoded = decode_map(&encode_map(&data)).unwrap();
        assert_eq!(decoded, data);
        assert_eq!(decoded.to_grid().unwrap(), grid);
    }

    #[test]
    fn from_grid_forces_reserved_palette_entry_zero() {
        let (grid, _) = sample_grid();
        let data = MapData::from_grid(&grid, "x", vec![[9, 9, 9, 255], [255, 0, 0, 255]], vec![]);
        assert_eq!(data.palette[0], [0, 0, 0, 0]);
        assert_eq!(data.palette[1], [255, 0, 0, 255]);
    }

    #[test]
    fn bad_magic_rejected() {
        let mut bytes = encode_map(&sample_map());
        bytes[0] = b'X';
        assert_eq!(decode_map(&bytes), Err(MapFormatError::BadMagic));
    }

    #[test]
    fn unsupported_version_rejected() {
        let mut bytes = encode_map(&sample_map());
        bytes[4..6].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(
            decode_map(&bytes),
            Err(MapFormatError::UnsupportedVersion(2))
        );
        bytes[4..6].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            decode_map(&bytes),
            Err(MapFormatError::UnsupportedVersion(0))
        );
    }

    #[test]
    fn truncated_at_many_offsets_rejected_without_panic() {
        let bytes = encode_map(&sample_map());
        // Every strict prefix must fail (never panic, never succeed).
        for cut in 0..bytes.len() {
            assert!(
                decode_map(&bytes[..cut]).is_err(),
                "prefix of {cut} bytes unexpectedly decoded"
            );
        }
        for cut in [0usize, 1, 3, 4, 5, 6, 10, bytes.len() / 2, bytes.len() - 1] {
            assert_eq!(
                decode_map(&bytes[..cut]),
                Err(MapFormatError::Truncated),
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn rle_overrun_and_underrun_rejected() {
        // dims promise 2 voxels but the single run expands to 3.
        let over = raw_map_bytes([2, 1, 1], 2, &[(3, 1)], &[0b11]);
        assert_eq!(decode_map(&over), Err(MapFormatError::InvalidRle));
        // Run expands to only 1 of the promised 2 voxels.
        let under = raw_map_bytes([2, 1, 1], 2, &[(1, 1)], &[0b11]);
        assert_eq!(decode_map(&under), Err(MapFormatError::InvalidRle));
    }

    #[test]
    fn rle_zero_count_and_adjacent_equal_runs_rejected() {
        let zero = raw_map_bytes([2, 1, 1], 2, &[(0, 1), (2, 2)], &[0b11]);
        assert_eq!(decode_map(&zero), Err(MapFormatError::InvalidRle));
        // Non-canonical: adjacent runs with the same value.
        let adjacent = raw_map_bytes([2, 1, 1], 2, &[(1, 1), (1, 1)], &[0b11]);
        assert_eq!(decode_map(&adjacent), Err(MapFormatError::InvalidRle));
    }

    #[test]
    fn huge_dims_rejected_before_allocation() {
        // Absurd dims product (1e15 cells) with a 1-voxel RLE stream:
        // rejected on dims alone, no giant allocation is attempted.
        let bytes = raw_map_bytes([100_000, 100_000, 100_000], 1, &[(1, 1)], &[0]);
        assert_eq!(
            decode_map(&bytes),
            Err(MapFormatError::InvalidDims([100_000, 100_000, 100_000]))
        );
    }

    #[test]
    fn stored_voxel_count_mismatch_rejected() {
        // Stored count (3) disagrees with the dims product (2).
        let bytes = raw_map_bytes([2, 1, 1], 3, &[(3, 1)], &[0b11]);
        assert_eq!(decode_map(&bytes), Err(MapFormatError::InvalidLength));
    }

    #[test]
    fn try_encode_map_validates_first() {
        let mut bad = sample_map();
        bad.palette = vec![[1, 2, 3, 4]; 257];
        assert_eq!(
            try_encode_map(&bad),
            Err(MapFormatError::PaletteTooLarge(257))
        );
        let mut bad = sample_map();
        bad.spawn_points = vec![[f32::INFINITY, 0.0, 0.0]];
        assert_eq!(try_encode_map(&bad), Err(MapFormatError::NonFinitePoint));
        // Valid data encodes exactly like encode_map and round-trips
        // (cm-exact spawns so quantization is lossless).
        let mut good = sample_map();
        good.spawn_points = vec![[0.0, 0.25, -1.23]];
        let bytes = try_encode_map(&good).unwrap();
        assert_eq!(bytes, encode_map(&good));
        assert_eq!(decode_map(&bytes).unwrap(), good);
    }

    #[test]
    fn palette_over_256_rejected() {
        let mut data = sample_map();
        data.palette = vec![[1, 2, 3, 4]; 257];
        // encode_map is infallible and writes it; decode must refuse.
        let bytes = encode_map(&data);
        assert_eq!(
            decode_map(&bytes),
            Err(MapFormatError::PaletteTooLarge(257))
        );
        // The validating layers refuse it too.
        assert_eq!(data.validate(), Err(MapFormatError::PaletteTooLarge(257)));
        assert_eq!(data.to_grid(), Err(MapFormatError::PaletteTooLarge(257)));
    }

    #[test]
    fn non_finite_spawn_or_loot_point_rejected() {
        let mut data = sample_map();
        data.spawn_points = vec![[f32::NAN, 0.0, 0.0]];
        assert_eq!(data.validate(), Err(MapFormatError::NonFinitePoint));
        assert_eq!(data.to_grid(), Err(MapFormatError::NonFinitePoint));

        let mut data = sample_map();
        data.loot_points = vec![[0.0, f32::INFINITY, 0.0]];
        assert_eq!(data.validate(), Err(MapFormatError::NonFinitePoint));

        let mut data = sample_map();
        data.spawn_points = vec![[0.0, 0.0, f32::NEG_INFINITY]];
        assert_eq!(data.validate(), Err(MapFormatError::NonFinitePoint));

        // Finite points still pass (sample_map itself is valid).
        assert_eq!(sample_map().validate(), Ok(()));
    }

    #[test]
    fn to_grid_length_mismatch_rejected() {
        let mut data = sample_map();
        data.voxels.pop();
        assert_eq!(data.to_grid(), Err(MapFormatError::LengthMismatch));

        let mut data = sample_map();
        data.no_grapple.pop();
        assert_eq!(data.to_grid(), Err(MapFormatError::LengthMismatch));

        let mut data = sample_map();
        data.dims = IVec3::new(-1, 16, 2);
        assert_eq!(
            data.to_grid(),
            Err(MapFormatError::InvalidDims([-1, 16, 2]))
        );
    }

    #[test]
    fn negative_dims_and_trailing_and_bad_utf8_rejected() {
        let neg = raw_map_bytes([-2, 1, 1], 0, &[], &[]);
        assert_eq!(
            decode_map(&neg),
            Err(MapFormatError::InvalidDims([-2, 1, 1]))
        );

        let mut trailing = encode_map(&sample_map());
        trailing.push(0);
        assert_eq!(decode_map(&trailing), Err(MapFormatError::TrailingBytes));

        // Name is the first byte after magic(4)+version(2)+len(4) = offset 10.
        let mut bad_name = encode_map(&sample_map());
        bad_name[10] = 0xFF;
        assert_eq!(decode_map(&bad_name), Err(MapFormatError::InvalidUtf8));
    }

    #[test]
    fn no_grapple_padding_bits_must_be_zero() {
        let mut data = MapData {
            name: "pad".into(),
            dims: IVec3::new(3, 1, 1),
            palette: vec![[0, 0, 0, 0], [255, 255, 255, 255]],
            voxels: vec![1, 1, 1],
            // Bits 3..8 are padding past the 3 voxels and are set.
            no_grapple: vec![0b1111_1000],
            spawn_points: vec![],
            loot_points: vec![],
        };
        let bytes = encode_map(&data);
        assert_eq!(decode_map(&bytes), Err(MapFormatError::InvalidLength));
        data.no_grapple = vec![0b0000_0111];
        assert_eq!(decode_map(&encode_map(&data)).unwrap(), data);
    }

    #[test]
    fn save_map_atomic_replaces_and_preserves_on_error() {
        let mut data = sample_map();
        data.spawn_points = vec![[0.0, 0.25, -1.23]];
        let path =
            std::env::temp_dir().join(format!("brmp-map-atomic-test-{}.brmp", std::process::id()));
        let tmp = path.with_extension("tmp");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&tmp);
        save_map(&path, &data).unwrap();
        assert!(!tmp.exists(), "tmp sibling must be renamed away");
        assert_eq!(load_map(&path).unwrap(), data);

        // Invalid data: validation fails before writing, existing file
        // is preserved byte-for-byte.
        let before = std::fs::read(&path).unwrap();
        let mut bad = data.clone();
        bad.spawn_points = vec![[f32::NAN, 0.0, 0.0]];
        assert_eq!(save_map(&path, &bad), Err(MapFormatError::NonFinitePoint));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(!tmp.exists());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn save_and_load_map_file() {
        let mut data = sample_map();
        // Cm-exact points so the reloaded struct compares exactly equal.
        data.spawn_points = vec![[0.0, 0.25, -1.23]];
        let path =
            std::env::temp_dir().join(format!("brmp-map-format-test-{}.brmp", std::process::id()));
        save_map(&path, &data).unwrap();
        let loaded = load_map(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded, data);

        // Missing file is an Io error, not a panic.
        let missing = std::env::temp_dir().join(format!(
            "brmp-map-format-missing-{}.brmp",
            std::process::id()
        ));
        assert!(matches!(load_map(&missing), Err(MapFormatError::Io(_))));
        // The I/O error names the file that could not be read.
        let err = load_map(&missing).unwrap_err();
        assert!(err.to_string().contains("brmp-map-format-missing"), "{err}");
    }
}
