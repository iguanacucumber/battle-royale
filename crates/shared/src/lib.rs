//! Shared deterministic simulation core.
//!
//! Everything here is pure: no rendering, no sockets, no wall-clock, no RNG
//! unless passed in as data. Client prediction and the authoritative server
//! call the exact same [`movement::step`].

pub mod combat;
pub mod config;
pub mod data;
pub mod map_format;
pub mod mapgen;
pub mod movement;
pub mod netcode;
pub mod protocol;
pub mod voxel;
pub mod world;
pub mod zone;

pub use config::{Config, QualityPreset, quality_preset};
pub use data::{Rarity, SkinDef, WeaponDef};
pub use movement::{
    GrapplePhase, GrappleState, GrappleVerdict, MoveState, PlayerInput, PlayerState, step,
    validate_grapple,
};
pub use protocol::{
    ClientMsg, MAX_PACKET_BYTES, PROTOCOL_VERSION, ServerMsg, decode_client, decode_server,
    encode_client, encode_server,
};
pub use voxel::{
    ActiveMapKind, CHUNK_SIZE, MAX_GRID_CELLS, TEST_MAP_DIMS, TEST_MAP_SEED, VOXEL_SIZE, VoxelGrid,
    WATER_PALETTE_ID, active_spawn_points, brmp_map_path, build_active_map,
    build_active_map_with_spawns, build_active_map_with_spawns_and_loot, build_map_for_kind,
    build_map_from_brmp_bytes, build_map_with_spawns_and_loot_from_brmp_bytes, build_test_map,
    fixed_spawn_points, large_map_enabled, procedural_map_enabled, remap_mapgen_grid,
    remap_mapgen_palette, spawn_points_for_map, spawn_points_on_grid,
};
pub use world::{RayHit, WorldQuery};
pub use zone::ZoneState;
