//! Authoritative server simulation (pure-ish: no Bevy, no sockets).
//!
//! Owns per-player input queues, movement via the shared `step()` (never
//! accepts a client position), lag-compensated hitscan, zone, match end,
//! the SQLite-backed wallet/shop (`server::store::SqliteStore` behind the
//! shared `Store` trait), server-side ammo/reload enforcement, and the
//! lobby/countdown/live/ended match state machine. Transport (UDP, fake
//! lag) lives in `main.rs`; bot clients live at the bottom of this file.
//!
//! World: deterministic builder below (flat floor + cover/towers/stairs via
//! the shared `VoxelGrid` API). NOTE: a shared `build_test_map` builder will
//! replace `build_server_world` post-merge when the movement owner lands it;
//! nothing here depends on builder internals beyond `WorldQuery`.

use glam::Vec3;
use server::store::SqliteStore;
use shared::combat::{apply_damage, weapon_damage};
use shared::data::Store as _;
use shared::movement::{GrapplePhase, MoveState, PlayerInput, PlayerState, step, validate_grapple};
use shared::netcode::LagCompHistory;
use shared::protocol::{
    AckState, ClientMsg, LOOT_PICKUP_RANGE_M, LootItem, MAX_OWNED_WEAPONS, ReliableClientEvent,
    ReliableServerEvent, ServerMsg, SnapshotPlayer, WeaponSlotState, encode_server,
    grapple_phase_id, quantize_cm, quantize_vel, quantize_yaw,
};
use shared::voxel::VoxelGrid;
use shared::world::WorldQuery;
use shared::zone::ZoneState;
use shared::{Config, SkinDef, WeaponDef};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use tools::LagQueue;

// ---------------------------------------------------------------------------
// World builder
// ---------------------------------------------------------------------------

/// World is 1280x32x1280 voxels at 0.25 m = 320 m x 8 m x 320 m, centred
/// at (160, 160) in xz. Floor top surface is y = 1.0 m.
pub const WORLD_CENTER: Vec3 = Vec3::new(32.0, 1.0, 32.0); // shared test-map centre
/// Landmark grapple tower near the spawn ring's south-west (for tests/bots).
#[allow(dead_code)] // used by tests in this binary crate
pub const GRAPPLE_TOWER_A: Vec3 = Vec3::new(9.0, 7.25, 9.0); // shared-map tower A platform centre
/// Landmark grapple tower near map centre (bots aim here).
pub const GRAPPLE_TOWER_B: Vec3 = Vec3::new(53.0, 6.25, 52.0); // shared-map tower B platform centre

/// Match/lobby states carried by `LobbyUpdate.state`.
pub const MATCH_STATE_LOBBY: u8 = 0;
pub const MATCH_STATE_COUNTDOWN: u8 = 1;
pub const MATCH_STATE_LIVE: u8 = 2;
pub const MATCH_STATE_ENDED: u8 = 3;
/// Countdown length in ticks (180 ticks = 3 s at 60 Hz).
pub const COUNTDOWN_TICKS: u64 = 180;
/// Deterministic match seed sent in `MatchStart`.
pub const MATCH_SEED: u32 = 1337;
/// Weapon-switch cooldown: 15 ticks = 0.25 s at 60 Hz (server `tick_count`).
pub const SWITCH_COOLDOWN_TICKS: u64 = 15;
/// Loot-pickup cooldown: 30 ticks = 0.5 s at 60 Hz, set only on success.
pub const PICKUP_COOLDOWN_TICKS: u64 = 30;

// ---------------------------------------------------------------------------
// Floor loot (weapon pickups)
// ---------------------------------------------------------------------------
//
// Deterministic loot table derived from the shared test map's fixed
// structures (`shared::voxel::build_test_map`): every point sits in a
// `reserved` footprint where the seeded cover scatter is excluded, on a
// known surface (floor top y=1.0, staircase platform y=4.0, tower-B
// platform y=6.25, ramp platform y=5.0), so points are reachable and
// never buried in cover for any map seed. Weapon assignment cycles the
// catalog minus the starter weapon (index 0), so with the shipped
// table the points grant shotgun, sniper, smg, shotgun, sniper, smg
// (lmg joins the cycle when `data/weapons.ron` is loaded). Loot spawns
// with a full magazine and is one-time per match: a successful pickup
// despawns it for everyone; all points respawn on match reset
// (`reset_players_to_spawns`). No death-drop loot in this slice.
//
// Ammo inheritance rules (server-authoritative, applied in
// `handle_pickup`):
// - New weapon, free slot: appended to the inventory with the loot's
//   magazine (full) and auto-equipped (previous = old equipped).
// - New weapon, full inventory (3): rejected, loot stays (no swap).
// - Duplicate of an owned weapon: no new slot; its magazine becomes
//   `max(current, loot ammo)` clamped to mag size and any running
//   reload is cancelled; the weapon is auto-equipped.
// - Switching never cancels a reload: per-weapon reload timers keep
//   running in the background and refill that weapon's magazine.
/// One floor-loot entity on the server map.
#[derive(Debug, Clone, PartialEq)]
pub struct LootEntity {
    pub loot_id: u32,
    pub weapon_id: String,
    pub pos: Vec3,
    pub ammo_left: u32,
    pub taken: bool,
}

/// Fixed loot positions (see derivation above), in loot_id order (1-based).
pub fn loot_points() -> Vec<Vec3> {
    vec![
        Vec3::new(28.0, 1.0, 28.0),  // spawn plateau NW corner
        Vec3::new(23.5, 4.0, 15.5),  // staircase-A platform top
        Vec3::new(53.0, 6.25, 52.0), // tower-B platform top (GRAPPLE_TOWER_B)
        Vec3::new(41.5, 5.0, 49.5),  // ramp-B platform top
        Vec3::new(6.5, 1.0, 9.0),    // floor west of tower-A column
        Vec3::new(36.0, 1.0, 36.0),  // spawn plateau SE corner
    ]
}

/// Loot positions for the active map. Test map: fixed table above.
/// Procedural map (`BR_MAP=procedural`): fixed xz cells snapped to the
/// terrain surface of the generated grid (the fixed table's y values are
/// test-map-specific and would bury loot under procedural terrain).
pub fn loot_points_on_grid(grid: &VoxelGrid) -> Vec<Vec3> {
    if shared::voxel::large_map_enabled() {
        // Test-map loot cells scaled 6.25x onto the 400 m map, snapped.
        let top_m = grid.dims.y as f32 * shared::VOXEL_SIZE;
        return loot_points()
            .iter()
            .map(|p| {
                let (x, z) = (p.x * 6.25, p.z * 6.25);
                let xz = Vec3::new(x, 0.0, z);
                let y = grid
                    .ground_height_within(xz, top_m, top_m)
                    .map(|y| y + 0.5)
                    .unwrap_or(1.0);
                Vec3::new(x, y, z)
            })
            .collect();
    }
    if !shared::voxel::procedural_map_enabled() {
        return loot_points();
    }
    let top_m = grid.dims.y as f32 * shared::VOXEL_SIZE;
    [
        (28.0f32, 28.0f32),
        (12.0, 20.0),
        (52.0, 44.0),
        (44.0, 12.0),
        (20.0, 52.0),
        (36.0, 24.0),
    ]
    .iter()
    .map(|&(x, z)| {
        let xz = Vec3::new(x, 0.0, z);
        let y = grid
            .ground_height_within(xz, top_m, top_m)
            .map(|y| y + 0.5)
            .unwrap_or(1.0);
        Vec3::new(x, y, z)
    })
    .collect()
}

/// Build the full loot set for a weapon catalog on a specific grid
/// (active map; empty catalog = no loot).
pub fn build_loot_on_grid(weapons: &[WeaponDef], grid: &VoxelGrid) -> Vec<LootEntity> {
    build_loot_at(weapons, loot_points_on_grid(grid))
}

/// Snap an (embedded) loot point onto `grid`: keep xz, replace y
/// with the column's surface top + 0.5 m, or 1.0 m when the column
/// has no solid. Mirrors the Y handling of the snapped branches in
/// [`loot_points_on_grid`] (procedural/large derived loot, which
/// likewise probes from the grid top and lifts 0.5 m off the
/// surface; 1.0 m is its no-surface fallback) — deliberately not
/// [`snap_spawn_to_grid`], whose spawn-feet semantics have no lift
/// and keep the authored y when no surface is found.
pub fn snap_loot_to_grid(grid: &VoxelGrid, pos: Vec3) -> Vec3 {
    let top_m = grid.dims.y as f32 * shared::VOXEL_SIZE;
    let xz = Vec3::new(pos.x, 0.0, pos.z);
    let y = grid
        .ground_height_within(xz, top_m, top_m)
        .map(|y| y + 0.5)
        .unwrap_or(1.0);
    Vec3::new(pos.x, y, pos.z)
}

/// [`build_loot_on_grid`] with BRMP-embedded loot points: a
/// non-empty `embedded_loot` (live only in `BR_MAP_FILE` mode)
/// places one loot entity per embedded point, snapped via
/// [`snap_loot_to_grid`], weapons assigned by the identical
/// deterministic cycle [`build_loot_at`] applies to derived loot
/// (catalog minus starter, full magazine, sequential ids). An
/// empty set — generated modes, or a file embedding none — is
/// exactly [`build_loot_on_grid`].
pub fn build_loot_on_grid_with_embedded(
    weapons: &[WeaponDef],
    grid: &VoxelGrid,
    embedded_loot: &[Vec3],
) -> Vec<LootEntity> {
    if embedded_loot.is_empty() {
        return build_loot_on_grid(weapons, grid);
    }
    let points: Vec<Vec3> = embedded_loot
        .iter()
        .map(|p| snap_loot_to_grid(grid, *p))
        .collect();
    build_loot_at(weapons, points)
}

fn build_loot_at(weapons: &[WeaponDef], points: Vec<Vec3>) -> Vec<LootEntity> {
    if weapons.is_empty() {
        return Vec::new();
    }
    let cycle: &[WeaponDef] = if weapons.len() > 1 {
        &weapons[1..]
    } else {
        weapons
    };
    points
        .into_iter()
        .enumerate()
        .map(|(i, pos)| {
            let w = &cycle[i % cycle.len()];
            LootEntity {
                loot_id: (i + 1) as u32,
                weapon_id: w.id.clone(),
                pos,
                ammo_left: w.mag_size,
                taken: false,
            }
        })
        .collect()
}
/// Env var naming the SQLite file for the production (UDP) sim.
pub const DB_ENV: &str = "BR_DB";
/// Default SQLite file when [`DB_ENV`] is unset.
pub const DEFAULT_DB_PATH: &str = "battle.db";

pub fn default_db_path() -> String {
    std::env::var(DB_ENV).unwrap_or_else(|_| DEFAULT_DB_PATH.to_string())
}

fn unix_day_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0)
}

#[allow(dead_code)] // grid-only seam; `build` uses `build_server_world_with_spawns` (single load)
pub fn build_server_world() -> VoxelGrid {
    // One shared map for server sim, client meshing and client prediction
    // (integration unification; previously each binary built its own grid).
    // BR_MAP=procedural swaps in the remapped procedural map everywhere.
    shared::voxel::build_active_map()
}

/// [`build_server_world`] plus the BRMP embedded spawn set, from the
/// same single shared construction ([`shared::voxel::build_active_map_with_spawns`]:
/// one file load in `BR_MAP_FILE` mode, never a second build). The
/// `Option` is `Some` exactly in `BR_MAP_FILE` mode (empty when the
/// file embeds no spawns) and `None` in generated modes, where joins
/// keep deriving from the generated-kind spirals.
#[allow(dead_code)] // spawns-only seam kept; `build` uses the triple below
pub fn build_server_world_with_spawns() -> (VoxelGrid, Option<Vec<Vec3>>) {
    let (grid, spawns, _loot) = build_server_world_with_spawns_and_loot();
    (grid, spawns)
}

/// [`build_server_world_with_spawns`] plus the BRMP embedded loot
/// set, from the same single shared construction
/// ([`shared::voxel::build_active_map_with_spawns_and_loot`]). The
/// `Option`s follow the spawn convention: `Some` exactly in
/// `BR_MAP_FILE` mode (empty when the file embeds no loot points),
/// `None` in generated modes, where loot keeps deriving from the
/// grid.
pub fn build_server_world_with_spawns_and_loot() -> (VoxelGrid, Option<Vec<Vec3>>, Option<Vec<Vec3>>)
{
    let (grid, spawns, loot) = shared::voxel::build_active_map_with_spawns_and_loot();
    let (spawns, loot) = if shared::voxel::brmp_map_path().is_some() {
        (Some(spawns), Some(loot))
    } else {
        (None, None)
    };
    (grid, spawns, loot)
}

/// Startup map validation with the default `tools::mapcheck` config.
/// See `docs/MAP.md` for the rules and the dev-map `BorderOpen` pin.
/// Loot-less form: exactly [`validate_startup_map_with_loot`] with an
/// empty loot slice (which is exactly `tools::mapcheck::validate_map`).
#[allow(dead_code)] // loot-less seam kept for tests; production uses `validate_startup_map_with_loot`
pub fn validate_startup_map(grid: &VoxelGrid, spawns: &[Vec3]) -> Vec<tools::mapcheck::MapIssue> {
    validate_startup_map_with_loot(grid, spawns, &[])
}

/// [`validate_startup_map`] plus embedded-loot validation, via
/// `tools::mapcheck::validate_map_with_loot` (spawn/structure issues
/// first, loot issues appended after, matching PR #133 ordering).
///
/// `loot` is the **as-authored** embedded set (`brmp_loot_points`,
/// unsnapped) — deliberately NOT the snapped positions the server
/// places (`snap_loot_to_grid` discards authored Y and yields
/// surface + 0.5 m, whose cell is always 3 voxels above the top
/// solid, so `LootInsideSolid`/`LootNoGround` could never fire on
/// the snapped set). Validating as authored is the authoring gate
/// `validate_loot_points` was designed as (PR #133; see
/// `docs/MAP.md`): a point authored inside solid, out of bounds, or
/// floating >1 m above any surface is flagged here instead of being
/// silently relocated by the snap to whatever tops its column.
/// Spawns keep their existing snapped-set validation in `build`
/// (existing behaviour, unchanged); the asymmetry is intentional
/// and documented in `docs/MAP.md`.
pub fn validate_startup_map_with_loot(
    grid: &VoxelGrid,
    spawns: &[Vec3],
    loot: &[Vec3],
) -> Vec<tools::mapcheck::MapIssue> {
    tools::mapcheck::validate_map_with_loot(
        grid,
        spawns,
        loot,
        &tools::mapcheck::MapValidationConfig::default(),
    )
}

/// Run [`validate_startup_map`] and log the outcome. Warn-only by
/// default: dev maps intentionally fail `BorderOpen` (jumpable lip,
/// zone containment), so issues must not abort startup. Opt-in strict
/// mode for shipped maps: `BR_MAP_STRICT` (truthy `1`/`true`/`yes`/`on`
/// case-insensitively; see `tools::mapcheck::strict_enabled_for`) is
/// read here — inside this log fn, the single seam, so
/// [`validate_startup_map`] itself stays pure/non-panicking. In strict
/// mode every issue is still logged, then an error-severity verdict
/// panics `'[server] strict map validation failed: {summary}'`
/// (fail-fast at boot). Non-strict logging is unchanged. Returns the
/// issues for callers/tests that want them (never reached when the
/// strict panic fires).
#[allow(dead_code)] // loot-less seam kept for tests; production uses `log_startup_map_validation_with_loot`
pub fn log_startup_map_validation(
    grid: &VoxelGrid,
    spawns: &[Vec3],
) -> Vec<tools::mapcheck::MapIssue> {
    log_startup_map_validation_with_loot(grid, spawns, &[])
}

/// [`log_startup_map_validation`] over spawns plus the as-authored
/// embedded loot set (see [`validate_startup_map_with_loot`] for the
/// raw-vs-snapped decision). Logging and strict (`BR_MAP_STRICT`)
/// semantics are unchanged: every issue (loot errors included) is
/// logged with the same format, and in strict mode any
/// error-severity issue — loot included — panics fail-fast at boot.
pub fn log_startup_map_validation_with_loot(
    grid: &VoxelGrid,
    spawns: &[Vec3],
    loot: &[Vec3],
) -> Vec<tools::mapcheck::MapIssue> {
    let issues = validate_startup_map_with_loot(grid, spawns, loot);
    let summary = tools::mapcheck::summarize_map_issues(&issues);
    let strict = tools::mapcheck::strict_validation_enabled();
    let fail = tools::mapcheck::strict_should_fail(&issues, strict);
    if issues.is_empty() {
        eprintln!("[server] map validation: {summary}");
    } else {
        if fail {
            eprintln!(
                "[server] map validation: {summary} (BR_MAP_STRICT=1 strict mode; see docs/MAP.md)"
            );
        } else {
            eprintln!("[server] map validation: {summary} (continuing; see docs/MAP.md)");
        }
        for issue in &issues {
            eprintln!(
                "[server] mapcheck {:?} voxel {:?}: {}",
                issue.kind, issue.voxel, issue.message
            );
        }
    }
    if fail {
        panic!("[server] strict map validation failed: {summary}");
    }
    issues
}

/// Snap a spawn xz onto the active grid's surface (test map: 1.0 m as
/// before; procedural plateau: 3.25 m). No surface found -> unchanged.
/// Zone centre for a grid: the map centre in metres (test map: the
/// historic WORLD_CENTER (32,32); large400: (200,200)).
pub fn zone_centre_for(grid: &VoxelGrid) -> Vec3 {
    Vec3::new(
        grid.dims.x as f32 * shared::VOXEL_SIZE * 0.5,
        0.0,
        grid.dims.z as f32 * shared::VOXEL_SIZE * 0.5,
    )
}

/// True for grids far bigger than the 64 m test map (large400).
pub fn is_large_grid(grid: &VoxelGrid) -> bool {
    grid.dims.x as f32 * shared::VOXEL_SIZE > 100.0
}

pub fn snap_spawn_to_grid(grid: &VoxelGrid, pos: Vec3) -> Vec3 {
    let top_m = grid.dims.y as f32 * shared::VOXEL_SIZE;
    match grid.ground_height_within(pos, top_m, top_m) {
        Some(y) => Vec3::new(pos.x, y, pos.z),
        None => pos,
    }
}

/// Deterministic spawn spread: golden-angle spiral around map centre,
/// radius 25..125 m, facing the centre. `index` is the 0-based join order.
pub fn spawn_position_for(index: usize) -> (Vec3, f32) {
    // Golden-angle spiral on/around the shared map spawn plateau
    // (centre 32,32 m, lat 1.0 m everywhere on the test map floor).
    // Index 0 == (32,1,32) yaw 0, matching the client's LOCAL_SPAWN so a
    // lone client's first Ack reconciles with ~zero error.
    let angle = index as f32 * 2.399_963;
    let radius = if index == 0 {
        0.0
    } else {
        (1.5 + index as f32 * 0.9).min(8.0)
    };
    let pos = Vec3::new(
        WORLD_CENTER.x + angle.cos() * radius,
        1.0,
        WORLD_CENTER.z + angle.sin() * radius,
    );
    let to_centre = WORLD_CENTER - pos;
    let yaw = (-to_centre.x).atan2(-to_centre.z);
    (pos, yaw)
}

// ---------------------------------------------------------------------------
// Data tables (weapons / skins): parse data/*.ron if found, else defaults
// matching data/weapons.ron and data/skins.ron at skeleton commit ce2ce7a.
// ---------------------------------------------------------------------------

fn candidate_paths(name: &str) -> Vec<std::path::PathBuf> {
    vec![
        std::path::PathBuf::from(format!("data/{name}")),
        std::path::PathBuf::from(format!("../../data/{name}")),
        std::path::PathBuf::from(format!("../data/{name}")),
    ]
}

pub fn default_weapons() -> Vec<WeaponDef> {
    let mk = |id: &str,
              name: &str,
              damage: f32,
              hs: f32,
              interval: f32,
              mag: u32,
              reload: f32,
              range: f32,
              pellets: u32,
              auto: bool| WeaponDef {
        id: id.into(),
        name: name.into(),
        damage,
        headshot_mult: hs,
        fire_interval_s: interval,
        mag_size: mag,
        reload_s: reload,
        range_m: range,
        pellets,
        automatic: auto,
    };
    vec![
        mk("rifle", "Rifle", 25.0, 2.0, 0.12, 30, 1.6, 200.0, 1, true),
        mk(
            "shotgun",
            "Scattergun",
            9.0,
            1.5,
            0.9,
            6,
            2.2,
            60.0,
            8,
            false,
        ),
        mk(
            "sniper", "Longshot", 95.0, 2.0, 1.4, 5, 2.8, 400.0, 1, false,
        ),
        mk(
            "smg",
            "Ripper SMG",
            14.0,
            1.8,
            0.07,
            40,
            1.8,
            120.0,
            1,
            true,
        ),
    ]
}

pub fn default_skins() -> Vec<SkinDef> {
    // Mirrors data/skins.ron (ids/prices only matter server-side).
    let mk = |id: &str, price: u64| SkinDef {
        id: id.into(),
        name: id.into(),
        archetype: String::new(),
        rarity: shared::Rarity::Common,
        price_tokens: price,
        mesh_ref: String::new(),
        palette_index: 0,
        atlas_index: 0,
        licensed: false,
        license_ref: String::new(),
    };
    vec![
        mk("ninja_base", 0),
        mk("ninja_crimson", 300),
        mk("mecha_base", 800),
        mk("magical_girl_base", 800),
        mk("marine_base", 400),
        mk("samurai_base", 1500),
    ]
}

fn load_weapons() -> Vec<WeaponDef> {
    for p in candidate_paths("weapons.ron") {
        if let Ok(s) = std::fs::read_to_string(&p)
            && let Ok(v) = ron::from_str::<Vec<WeaponDef>>(&s)
            && !v.is_empty()
        {
            return v;
        }
    }
    default_weapons()
}

fn load_skins() -> Vec<SkinDef> {
    for p in candidate_paths("skins.ron") {
        if let Ok(s) = std::fs::read_to_string(&p)
            && let Ok(v) = ron::from_str::<Vec<SkinDef>>(&s)
            && !v.is_empty()
        {
            return v;
        }
    }
    default_skins()
}

fn load_config() -> Config {
    for p in candidate_paths("config.ron") {
        if let Ok(c) = Config::load(&p) {
            return c;
        }
    }
    Config::default()
}

// ---------------------------------------------------------------------------
// Small deterministic RNG (xorshift64*) — no rand crate on the server.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Lcg(pub u64);

impl Lcg {
    pub fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// Uniform in [0, n); n==0 returns 0.
    pub fn next_range(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next_u64() % n }
    }
    pub fn next_f32(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }
}

// ---------------------------------------------------------------------------
// Outgoing routing
// ---------------------------------------------------------------------------

/// A server message addressed to one player (the transport looks the
/// player up by id; see `main.rs`).
#[derive(Debug, Clone, PartialEq)]
pub struct Outgoing {
    pub to: u16,
    pub msg: ServerMsg,
}

impl Outgoing {
    fn new(to: u16, msg: ServerMsg) -> Self {
        Self { to, msg }
    }
}

/// Encode a server message into one or more <=1200 B packets. Snapshots
/// are chunked by splitting the players vec (each chunk re-encoded);
/// any other oversize message is dropped with a log line.
pub fn encode_server_chunked(msg: &ServerMsg) -> Vec<Vec<u8>> {
    let bytes = encode_server(msg);
    if bytes.len() <= shared::MAX_PACKET_BYTES {
        return vec![bytes];
    }
    if let ServerMsg::Snapshot {
        server_time,
        players,
    } = msg
    {
        let mut out = Vec::new();
        let mut chunk: Vec<SnapshotPlayer> = Vec::new();
        for p in players {
            chunk.push(p.clone());
            let probe = ServerMsg::Snapshot {
                server_time: *server_time,
                players: chunk.clone(),
            };
            if encode_server(&probe).len() > shared::MAX_PACKET_BYTES {
                chunk.pop();
                if chunk.is_empty() {
                    eprintln!("[server] dropping single oversize snapshot player");
                    continue;
                }
                out.push(encode_server(&ServerMsg::Snapshot {
                    server_time: *server_time,
                    players: std::mem::take(&mut chunk),
                }));
                chunk.push(p.clone());
            }
        }
        if !chunk.is_empty() {
            out.push(encode_server(&ServerMsg::Snapshot {
                server_time: *server_time,
                players: chunk,
            }));
        }
        return out;
    }
    eprintln!("[server] dropping oversize packet ({} bytes)", bytes.len());
    Vec::new()
}

// ---------------------------------------------------------------------------
// Players
// ---------------------------------------------------------------------------

/// Server-authoritative per-weapon ammo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeaponAmmo {
    pub ammo_left: u32,
    /// Tick at which the reload completes; `None` = not reloading.
    pub reloading_until_tick: Option<u64>,
}

impl WeaponAmmo {
    fn full(mag_size: u32) -> Self {
        Self {
            ammo_left: mag_size,
            reloading_until_tick: None,
        }
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)] // addr/spawn_index are transport/API surface for main.rs
pub struct PlayerEntry {
    pub id: u16,
    pub name: String,
    pub addr: Option<SocketAddr>,
    pub state: PlayerState,
    /// Accepted, not-yet-processed inputs (seq order).
    pub input_queue: VecDeque<PlayerInput>,
    /// Next expected input seq; None until the first accepted input.
    pub next_seq: Option<u32>,
    pub last_input: Option<PlayerInput>,
    pub last_processed_seq: u32,
    pub has_processed: bool,
    /// Consecutive ticks spent repeating `last_input` (cap 5, then neutral).
    pub repeat_count: u32,
    pub violations: u32,
    /// Rate-limit budget for the current tick window.
    pub budget_tick: u64,
    pub accepted_this_tick: u32,
    /// Grapple bookkeeping.
    pub last_grapple_held: bool,
    pub last_grapple_reject_tick: Option<u64>,
    pub grapple_attempts: u32,
    pub grapple_confirms: u32,
    pub grapple_rejects: u32,
    pub grapple_rejects_suppressed: u32,
    /// Per-weapon last accepted shot tick (fire-rate enforcement).
    pub last_shot_by_weapon: HashMap<String, u64>,
    pub shots_fired: u32,
    pub shots_hit: u32,
    pub kills: u32,
    pub spawn_index: usize,
    /// Lobby ready flag (meaningful in Lobby/Ended states).
    pub ready: bool,
    /// Equipped weapon (must be in `owned_weapons`); manual `Reload`
    /// targets this weapon and `Fire` is only accepted for it.
    pub current_weapon: String,
    /// Owned weapon ids in slot order (slot 1 first, max
    /// `MAX_OWNED_WEAPONS`). Starts with the first catalog weapon.
    pub owned_weapons: Vec<String>,
    /// Weapon equipped before `current_weapon` (empty = none yet);
    /// target of `SwitchWeaponPrevious` (Q).
    pub previous_weapon: String,
    /// Tick of the last accepted switch (switch-cooldown gate).
    pub last_switch_tick: Option<u64>,
    /// Tick of the last successful pickup (pickup-cooldown gate).
    pub last_pickup_tick: Option<u64>,
    /// Per-weapon magazine state, keyed by weapon id.
    pub ammo: HashMap<String, WeaponAmmo>,
}

impl PlayerEntry {
    fn new(
        id: u16,
        name: String,
        addr: Option<SocketAddr>,
        state: PlayerState,
        spawn_index: usize,
        weapons: &[WeaponDef],
    ) -> Self {
        let ammo = weapons
            .iter()
            .map(|w| (w.id.clone(), WeaponAmmo::full(w.mag_size)))
            .collect();
        let current_weapon = weapons
            .first()
            .map(|w| w.id.clone())
            .unwrap_or_else(|| "rifle".to_string());
        let owned_weapons = vec![current_weapon.clone()];
        Self {
            id,
            name,
            addr,
            state,
            input_queue: VecDeque::new(),
            next_seq: None,
            last_input: None,
            last_processed_seq: 0,
            has_processed: false,
            repeat_count: 0,
            violations: 0,
            budget_tick: 0,
            accepted_this_tick: 0,
            last_grapple_held: false,
            last_grapple_reject_tick: None,
            grapple_attempts: 0,
            grapple_confirms: 0,
            grapple_rejects: 0,
            grapple_rejects_suppressed: 0,
            last_shot_by_weapon: HashMap::new(),
            shots_fired: 0,
            shots_hit: 0,
            kills: 0,
            spawn_index,
            ready: false,
            current_weapon,
            owned_weapons,
            previous_weapon: String::new(),
            last_switch_tick: None,
            last_pickup_tick: None,
            ammo,
        }
    }
}

// ---------------------------------------------------------------------------
// ServerSim
// ---------------------------------------------------------------------------

/// Authoritative simulation. Drive with `handle_client_msg` for network
/// traffic and `tick()` once per 1/60 s.
pub struct ServerSim {
    pub cfg: Config,
    pub world: VoxelGrid,
    /// BRMP embedded spawns as authored (feet positions, unsnapped):
    /// `Some` exactly in `BR_MAP_FILE` mode (empty when the file
    /// embeds none), `None` in generated modes. A non-empty set is
    /// the join-order spawn source (index modulo len, see
    /// `spawn_pos_yaw_impl`); startup validation checks the same set.
    pub brmp_spawn_points: Option<Vec<Vec3>>,
    /// BRMP embedded loot points as authored (unsnapped): `Some`
    /// exactly in `BR_MAP_FILE` mode (empty when the file embeds
    /// none), `None` in generated modes. A non-empty set is the
    /// floor-loot placement source (snapped at build/reset, see
    /// [`build_loot_on_grid_with_embedded`]); empty/`None` keeps
    /// the derived grid loot.
    pub brmp_loot_points: Option<Vec<Vec3>>,
    pub zone: ZoneState,
    /// BTreeMap: deterministic iteration order (bots reproducibility).
    pub players: BTreeMap<u16, PlayerEntry>,
    pub tick_count: u64,
    pub history: LagCompHistory,
    pub weapons: Vec<WeaponDef>,
    /// Floor-loot entities for this match (see [`build_loot_on_grid_with_embedded`]).
    pub loot: Vec<LootEntity>,
    pub skins: Vec<SkinDef>,
    /// Wallet/inventory persistence (shared `Store` trait, SQLite impl).
    /// Player key is the decimal player id, as in the former stub wallet.
    /// `Mutex` because rusqlite's `Connection` is `Send` but not `Sync`,
    /// and the Bevy `Resource` wrapping this sim requires `Sync`; the
    /// lock is only ever held for one short store call.
    pub store: std::sync::Mutex<SqliteStore>,
    pub match_ended: bool,
    pub death_count: u64,
    /// Lobby state machine: 0=Lobby, 1=Countdown, 2=Live, 3=Ended.
    pub match_state: u8,
    /// Ticks left in Countdown; 0 outside Countdown.
    pub countdown_ticks: u64,
    /// Unix-day number at sim construction (0 for tests/bots). Shop/audit
    /// day = `day_offset + tick_count / (tick_rate * 86400)`; at the
    /// default 60 Hz that is `day_offset + tick_count / (60 * 86400)`.
    pub day_offset: u64,
    next_id: u16,
    snapshot_round: u64,
    /// Messages generated outside a handler return path (join/leave lobby
    /// broadcasts from `add_player`/`remove_player`); drained at the head
    /// of `handle_client_msg`/`tick` returns.
    pending_out: Vec<Outgoing>,
    /// Live in-match bots (UDP server only; empty in tests/harness).
    /// Driven inside [`Self::tick`] via the same BotClient brain the
    /// headless harness uses, so bots are ordinary server players.
    pub bots: Vec<BotClient>,
}

impl ServerSim {
    /// Production UDP entry point: file-backed store from `BR_DB` env
    /// (default [`DEFAULT_DB_PATH`]), lobby state machine, real unix-day
    /// offset. Used only by `main.rs` — tests and the bot harness must use
    /// [`Self::with_data`]/[`Self::with_store`] (in-memory, no file DB).
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::new_with_lobby()
    }

    /// Lobby-state sim with a file-backed store (production UDP path).
    pub fn new_with_lobby() -> Self {
        let path = default_db_path();
        let store =
            SqliteStore::open(&path).unwrap_or_else(|e| panic!("open sqlite store {path}: {e}"));
        let mut sim = Self::with_lobby_store(load_config(), load_weapons(), load_skins(), store);
        sim.day_offset = unix_day_now();
        sim
    }

    /// In-memory store, starting **Live** (state 2): the compat path for
    /// unit tests and the bot harness, whose setups drive ticks/movement
    /// directly without a lobby ready flow. Day offset 0.
    pub fn with_data(cfg: Config, weapons: Vec<WeaponDef>, skins: Vec<SkinDef>) -> Self {
        let store = SqliteStore::open_in_memory().expect("in-memory sqlite store opens");
        Self::with_store(cfg, weapons, skins, store)
    }

    /// Given store, starting **Live** (state 2) — see [`Self::with_data`].
    pub fn with_store(
        cfg: Config,
        weapons: Vec<WeaponDef>,
        skins: Vec<SkinDef>,
        store: SqliteStore,
    ) -> Self {
        Self::build(cfg, weapons, skins, store, MATCH_STATE_LIVE)
    }

    /// Given store, starting in **Lobby** (state 0) — production UDP path;
    /// players Ready up, then Countdown -> Live (`MatchStart`).
    pub fn with_lobby_store(
        cfg: Config,
        weapons: Vec<WeaponDef>,
        skins: Vec<SkinDef>,
        store: SqliteStore,
    ) -> Self {
        Self::build(cfg, weapons, skins, store, MATCH_STATE_LOBBY)
    }

    fn build(
        mut cfg: Config,
        weapons: Vec<WeaponDef>,
        skins: Vec<SkinDef>,
        store: SqliteStore,
        match_state: u8,
    ) -> Self {
        let (world, brmp_spawn_points, brmp_loot_points) =
            build_server_world_with_spawns_and_loot();
        // Zone scale follows the map: 40 m start on the 64 m test maps;
        // 160 m on large400 (plan config's 200 m suits the final map).
        cfg.zone_start_radius = if is_large_grid(&world) { 160.0 } else { 40.0 };
        let zone = ZoneState::new(&cfg, zone_centre_for(&world));
        // Embedded BRMP loot (non-empty, BR_MAP_FILE mode only) wins
        // over the derived grid table; empty keeps derived exactly.
        let loot = build_loot_on_grid_with_embedded(
            &weapons,
            &world,
            brmp_loot_points.as_deref().unwrap_or(&[]),
        );
        // Startup validation (docs/MAP.md): warn-only by default
        // logging mapcheck issues for the snapped join spawns plus,
        // in BRMP mode, the as-authored embedded loot points
        // (`brmp_loot_points` verbatim — NOT the snapped `loot`
        // entities above; see `validate_startup_map_with_loot` for
        // the raw-vs-snapped decision); under opt-in BR_MAP_STRICT
        // the log fn panics on errors, loot errors included
        // (shipped maps fail fast at boot — see
        // log_startup_map_validation_with_loot). In BRMP mode with
        // embedded spawns the validated spawn set is that same
        // embedded set (snapped), not `max_players` spiral points;
        // every other mode validates the `max_players` derivation
        // exactly as before. `brmp_loot_points` is `None`/empty in
        // generated modes and for files embedding no loot, so those
        // modes validate no loot (derived loot is not validated,
        // matching mapcheck `--active` on generated kinds).
        let startup_spawns: Vec<Vec3> = match &brmp_spawn_points {
            Some(embedded) if !embedded.is_empty() => embedded
                .iter()
                .map(|p| snap_spawn_to_grid(&world, *p))
                .collect(),
            _ => (0..cfg.max_players)
                .map(|i| {
                    snap_spawn_to_grid(
                        &world,
                        Self::spawn_pos_yaw_impl(&world, brmp_spawn_points.as_deref(), i).0,
                    )
                })
                .collect(),
        };
        let _ = log_startup_map_validation_with_loot(
            &world,
            &startup_spawns,
            brmp_loot_points.as_deref().unwrap_or(&[]),
        );
        Self {
            cfg,
            world,
            brmp_spawn_points,
            brmp_loot_points,
            zone,
            players: BTreeMap::new(),
            tick_count: 0,
            history: LagCompHistory::default(),
            weapons,
            loot,
            skins,
            store: std::sync::Mutex::new(store),
            match_ended: false,
            death_count: 0,
            match_state,
            countdown_ticks: 0,
            day_offset: 0,
            next_id: 1,
            snapshot_round: 0,
            pending_out: Vec::new(),
            bots: Vec::new(),
        }
    }

    fn lock_store(&self) -> std::sync::MutexGuard<'_, SqliteStore> {
        self.store.lock().expect("store mutex poisoned")
    }

    /// Current shop/audit day: `day_offset + tick_count / (60*86400)` at
    /// the default tick rate (server-day counter starting at day 0 for
    /// tests; `new()` offsets it by the real unix day at startup).
    pub fn current_day(&self) -> u64 {
        let ticks_per_day = u64::from(self.cfg.tick_rate.max(1)) * 86_400;
        self.day_offset + self.tick_count / ticks_per_day
    }

    pub fn server_time(&self) -> f32 {
        self.tick_count as f32 * self.cfg.tick_dt()
    }

    pub fn dt(&self) -> f32 {
        self.cfg.tick_dt()
    }

    /// Join a player at the next deterministic spawn slot. Returns None
    /// when the match is full (`Config::max_players`).
    pub fn add_player(&mut self, name: String, addr: Option<SocketAddr>) -> Option<u16> {
        if self.players.len() >= self.cfg.max_players {
            eprintln!(
                "[server] join rejected: match full ({})",
                self.cfg.max_players
            );
            return None;
        }
        let id = self.next_id;
        self.next_id += 1;
        let spawn_index = self.players.len();
        let (pos, yaw) =
            Self::spawn_pos_yaw_impl(&self.world, self.brmp_spawn_points.as_deref(), spawn_index);
        let pos = snap_spawn_to_grid(&self.world, pos);
        let state = PlayerState::spawn(pos, yaw, &self.cfg);
        let weapons = self.weapons.clone();
        self.players.insert(
            id,
            PlayerEntry::new(id, name, addr, state, spawn_index, &weapons),
        );
        // Join-grant: a fresh wallet (balance 0) receives the 1000-token
        // starting balance exactly once; returning players keep theirs.
        let key = id.to_string();
        let day = self.current_day();
        {
            let mut store = self.lock_store();
            if store.balance(&key) == 0
                && let Err(e) = store.grant(&key, 1000, "join-grant", day)
            {
                eprintln!("[server] join-grant for player {id} failed: {e}");
            }
        }
        let update = self.lobby_broadcast();
        self.pending_out.extend(update);
        // Late joiner into a Live match: sync inventory + remaining loot.
        if self.match_state == MATCH_STATE_LIVE {
            if let Some(entry) = self.players.get(&id) {
                self.pending_out.push(Self::weapon_state_out(entry));
            }
            self.pending_out
                .push(Outgoing::new(id, self.loot_spawn_msg()));
        }
        Some(id)
    }

    #[allow(dead_code)] // API for transport disconnect handling
    pub fn remove_player(&mut self, id: u16) {
        self.players.remove(&id);
        // Wallet/owned rows persist in the store (keyed by player id);
        // they are deliberately not deleted on disconnect.
        let update = self.lobby_broadcast();
        self.pending_out.extend(update);
    }

    pub fn player(&self, id: u16) -> Option<&PlayerEntry> {
        self.players.get(&id)
    }

    #[allow(dead_code)] // used by tests / economy wiring
    pub fn wallet_balance(&self, id: u16) -> u64 {
        self.lock_store().balance(&id.to_string())
    }

    #[allow(dead_code)]
    pub fn owned_skins(&self, id: u16) -> Vec<String> {
        self.lock_store().owned(&id.to_string())
    }

    // -- lobby helpers ------------------------------------------------------

    fn lobby_broadcast(&self) -> Vec<Outgoing> {
        let ready: Vec<u16> = self
            .players
            .values()
            .filter(|p| p.ready)
            .map(|p| p.id)
            .collect();
        let total = self.players.len() as u16;
        let state = self.match_state;
        self.players
            .keys()
            .map(|&to| {
                Outgoing::new(
                    to,
                    ServerMsg::Reliable(ReliableServerEvent::LobbyUpdate {
                        ready: ready.clone(),
                        total,
                        state,
                    }),
                )
            })
            .collect()
    }

    fn all_ready(&self) -> bool {
        !self.players.is_empty() && self.players.values().all(|p| p.ready)
    }

    /// Lobby -> Countdown when every joined player is ready (>= 1).
    /// Returns the state-change broadcast, or empty if not transitioning.
    fn try_start_countdown(&mut self) -> Vec<Outgoing> {
        if self.match_state != MATCH_STATE_LOBBY || !self.all_ready() {
            return Vec::new();
        }
        self.match_state = MATCH_STATE_COUNTDOWN;
        self.countdown_ticks = COUNTDOWN_TICKS;
        self.lobby_broadcast()
    }

    fn reset_players_to_spawns(&mut self) {
        let weapons = self.weapons.clone();
        for entry in self.players.values_mut() {
            let (pos, yaw) = Self::spawn_pos_yaw_impl(
                &self.world,
                self.brmp_spawn_points.as_deref(),
                entry.spawn_index,
            );
            let pos = snap_spawn_to_grid(&self.world, pos);
            entry.state = PlayerState::spawn(pos, yaw, &self.cfg);
            entry.ready = false;
            for w in &weapons {
                entry
                    .ammo
                    .insert(w.id.clone(), WeaponAmmo::full(w.mag_size));
            }
            entry.current_weapon = weapons
                .first()
                .map(|w| w.id.clone())
                .unwrap_or_else(|| "rifle".to_string());
            // Fresh match inventory: starter weapon only, no previous,
            // cooldowns cleared. Loot respawns below for everyone.
            entry.owned_weapons = vec![entry.current_weapon.clone()];
            entry.previous_weapon = String::new();
            entry.last_switch_tick = None;
            entry.last_pickup_tick = None;
            entry.input_queue.clear();
        }
        // Same placement rule as construction: embedded BRMP loot
        // when the file provided any, derived grid loot otherwise.
        let embedded_loot = self.brmp_loot_points.clone();
        self.loot = build_loot_on_grid_with_embedded(
            &weapons,
            &self.world,
            embedded_loot.as_deref().unwrap_or(&[]),
        );
    }

    /// Countdown -> Live: fresh zone, players reset to spawns, ready
    /// cleared, `MatchStart` emitted once per player.
    fn start_live(&mut self) -> Vec<Outgoing> {
        self.match_state = MATCH_STATE_LIVE;
        self.countdown_ticks = 0;
        self.match_ended = false;
        self.death_count = 0;
        self.zone = ZoneState::new(&self.cfg, zone_centre_for(&self.world));
        self.reset_players_to_spawns();
        let mut out = self.lobby_broadcast();
        for &pid in self.players.keys() {
            out.push(Outgoing::new(
                pid,
                ServerMsg::Reliable(ReliableServerEvent::MatchStart { seed: MATCH_SEED }),
            ));
        }
        // Fresh inventories + full loot table at match start.
        for entry in self.players.values() {
            out.push(Self::weapon_state_out(entry));
        }
        let loot_msg = self.loot_spawn_msg();
        for &pid in self.players.keys() {
            out.push(Outgoing::new(pid, loot_msg.clone()));
        }
        out
    }

    /// Ended -> Lobby (rematch): fresh zone, players reset, ready cleared.
    fn reset_to_lobby(&mut self) -> Vec<Outgoing> {
        self.match_state = MATCH_STATE_LOBBY;
        self.countdown_ticks = 0;
        self.match_ended = false;
        self.death_count = 0;
        self.zone = ZoneState::new(&self.cfg, zone_centre_for(&self.world));
        self.reset_players_to_spawns();
        self.lobby_broadcast()
    }

    // -- ammo helpers -------------------------------------------------------

    fn reload_ticks(&self, weapon: &WeaponDef) -> u64 {
        ((weapon.reload_s / self.cfg.tick_dt()).ceil() as u64).max(1)
    }

    /// Start a reload if the magazine is not full and none is running.
    /// Returns true when a reload was started. (Free of `&self` so callers
    /// holding a `&mut PlayerEntry` borrow can call it.)
    fn start_reload(entry: &mut PlayerEntry, weapon: &WeaponDef, tick: u64, duration: u64) -> bool {
        let ammo = entry
            .ammo
            .entry(weapon.id.clone())
            .or_insert_with(|| WeaponAmmo::full(weapon.mag_size));
        if ammo.reloading_until_tick.is_some() || ammo.ammo_left >= weapon.mag_size {
            return false;
        }
        ammo.reloading_until_tick = Some(tick + duration);
        true
    }

    /// Authoritative inventory snapshot for one player (their own
    /// `WeaponState`): owned slots in order with per-weapon ammo.
    fn weapon_state_out(entry: &PlayerEntry) -> Outgoing {
        let slots = entry
            .owned_weapons
            .iter()
            .map(|wid| {
                let (ammo_left, reloading) = entry
                    .ammo
                    .get(wid)
                    .map(|a| (a.ammo_left, a.reloading_until_tick.is_some()))
                    .unwrap_or((0, false));
                WeaponSlotState {
                    weapon_id: wid.clone(),
                    ammo_left,
                    reloading,
                }
            })
            .collect();
        Outgoing::new(
            entry.id,
            ServerMsg::Reliable(ReliableServerEvent::WeaponState {
                equipped: entry.current_weapon.clone(),
                previous: entry.previous_weapon.clone(),
                slots,
            }),
        )
    }

    fn weapon_state_for(&self, id: u16) -> Vec<Outgoing> {
        self.players
            .get(&id)
            .map(|e| vec![Self::weapon_state_out(e)])
            .unwrap_or_default()
    }

    /// Current (untaken) loot as a `LootSpawn` wire message.
    fn loot_spawn_msg(&self) -> ServerMsg {
        ServerMsg::Reliable(ReliableServerEvent::LootSpawn {
            items: self
                .loot
                .iter()
                .filter(|l| !l.taken)
                .map(|l| LootItem {
                    loot_id: l.loot_id,
                    weapon_id: l.weapon_id.clone(),
                    pos_cm: [
                        quantize_cm(l.pos.x),
                        quantize_cm(l.pos.y),
                        quantize_cm(l.pos.z),
                    ],
                    ammo_left: l.ammo_left,
                })
                .collect(),
        })
    }

    /// Weapon switch (slot key or Q/previous). Accepted only when the
    /// match is Live, the player is alive, the target is owned, and the
    /// switch cooldown has elapsed; every outcome resyncs the owner
    /// with `WeaponState` so the client fire path can follow the
    /// server. Switching does not cancel any running reload.
    fn handle_switch(&mut self, id: u16, target: Option<&str>) -> Vec<Outgoing> {
        let Some(entry) = self.players.get(&id) else {
            return Vec::new();
        };
        let (current, previous, alive, owned, last_switch) = (
            entry.current_weapon.clone(),
            entry.previous_weapon.clone(),
            entry.state.alive,
            entry.owned_weapons.clone(),
            entry.last_switch_tick,
        );
        if self.match_state != MATCH_STATE_LIVE || !alive {
            return self.weapon_state_for(id);
        }
        let target_id = match target {
            Some(t) => t.to_string(),
            None => {
                if previous.is_empty() {
                    return self.weapon_state_for(id);
                }
                previous
            }
        };
        if target_id == current {
            return self.weapon_state_for(id);
        }
        if !owned.contains(&target_id) {
            if let Some(e) = self.players.get_mut(&id) {
                e.violations += 1;
            }
            eprintln!("[server] player {id} switch to unowned weapon {target_id:?} rejected");
            return self.weapon_state_for(id);
        }
        let tick = self.tick_count;
        if last_switch.is_some_and(|t| tick.saturating_sub(t) < SWITCH_COOLDOWN_TICKS) {
            return self.weapon_state_for(id);
        }
        let entry = self.players.get_mut(&id).expect("checked above");
        entry.previous_weapon = current;
        entry.current_weapon = target_id;
        entry.last_switch_tick = Some(tick);
        self.weapon_state_for(id)
    }

    /// Floor-loot pickup. Validated server-side: Live + alive + pickup
    /// cooldown + loot exists/untaken + 3D range
    /// ([`LOOT_PICKUP_RANGE_M`]) + line of sight from the eye to the
    /// loot point (static-world raycast). Ammo/inventory rules are
    /// documented at [`LootEntity`]. On success: `LootPickupResult`
    /// ok + `WeaponState` to the picker, `LootDespawn` to everyone.
    fn handle_pickup(&mut self, id: u16, loot_id: u32) -> Vec<Outgoing> {
        let result = |ok: bool, reason: &str| {
            vec![Outgoing::new(
                id,
                ServerMsg::Reliable(ReliableServerEvent::LootPickupResult {
                    loot_id,
                    ok,
                    reason: reason.to_string(),
                }),
            )]
        };
        // Read-only validation phase (copies out everything needed).
        let (loot_pos, weapon_id, loot_ammo, eye, owned_new, inventory_full) = {
            let Some(entry) = self.players.get(&id) else {
                return result(false, "unknown player");
            };
            if self.match_state != MATCH_STATE_LIVE {
                return result(false, "match not live");
            }
            if !entry.state.alive {
                return result(false, "dead");
            }
            if entry
                .last_pickup_tick
                .is_some_and(|t| self.tick_count.saturating_sub(t) < PICKUP_COOLDOWN_TICKS)
            {
                return result(false, "pickup cooldown");
            }
            let Some(loot) = self.loot.iter().find(|l| l.loot_id == loot_id) else {
                return result(false, "unknown loot");
            };
            if loot.taken {
                return result(false, "already taken");
            }
            if entry.state.pos.distance(loot.pos) > LOOT_PICKUP_RANGE_M {
                return result(false, "out of range");
            }
            // LOS: eye -> loot point (slightly above the floor surface)
            // must not be blocked by static world before the point.
            let target = loot.pos + Vec3::new(0.0, 0.3, 0.0);
            let eye = entry.state.eye_pos();
            let to = target - eye;
            let dist = to.length();
            if dist > 1e-4
                && let Some(hit) = self.world.raycast(eye, to / dist, dist)
                && hit.dist < dist - 0.25
            {
                return result(false, "no line of sight");
            }
            let owned_new = !entry.owned_weapons.contains(&loot.weapon_id);
            let inventory_full = owned_new && entry.owned_weapons.len() >= MAX_OWNED_WEAPONS;
            (
                loot.pos,
                loot.weapon_id.clone(),
                loot.ammo_left,
                eye,
                owned_new,
                inventory_full,
            )
        };
        let _ = (loot_pos, eye); // range/LOS already validated above
        if inventory_full {
            return result(false, "inventory full");
        }
        let Some(weapon) = self.weapons.iter().find(|w| w.id == weapon_id).cloned() else {
            return result(false, "unknown weapon");
        };
        // Apply (ammo rules per LootEntity docs), then equip.
        let tick = self.tick_count;
        let state_out = {
            let entry = self.players.get_mut(&id).expect("checked above");
            let ammo = entry
                .ammo
                .entry(weapon_id.clone())
                .or_insert_with(|| WeaponAmmo::full(weapon.mag_size));
            if owned_new {
                ammo.ammo_left = loot_ammo.clamp(1, weapon.mag_size.max(1));
            } else {
                ammo.ammo_left = ammo.ammo_left.max(loot_ammo).min(weapon.mag_size);
            }
            ammo.reloading_until_tick = None;
            if owned_new {
                entry.owned_weapons.push(weapon_id.clone());
            }
            if entry.current_weapon != weapon_id {
                entry.previous_weapon = entry.current_weapon.clone();
                entry.current_weapon = weapon_id.clone();
            }
            entry.last_pickup_tick = Some(tick);
            Self::weapon_state_out(entry)
        };
        if let Some(loot) = self.loot.iter_mut().find(|l| l.loot_id == loot_id) {
            loot.taken = true;
        }
        let mut out = result(true, "ok");
        out.push(state_out);
        let pids: Vec<u16> = self.players.keys().copied().collect();
        for pid in pids {
            out.push(Outgoing::new(
                pid,
                ServerMsg::Reliable(ReliableServerEvent::LootDespawn { loot_id }),
            ));
        }
        out
    }

    #[allow(dead_code)]
    pub fn alive_count(&self) -> usize {
        self.players.values().filter(|p| p.state.alive).count()
    }

    // -- client messages ----------------------------------------------------

    /// Handle one decoded client message from player `id`. Returns
    /// addressed server messages (Welcome/acks are tick-driven; this
    /// returns immediate replies: Pong, Resync, ShopResult, fire verdicts,
    /// and Death/MatchEnd caused by a shot).
    pub fn handle_client_msg(&mut self, id: u16, msg: &ClientMsg) -> Vec<Outgoing> {
        let mut out = std::mem::take(&mut self.pending_out);
        let mut handled = self.handle_client_msg_inner(id, msg);
        out.append(&mut handled);
        let mut queued = std::mem::take(&mut self.pending_out);
        out.append(&mut queued);
        out
    }

    fn handle_client_msg_inner(&mut self, id: u16, msg: &ClientMsg) -> Vec<Outgoing> {
        match msg {
            ClientMsg::Hello { version, name } => {
                if *version != shared::PROTOCOL_VERSION {
                    eprintln!(
                        "[server] kick player {id}: protocol {version} != {}",
                        shared::PROTOCOL_VERSION
                    );
                    return Vec::new(); // kick: no reply (see main.rs)
                }
                match self.players.get_mut(&id) {
                    Some(p) => {
                        if !name.is_empty() {
                            p.name = name.clone();
                        }
                        vec![Outgoing::new(
                            id,
                            ServerMsg::Welcome {
                                player_id: id,
                                protocol: shared::PROTOCOL_VERSION,
                                tick_rate: self.cfg.tick_rate,
                            },
                        )]
                    }
                    None => {
                        // Unknown id + valid Hello: create the player here
                        // (transport pre-creates when it has an addr).
                        match self.add_player(name.clone(), None) {
                            Some(new_id) => vec![Outgoing::new(
                                new_id,
                                ServerMsg::Welcome {
                                    player_id: new_id,
                                    protocol: shared::PROTOCOL_VERSION,
                                    tick_rate: self.cfg.tick_rate,
                                },
                            )],
                            None => Vec::new(),
                        }
                    }
                }
            }
            ClientMsg::InputBatch { inputs } => {
                self.enqueue_inputs(id, inputs);
                Vec::new()
            }
            ClientMsg::Fire {
                seq,
                server_time_estimate,
                origin,
                dir,
                weapon_id,
            } => self.handle_fire(id, *seq, *server_time_estimate, *origin, *dir, weapon_id),
            ClientMsg::Ping { t } => vec![Outgoing::new(
                id,
                ServerMsg::Pong {
                    t: *t,
                    server_time: self.server_time(),
                },
            )],
            ClientMsg::Reliable(ev) => self.handle_reliable(id, ev),
        }
    }

    fn handle_reliable(&mut self, id: u16, ev: &ReliableClientEvent) -> Vec<Outgoing> {
        match ev {
            ReliableClientEvent::RequestResync => {
                let Some(p) = self.players.get(&id) else {
                    return Vec::new();
                };
                let pos = p.state.pos;
                vec![Outgoing::new(
                    id,
                    ServerMsg::Reliable(ReliableServerEvent::Resync {
                        pos_cm: [quantize_cm(pos.x), quantize_cm(pos.y), quantize_cm(pos.z)],
                    }),
                )]
            }
            ReliableClientEvent::Ready => self.handle_ready(id),
            ReliableClientEvent::Reload => self.handle_reload(id),
            ReliableClientEvent::SwitchWeapon { weapon_id } => {
                self.handle_switch(id, Some(weapon_id))
            }
            ReliableClientEvent::SwitchWeaponPrevious => self.handle_switch(id, None),
            ReliableClientEvent::PickupLoot { loot_id } => self.handle_pickup(id, *loot_id),
            ReliableClientEvent::ShopPurchase { skin_id } => {
                // Server-authoritative purchase via the shared store: the
                // `Store::purchase` contract atomically validates the skin
                // exists in the server catalog, is not already owned, and
                // funds suffice, then deducts and grants ownership.
                // (`buy_from_shop` is the slot-based sibling of this same
                // `purchase` call; the client event carries a skin id, so
                // purchase runs against the full server catalog.)
                let result = |ok: bool, reason: String| {
                    Outgoing::new(
                        id,
                        ServerMsg::Reliable(ReliableServerEvent::ShopResult {
                            skin_id: skin_id.clone(),
                            ok,
                            reason,
                        }),
                    )
                };
                if !self.players.contains_key(&id) {
                    return vec![result(false, "unknown player".to_string())];
                }
                let day = self.current_day();
                let key = id.to_string();
                match shared::data::purchase_skin(
                    &mut *self.lock_store(),
                    &key,
                    skin_id,
                    day,
                    &self.skins,
                ) {
                    Ok(_) => vec![result(true, "ok".to_string())],
                    Err(e) => vec![result(false, e)],
                }
            }
        }
    }

    /// Ready toggles the player's lobby ready flag. Only meaningful in
    /// Lobby (all-ready starts Countdown) and Ended (all-ready resets to
    /// Lobby for a rematch); ignored in Countdown/Live. Every ready-change
    /// or resulting state-change broadcasts `LobbyUpdate` to all players.
    fn handle_ready(&mut self, id: u16) -> Vec<Outgoing> {
        if !matches!(self.match_state, MATCH_STATE_LOBBY | MATCH_STATE_ENDED) {
            return Vec::new();
        }
        let Some(entry) = self.players.get_mut(&id) else {
            return Vec::new();
        };
        entry.ready = !entry.ready;
        match self.match_state {
            MATCH_STATE_LOBBY => {
                let started = self.try_start_countdown();
                if !started.is_empty() {
                    started
                } else {
                    self.lobby_broadcast()
                }
            }
            MATCH_STATE_ENDED => {
                if self.all_ready() {
                    self.reset_to_lobby()
                } else {
                    self.lobby_broadcast()
                }
            }
            _ => Vec::new(),
        }
    }

    /// Manual reload of the player's equipped weapon. No-op when the magazine is full
    /// or a reload is already running; on acceptance the owner gets
    /// `AmmoUpdate { reloading: true }`.
    fn handle_reload(&mut self, id: u16) -> Vec<Outgoing> {
        let Some(weapon_id) = self.players.get(&id).map(|p| p.current_weapon.clone()) else {
            return Vec::new();
        };
        let Some(weapon) = self.weapons.iter().find(|w| w.id == weapon_id).cloned() else {
            return Vec::new();
        };
        let tick = self.tick_count;
        let duration = self.reload_ticks(&weapon);
        let entry = self.players.get_mut(&id).expect("checked above");
        if !Self::start_reload(entry, &weapon, tick, duration) {
            return Vec::new();
        }
        let ammo_left = entry
            .ammo
            .get(&weapon.id)
            .map(|a| a.ammo_left)
            .unwrap_or(weapon.mag_size);
        vec![Outgoing::new(
            id,
            ServerMsg::Reliable(ReliableServerEvent::AmmoUpdate {
                ammo_left,
                reloading: true,
            }),
        )]
    }

    /// Input queue logic (inline, plan NETCODE/Server):
    /// strict seq order, duplicates/old ignored, seq jump > 60 rejected
    /// and flagged, at most 2 new inputs accepted per tick window.
    fn enqueue_inputs(&mut self, id: u16, inputs: &[PlayerInput]) {
        let tick = self.tick_count;
        let cap = self.cfg.pending_cap;
        let Some(entry) = self.players.get_mut(&id) else {
            return;
        };
        if entry.budget_tick != tick {
            entry.budget_tick = tick;
            entry.accepted_this_tick = 0;
        }
        for raw in inputs {
            let inp = raw.sanitized();
            if let Some(expected) = entry.next_seq {
                if inp.seq < expected {
                    continue; // duplicate / old: ignore silently
                }
                if inp.seq - expected > 60 {
                    entry.violations += 1;
                    eprintln!(
                        "[server] player {id} seq jump {} -> {} rejected (violation {})",
                        expected, inp.seq, entry.violations
                    );
                    continue;
                }
            }
            // Arrival-rate budget: client sends every 2 ticks with last-3
            // redundancy, and socket drains can deliver several batches in
            // one window (scheduling bursts are legitimate). Duplicates are
            // already filtered by seq above; the real flood guards are the
            // seq-jump (>60) and queue-cap checks. Budget 16/window leaves
            // huge headroom over the legit ~1 new input/tick average while
            // still rejecting a genuine flood sender.
            if entry.accepted_this_tick >= 16 {
                entry.violations += 1;
                if entry.violations <= 3 || entry.violations % 60 == 0 {
                    eprintln!(
                        "[server] player {id} input flood: >16 inputs/window rejected (violation {})",
                        entry.violations
                    );
                }
                continue;
            }
            if entry.input_queue.len() >= cap {
                entry.violations += 1;
                eprintln!("[server] player {id} input queue full, rejected");
                continue;
            }
            entry.next_seq = Some(inp.seq.wrapping_add(1));
            entry.accepted_this_tick += 1;
            entry.input_queue.push_back(inp);
        }
    }

    /// Hitscan fire resolution with lag compensation (plan SHOOTING):
    /// rewind clamped to `Config::max_rewind_ms` (250 ms), origin checked
    /// against the shooter's server eye position (1 m tolerance), static
    /// world raycast compared against rewound body/head AABBs by distance,
    /// per-weapon fire rate enforced.
    fn handle_fire(
        &mut self,
        id: u16,
        seq: u32,
        server_time_estimate: f32,
        origin: Vec3,
        dir: Vec3,
        weapon_id: &str,
    ) -> Vec<Outgoing> {
        let Some(weapon) = self.weapons.iter().find(|w| w.id == weapon_id).cloned() else {
            eprintln!("[server] player {id} fire unknown weapon {weapon_id:?}");
            return vec![Outgoing::new(
                id,
                ServerMsg::Reliable(ReliableServerEvent::HitRetract { seq }),
            )];
        };
        let (shooter_eye, shooter_alive) = match self.players.get(&id) {
            Some(p) => (p.state.eye_pos(), p.state.alive),
            None => return Vec::new(),
        };
        if !shooter_alive {
            return Vec::new();
        }
        // Lobby/Countdown/Ended: firing is frozen — always retract.
        if self.match_state != MATCH_STATE_LIVE {
            return vec![Outgoing::new(
                id,
                ServerMsg::Reliable(ReliableServerEvent::HitRetract { seq }),
            )];
        }
        // Equipped-weapon gate: clients may only fire the weapon the
        // server inventory has equipped (switch first, then fire).
        // Firing an owned-but-holstered or unowned weapon retracts.
        if !self
            .players
            .get(&id)
            .is_some_and(|p| p.current_weapon == weapon.id)
        {
            if let Some(p) = self.players.get_mut(&id) {
                p.violations += 1;
            }
            eprintln!("[server] player {id} fire with non-equipped weapon {weapon_id:?} rejected");
            return vec![Outgoing::new(
                id,
                ServerMsg::Reliable(ReliableServerEvent::HitRetract { seq }),
            )];
        }
        if !origin.is_finite() || !dir.is_finite() || dir.length_squared() < 1e-6 {
            return vec![Outgoing::new(
                id,
                ServerMsg::Reliable(ReliableServerEvent::HitRetract { seq }),
            )];
        }
        let dir = dir.normalize();
        // Origin validation: within 1 m of server eye, else retract.
        if origin.distance(shooter_eye) > 1.0 {
            eprintln!(
                "[server] player {id} fire origin spoof: {:?} vs eye {:?}",
                origin, shooter_eye
            );
            if let Some(p) = self.players.get_mut(&id) {
                p.violations += 1;
            }
            return vec![Outgoing::new(
                id,
                ServerMsg::Reliable(ReliableServerEvent::HitRetract { seq }),
            )];
        }
        // Ammo gate (server-authoritative): reloading or empty magazine
        // retracts without consuming a shot; an empty trigger pull starts
        // the reload. Completion refills in `tick()`.
        {
            let tick = self.tick_count;
            let duration = self.reload_ticks(&weapon);
            let p = self.players.get_mut(&id).expect("shooter exists");
            let ammo = p
                .ammo
                .entry(weapon.id.clone())
                .or_insert_with(|| WeaponAmmo::full(weapon.mag_size));
            let reloading = ammo.reloading_until_tick.is_some_and(|until| tick < until);
            if reloading {
                return vec![Outgoing::new(
                    id,
                    ServerMsg::Reliable(ReliableServerEvent::HitRetract { seq }),
                )];
            }
            if ammo.reloading_until_tick.is_some() {
                // Expired between ticks (tick completion normally clears
                // this first): refill lazily, no packet needed.
                ammo.ammo_left = weapon.mag_size;
                ammo.reloading_until_tick = None;
            }
            if ammo.ammo_left == 0 {
                ammo.reloading_until_tick = Some(tick + duration);
                return vec![
                    Outgoing::new(
                        id,
                        ServerMsg::Reliable(ReliableServerEvent::HitRetract { seq }),
                    ),
                    Outgoing::new(
                        id,
                        ServerMsg::Reliable(ReliableServerEvent::AmmoUpdate {
                            ammo_left: 0,
                            reloading: true,
                        }),
                    ),
                ];
            }
        }
        // Fire rate per weapon.
        let interval_ticks = ((weapon.fire_interval_s / self.cfg.tick_dt()).ceil() as u64).max(1);
        {
            let p = self.players.get_mut(&id).expect("shooter exists");
            if let Some(&last) = p.last_shot_by_weapon.get(&weapon.id)
                && self.tick_count.saturating_sub(last) < interval_ticks
            {
                p.violations += 1;
                eprintln!("[server] player {id} fire-rate violation ({weapon_id})");
                return vec![Outgoing::new(
                    id,
                    ServerMsg::Reliable(ReliableServerEvent::HitRetract { seq }),
                )];
            }
            p.last_shot_by_weapon
                .insert(weapon.id.clone(), self.tick_count);
        }
        // Trigger pull accepted: one round per shot, regardless of pellets.
        let ammo_left_after = {
            let p = self.players.get_mut(&id).expect("shooter exists");
            let ammo = p
                .ammo
                .entry(weapon.id.clone())
                .or_insert_with(|| WeaponAmmo::full(weapon.mag_size));
            ammo.ammo_left = ammo.ammo_left.saturating_sub(1);
            p.shots_fired += 1;
            ammo.ammo_left
        };

        // Accepted shot: broadcast RemoteShot to nearby others (remote
        // tracers/gunfire/whiz-by). Distance-culled to 120 m; misses and
        // world-blocked shots still broadcast (a whiz needs the miss).
        let shot_broadcast: Vec<Outgoing> = self
            .players
            .values()
            .filter(|p| p.id != id && p.state.pos.distance(origin) < 120.0)
            .map(|p| {
                Outgoing::new(
                    p.id,
                    ServerMsg::Reliable(ReliableServerEvent::RemoteShot {
                        shooter: id,
                        origin_cm: [
                            quantize_cm(origin.x),
                            quantize_cm(origin.y),
                            quantize_cm(origin.z),
                        ],
                        dir_milli: [
                            (dir.x * 1000.0) as i16,
                            (dir.y * 1000.0) as i16,
                            (dir.z * 1000.0) as i16,
                        ],
                        weapon_id: weapon.id.clone(),
                    }),
                )
            })
            .collect();

        // Rewind: render_time = estimate - interp delay, clamped (plan).
        let now = self.server_time();
        let estimate = if server_time_estimate.is_finite() {
            server_time_estimate
        } else {
            now
        };
        let interp_s = self.cfg.interp_delay_ms / 1000.0;
        let max_rewind_s = self.cfg.max_rewind_ms / 1000.0;
        let render_time = estimate - interp_s;
        let requested = now - render_time;
        if requested > max_rewind_s + 1e-4 {
            eprintln!(
                "[server] player {id} rewind {:.0}ms clamped to {:.0}ms",
                requested * 1000.0,
                max_rewind_s * 1000.0
            );
        }
        let rewind_time = self.history.rewind_time(now, render_time, max_rewind_s);
        let boxes: Vec<(u16, Vec3, Vec3)> = self
            .history
            .at(rewind_time)
            .cloned()
            .unwrap_or_else(|| self.current_boxes());

        // Static world blocks by distance.
        let world_dist = self
            .world
            .raycast(origin, dir, weapon.range_m)
            .map(|h| h.dist)
            .unwrap_or(f32::INFINITY);

        // Nearest rewound AABB hit (body+head boxes; head half.y < 0.5).
        let mut best: Option<(f32, u16, bool)> = None;
        for (target_id, centre, half) in &boxes {
            if *target_id == id {
                continue;
            }
            // Skip targets dead now (a corpse cannot be re-killed).
            if !self.players.get(target_id).is_some_and(|p| p.state.alive) {
                continue;
            }
            let Some(t) = ray_box(origin, dir, *centre, *half) else {
                continue;
            };
            if t > weapon.range_m {
                continue;
            }
            let is_head = half.y < 0.5;
            if best.is_none_or(|(bt, _, _)| t < bt) {
                best = Some((t, *target_id, is_head));
            }
        }

        let mut out = shot_broadcast;
        let Some((dist, target_id, headshot)) = best else {
            return out; // clean miss: no verdict packet (client retracts its own tentative marker)
        };
        if dist >= world_dist {
            return out; // blocked by static world
        }

        // Apply per-pellet damage (deterministic same-direction pellets).
        let dmg_per_pellet = weapon_damage(&weapon, headshot, dist);
        let mut total = 0.0f32;
        let mut killed = false;
        for _ in 0..weapon.pellets.max(1) {
            let Some(target) = self.players.get_mut(&target_id) else {
                break;
            };
            if !target.state.alive {
                killed = true;
                break;
            }
            let (h, s, dead) =
                apply_damage(target.state.health, target.state.shield, dmg_per_pellet);
            target.state.health = h;
            target.state.shield = s;
            total += dmg_per_pellet;
            if dead {
                target.state.alive = false;
                target.state.move_state = MoveState::Dead;
                target.state.vel = Vec3::ZERO;
                target.state.grapple.phase = GrapplePhase::Cooldown;
                target.state.grapple.cooldown_timer = self.cfg.grapple_cooldown;
                killed = true;
                break;
            }
        }
        if total <= 0.0 {
            return out;
        }
        if let Some(p) = self.players.get_mut(&id) {
            p.shots_hit += 1;
            if killed {
                p.kills += 1;
            }
        }
        out.push(Outgoing::new(
            id,
            ServerMsg::Reliable(ReliableServerEvent::HitConfirm {
                seq,
                damage: total,
                killed,
                ammo_left: ammo_left_after,
            }),
        ));
        if killed {
            self.death_count += 1;
            out.push(Outgoing::new(
                target_id,
                ServerMsg::Reliable(ReliableServerEvent::Death {
                    cause: format!("weapon:{}", weapon.id),
                }),
            ));
            out.extend(self.check_match_end());
        }
        out
    }

    fn current_boxes(&self) -> Vec<(u16, Vec3, Vec3)> {
        let mut v = Vec::new();
        for p in self.players.values() {
            if p.state.alive {
                v.extend(player_hit_boxes(p.id, &p.state));
            }
        }
        v
    }

    /// Match end: <=1 alive after >=1 death, emitted exactly once.
    /// Transitions Live -> Ended and broadcasts `LobbyUpdate` (state 3).
    fn check_match_end(&mut self) -> Vec<Outgoing> {
        if self.match_state != MATCH_STATE_LIVE || self.match_ended || self.death_count == 0 {
            return Vec::new();
        }
        let alive: Vec<u16> = self
            .players
            .values()
            .filter(|p| p.state.alive)
            .map(|p| p.id)
            .collect();
        if alive.len() > 1 {
            return Vec::new();
        }
        self.match_ended = true;
        self.match_state = MATCH_STATE_ENDED;
        let winner_id = alive.first().copied().unwrap_or(0);
        let mut out: Vec<Outgoing> = self
            .players
            .keys()
            .map(|&to| {
                Outgoing::new(
                    to,
                    ServerMsg::Reliable(ReliableServerEvent::MatchEnd { winner_id }),
                )
            })
            .collect();
        out.extend(self.lobby_broadcast());
        out
    }

    // -- tick ---------------------------------------------------------------

    /// Advance the simulation one fixed tick (60 Hz). Returns addressed
    /// Ack (30 Hz), Snapshot (20 Hz, interest-managed), grapple verdicts,
    /// zone warnings, deaths and the match-end event.
    pub fn tick(&mut self) -> Vec<Outgoing> {
        self.tick_count += 1;
        let dt = self.cfg.tick_dt();
        let tick = self.tick_count;
        let mut out: Vec<Outgoing> = std::mem::take(&mut self.pending_out);
        // Live bots act first (inputs/fire through the normal validated
        // handlers); their outputs join this tick's outgoings.
        out.extend(self.drive_bots());

        // Reload completions (all states): refill + notify the owner.
        {
            let weapons = self.weapons.clone();
            for entry in self.players.values_mut() {
                for w in &weapons {
                    let Some(ammo) = entry.ammo.get_mut(&w.id) else {
                        continue;
                    };
                    if ammo.reloading_until_tick.is_some_and(|until| tick >= until) {
                        ammo.ammo_left = w.mag_size;
                        ammo.reloading_until_tick = None;
                        out.push(Outgoing::new(
                            entry.id,
                            ServerMsg::Reliable(ReliableServerEvent::AmmoUpdate {
                                ammo_left: w.mag_size,
                                reloading: false,
                            }),
                        ));
                    }
                }
            }
        }

        // Lobby state machine. Outside Live, movement inputs are frozen
        // (discarded below); Ready/Ping are handled in `handle_client_msg`
        // and Fire retracts — that is the whole input surface mid-freeze.
        if self.match_state == MATCH_STATE_LOBBY {
            out.extend(self.try_start_countdown());
        }
        if self.match_state == MATCH_STATE_COUNTDOWN {
            self.countdown_ticks = self.countdown_ticks.saturating_sub(1);
            if self.countdown_ticks == 0 {
                out.extend(self.start_live());
            }
        }
        let frozen = self.match_state != MATCH_STATE_LIVE;

        // Zone (Live only; frozen in Lobby/Countdown/Ended).
        let stage_before = self.zone.stage;
        if !frozen {
            self.zone.update(dt, &self.cfg);
        }
        if self.zone.stage != stage_before {
            let radius = self.zone.target_radius;
            for &pid in self.players.keys() {
                out.push(Outgoing::new(
                    pid,
                    ServerMsg::Reliable(ReliableServerEvent::ZoneWarning { new_radius: radius }),
                ));
            }
        }
        let zone_dps = self.zone.damage_per_second(&self.cfg);

        // Players: one queued input per tick (plan), repeat-last <=5.
        for (&pid, entry) in self.players.iter_mut() {
            let cfg = &self.cfg;
            let world = &self.world;
            if frozen {
                // Frozen states: consume (advance seq) but never apply —
                // no movement, no grapple verdicts, no zone damage.
                if let Some(inp) = entry.input_queue.pop_front() {
                    entry.repeat_count = 0;
                    entry.last_input = Some(inp);
                    entry.last_processed_seq = inp.seq;
                    entry.has_processed = true;
                }
                entry.last_grapple_held = false;
                continue;
            }
            // --- choose input to apply ---
            let prev_held = entry.last_grapple_held;
            let input: PlayerInput = if let Some(inp) = entry.input_queue.pop_front() {
                entry.repeat_count = 0;
                entry.last_input = Some(inp);
                entry.last_processed_seq = inp.seq;
                entry.has_processed = true;
                inp
            } else if entry.repeat_count < 5 {
                entry.repeat_count += 1;
                match entry.last_input {
                    Some(mut r) => {
                        r.seq = entry.last_processed_seq;
                        r
                    }
                    None => PlayerInput::neutral(entry.last_processed_seq),
                }
            } else {
                entry.repeat_count += 1;
                PlayerInput::neutral(entry.last_processed_seq)
            };

            // Facing comes from aim_dir (shared step uses state yaw).
            let aim = input.aim_dir;
            if aim.is_finite() && Vec3::new(aim.x, 0.0, aim.z).length_squared() > 1e-6 {
                entry.state.yaw = (-aim.x).atan2(-aim.z);
                entry.state.pitch = aim.y.clamp(-1.0, 1.0).asin();
            }

            // --- grapple verdict on the held-transition ---
            if entry.state.alive && input.grapple_held && !prev_held {
                entry.grapple_attempts += 1;
                let (verdict, anchor) = validate_grapple(&entry.state, &input, world, cfg);
                if verdict == shared::GrappleVerdict::Ok {
                    entry.grapple_confirms += 1;
                    out.push(Outgoing::new(
                        pid,
                        ServerMsg::Reliable(ReliableServerEvent::GrappleConfirm {
                            anchor: anchor.unwrap_or(entry.state.pos),
                        }),
                    ));
                } else {
                    let throttled = entry
                        .last_grapple_reject_tick
                        .is_some_and(|t| tick.saturating_sub(t) < 60);
                    if throttled {
                        entry.grapple_rejects_suppressed += 1;
                    } else {
                        entry.grapple_rejects += 1;
                        entry.last_grapple_reject_tick = Some(tick);
                        out.push(Outgoing::new(
                            pid,
                            ServerMsg::Reliable(ReliableServerEvent::GrappleReject),
                        ));
                    }
                }
            }

            // --- authoritative step (never a client position) ---
            entry.state = step(&entry.state, &input, dt, world, cfg);
            entry.last_grapple_held = input.grapple_held;

            // Speed audit (step already hard-caps; flag grapple outliers).
            let hs = Vec3::new(entry.state.vel.x, 0.0, entry.state.vel.z).length();
            let cap = cfg.sprint_speed * cfg.speed_hard_cap_mult;
            if hs > cap * 1.05 && entry.state.grapple.phase != GrapplePhase::Attached {
                entry.violations += 1;
                eprintln!(
                    "[server] player {pid} speed {:.2} m/s over cap {:.2} (violation {})",
                    hs, cap, entry.violations
                );
            }

            // --- zone damage ---
            if entry.state.alive && self.zone.is_outside(entry.state.pos) {
                let (h, s, dead) =
                    apply_damage(entry.state.health, entry.state.shield, zone_dps * dt);
                entry.state.health = h;
                entry.state.shield = s;
                if dead {
                    entry.state.alive = false;
                    entry.state.move_state = MoveState::Dead;
                    entry.state.vel = Vec3::ZERO;
                    entry.state.grapple.phase = GrapplePhase::Cooldown;
                    entry.state.grapple.cooldown_timer = cfg.grapple_cooldown;
                    out.push(Outgoing::new(
                        pid,
                        ServerMsg::Reliable(ReliableServerEvent::Death {
                            cause: "zone".to_string(),
                        }),
                    ));
                }
            }
        }
        self.count_zone_deaths();
        out.extend(self.check_match_end());

        // Lag-comp history: one sample per tick, alive players only.
        let boxes = self.current_boxes();
        self.history.push(self.server_time(), boxes);

        // Ack 30 Hz.
        if tick.is_multiple_of(2) {
            for p in self.players.values() {
                out.push(Outgoing::new(
                    p.id,
                    ServerMsg::Ack(AckState {
                        last_seq: p.last_processed_seq,
                        pos_cm: [
                            quantize_cm(p.state.pos.x),
                            quantize_cm(p.state.pos.y),
                            quantize_cm(p.state.pos.z),
                        ],
                        vel_q: [
                            quantize_vel(p.state.vel.x),
                            quantize_vel(p.state.vel.y),
                            quantize_vel(p.state.vel.z),
                        ],
                        yaw_q: quantize_yaw(p.state.yaw),
                        move_state: move_state_id(p.state.move_state),
                        grapple_phase: grapple_phase_id(p.state.grapple.phase),
                        health: p.state.health.clamp(0.0, 255.0) as u8,
                        shield: p.state.shield.clamp(0.0, 255.0) as u8,
                        alive: p.state.alive,
                    }),
                ));
            }
        }

        // Snapshot 20 Hz with interest management: players >80 m from the
        // recipient are only included every 6th snapshot round.
        if tick.is_multiple_of(3) {
            self.snapshot_round += 1;
            let round = self.snapshot_round;
            let all: Vec<SnapshotPlayer> = self.players.values().map(snapshot_player).collect();
            let positions: BTreeMap<u16, Vec3> =
                self.players.values().map(|p| (p.id, p.state.pos)).collect();
            let server_time = self.server_time();
            for (&recipient, rpos) in &positions {
                let included: Vec<SnapshotPlayer> = all
                    .iter()
                    .filter(|sp| {
                        if sp.id == recipient {
                            return true;
                        }
                        let tp = positions[&sp.id];
                        let d = Vec3::new(tp.x - rpos.x, 0.0, tp.z - rpos.z).length();
                        d <= 80.0 || round.is_multiple_of(6)
                    })
                    .cloned()
                    .collect();
                out.push(Outgoing::new(
                    recipient,
                    ServerMsg::Snapshot {
                        server_time,
                        players: included,
                    },
                ));
            }
        }

        // Feed bot-addressed msgs (acks/snapshots/verdicts) to bot brains
        // so their targeting/known-positions stay current.
        self.feed_bots(&out);

        out
    }

    /// Spawn (pos, yaw) for a join-order index on the active grid.
    /// `brmp_embedded` is the mode + embedded set, explicitly
    /// parameterized for tests: `Some(set)` in `BR_MAP_FILE` mode
    /// (set may be empty), `None` in generated modes.
    ///
    /// - BRMP mode with a non-empty embedded set: the join source is
    ///   the file's embedded spawns as authored, `index % len`,
    ///   yaw facing the map centre (the large branch's yaw rule).
    ///   This replaces the historic-spiral fallback and takes
    ///   precedence over the large-grid spiral (a large BRMP map's
    ///   authored spawns are its spawn source). Callers snap Y.
    /// - Otherwise, unchanged: large400 spirals wider (<=48 m)
    ///   around the map centre; generated 64 m maps use the shared
    ///   unified spawns (`shared::voxel::spawn_points_on_grid` —
    ///   fixed golden spiral, or mapgen plateau points under
    ///   `BR_MAP=procedural`, spawn #0 `(32, 1, 32)` fixed /
    ///   `(33.875, 3.25, 26.875)` procedural); BRMP-file maps with no
    ///   embedded spawns keep the historic fixed-centre spiral.
    ///   Callers snap Y (idempotent on the shared branch, which
    ///   already snaps) — including the warn-only startup validation
    ///   in `Self::build`.
    fn spawn_pos_yaw_impl(
        world: &VoxelGrid,
        brmp_embedded: Option<&[Vec3]>,
        index: usize,
    ) -> (Vec3, f32) {
        if let Some(embedded) = brmp_embedded.filter(|e| !e.is_empty()) {
            let pos = embedded[index % embedded.len()];
            let to_centre = zone_centre_for(world) - pos;
            return (pos, (-to_centre.x).atan2(-to_centre.z));
        }
        if is_large_grid(world) {
            let centre = zone_centre_for(world);
            let angle = index as f32 * 2.399_963;
            let radius = if index == 0 {
                0.0
            } else {
                (1.5 + index as f32 * 2.2).min(48.0)
            };
            let pos = Vec3::new(
                centre.x + angle.cos() * radius,
                1.0,
                centre.z + angle.sin() * radius,
            );
            let to_centre = centre - pos;
            (pos, (-to_centre.x).atan2(-to_centre.z))
        } else if shared::voxel::brmp_map_path().is_none() {
            let kind = if shared::voxel::procedural_map_enabled() {
                shared::voxel::ActiveMapKind::Procedural
            } else {
                shared::voxel::ActiveMapKind::Fixed
            };
            let pos = shared::voxel::spawn_points_on_grid(world, kind, index + 1)[index];
            let to_centre = zone_centre_for(world) - pos;
            (pos, (-to_centre.x).atan2(-to_centre.z))
        } else {
            spawn_position_for(index)
        }
    }

    /// Register a live bot player (UDP server path): joins the lobby
    /// ready-flagged, driven by [`Self::drive_bots`] each tick. Returns
    /// its player id, or None when the match is full.
    pub fn add_bot(&mut self, name: String, seed: u64) -> Option<u16> {
        let id = self.add_player(name.clone(), None)?;
        let initial = self.players.get(&id).map(|e| e.state)?;
        if let Some(e) = self.players.get_mut(&id) {
            e.ready = true;
        }
        self.bots.push(BotClient::new(id, name, initial, seed));
        Some(id)
    }

    /// Feed every outgoing addressed to a bot into that bot's brain
    /// (`on_server_msg`: known positions, hit/death/grapple verdicts).
    fn feed_bots(&mut self, outs: &[Outgoing]) {
        if self.bots.is_empty() {
            return;
        }
        for o in outs {
            if let Some(b) = self.bots.iter_mut().find(|b| b.id == o.to) {
                b.on_server_msg(&o.msg);
            }
        }
    }

    /// Advance every live bot one tick: resync its prediction to the
    /// authoritative state on divergence (spawn/reset/death), keep it
    /// ready outside Live, and in Live generate input/fire/reload
    /// through the normal validated client-message handlers. Returns
    /// all resulting outgoings (bot-addressed ones are also fed back
    /// into the brains; the UDP layer drops addrs it doesn't know).
    fn drive_bots(&mut self) -> Vec<Outgoing> {
        if self.bots.is_empty() {
            return Vec::new();
        }
        let mut bots = std::mem::take(&mut self.bots);
        let mut out: Vec<Outgoing> = Vec::new();
        let tick = self.tick_count;
        let dt = self.cfg.tick_dt();
        let live = self.match_state == MATCH_STATE_LIVE;
        for bot in &mut bots {
            if let Some(entry) = self.players.get(&bot.id) {
                let st = entry.state;
                if !st.alive
                    || bot.predicted.alive != st.alive
                    || bot.predicted.pos.distance(st.pos) > 2.0
                {
                    bot.predicted = st;
                }
            }
            if !live {
                if let Some(e) = self.players.get_mut(&bot.id) {
                    e.ready = true;
                }
                continue;
            }
            // Reload when the authoritative magazine is dry.
            let needs_reload = self.players.get(&bot.id).is_some_and(|e| {
                e.state.alive
                    && e.ammo
                        .get(&e.current_weapon)
                        .is_some_and(|a| a.ammo_left == 0 && a.reloading_until_tick.is_none())
            });
            if needs_reload {
                out.extend(
                    self.handle_client_msg(
                        bot.id,
                        &ClientMsg::Reliable(ReliableClientEvent::Reload),
                    ),
                );
            }
            // Walk-over loot pickup (server still validates range/LOS/
            // cooldown/alive; success auto-equips and refills per the
            // duplicate/new-weapon ammo rules).
            let loot_id = self.players.get(&bot.id).and_then(|e| {
                self.loot
                    .iter()
                    .filter(|l| !l.taken)
                    .min_by(|a, b| {
                        a.pos
                            .distance(e.state.pos)
                            .partial_cmp(&b.pos.distance(e.state.pos))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .filter(|l| l.pos.distance(e.state.pos) < LOOT_PICKUP_RANGE_M)
                    .map(|l| l.loot_id)
            });
            if let Some(loot_id) = loot_id {
                out.extend(self.handle_client_msg(
                    bot.id,
                    &ClientMsg::Reliable(ReliableClientEvent::PickupLoot { loot_id }),
                ));
            }
            let inp = bot.generate_input(&self.world, &self.cfg, tick);
            out.extend(
                self.handle_client_msg(bot.id, &ClientMsg::InputBatch { inputs: vec![inp] }),
            );
            if let Some(mut fire) = bot.generate_fire(tick, dt) {
                // Fire with the actually-equipped weapon (generate_fire
                // hardcodes the starter for the harness path).
                let equipped = self.players.get(&bot.id).map(|e| e.current_weapon.clone());
                if let (Some(wid), ClientMsg::Fire { weapon_id, .. }) = (equipped, &mut fire) {
                    *weapon_id = wid;
                }
                out.extend(self.handle_client_msg(bot.id, &fire));
            }
        }
        for o in &out {
            if let Some(b) = bots.iter_mut().find(|b| b.id == o.to) {
                b.on_server_msg(&o.msg);
            }
        }
        self.bots = bots;
        out
    }

    /// `death_count` is a high-water mark over dead players: fire deaths
    /// increment it in `handle_fire`; this picks up zone deaths from the
    /// tick loop (where `players` is borrowed). Never double-counts.
    fn count_zone_deaths(&mut self) {
        let dead_total = self.players.values().filter(|p| !p.state.alive).count() as u64;
        if dead_total > self.death_count {
            self.death_count = dead_total;
        }
    }
}

fn move_state_id(m: MoveState) -> u8 {
    match m {
        MoveState::Walk => 0,
        MoveState::Sprint => 1,
        MoveState::Airborne => 2,
        MoveState::Sliding => 3,
        MoveState::Mantling => 4,
        MoveState::Dead => 5,
    }
}

fn snapshot_player(p: &PlayerEntry) -> SnapshotPlayer {
    SnapshotPlayer {
        id: p.id,
        pos_cm: [
            quantize_cm(p.state.pos.x),
            quantize_cm(p.state.pos.y),
            quantize_cm(p.state.pos.z),
        ],
        vel_q: [
            quantize_vel(p.state.vel.x),
            quantize_vel(p.state.vel.y),
            quantize_vel(p.state.vel.z),
        ],
        yaw_q: quantize_yaw(p.state.yaw),
        health: p.state.health.clamp(0.0, 255.0) as u8,
        shield: p.state.shield.clamp(0.0, 255.0) as u8,
        move_state: move_state_id(p.state.move_state),
        grappling: p.state.grapple.phase == GrapplePhase::Attached,
    }
}

/// Body + head hitboxes for one player: (id, centre, half-extents).
/// Non-overlapping vertical split of the 1.8 m capsule: body 0..1.3 m,
/// head 1.3..1.8 m (head half.y=0.25 marks the headshot region).
pub fn player_hit_boxes(id: u16, state: &PlayerState) -> Vec<(u16, Vec3, Vec3)> {
    vec![
        (
            id,
            state.pos + Vec3::new(0.0, 0.65, 0.0),
            Vec3::new(0.4, 0.65, 0.4),
        ),
        (
            id,
            state.pos + Vec3::new(0.0, 1.55, 0.0),
            Vec3::new(0.22, 0.25, 0.22),
        ),
    ]
}

/// Ray vs AABB (slab method). `dir` must be normalized. Returns entry t.
pub fn ray_box(origin: Vec3, dir: Vec3, centre: Vec3, half: Vec3) -> Option<f32> {
    let min = centre - half;
    let max = centre + half;
    let mut t_min = 0.0f32;
    let mut t_max = f32::INFINITY;
    for axis in 0..3 {
        let (o, d, lo, hi) = match axis {
            0 => (origin.x, dir.x, min.x, max.x),
            1 => (origin.y, dir.y, min.y, max.y),
            _ => (origin.z, dir.z, min.z, max.z),
        };
        if d.abs() < 1e-8 {
            if o < lo || o > hi {
                return None;
            }
        } else {
            let inv = 1.0 / d;
            let mut t1 = (lo - o) * inv;
            let mut t2 = (hi - o) * inv;
            if t1 > t2 {
                std::mem::swap(&mut t1, &mut t2);
            }
            t_min = t_min.max(t1);
            t_max = t_max.min(t2);
            if t_max < t_min {
                return None;
            }
        }
    }
    if t_max < 0.0 {
        None
    } else {
        Some(t_min.max(0.0))
    }
}

// ---------------------------------------------------------------------------
// Bot clients + headless harness (plan tools: server + N bots, one process)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
#[allow(dead_code)] // name is harness/API surface
pub struct BotClient {
    pub id: u16,
    pub name: String,
    pub seq: u32,
    pub fire_seq: u32,
    /// Locally predicted state (shared `step`, same as a real client).
    pub predicted: PlayerState,
    pub last_server_pos: Option<Vec3>,
    /// Last known server positions of everyone (from Acks/Snapshots).
    pub known: BTreeMap<u16, Vec3>,
    pub dest: Vec3,
    pub rng: Lcg,
    pub next_fire_tick: u64,
    pub next_grapple_tick: u64,
    pub grapple_attempts: u32,
    pub grapple_confirms: u32,
    pub grapple_rejects: u32,
    pub shots_attempted: u32,
    pub shots_hit: u32,
}

impl BotClient {
    pub fn new(id: u16, name: String, initial: PlayerState, seed: u64) -> Self {
        let mut rng = Lcg::new(seed ^ (id as u64).wrapping_mul(0x9E37_79B9));
        let ang = rng.next_f32() * std::f32::consts::TAU;
        let rad = 4.0 + rng.next_f32() * 20.0;
        let dest = Vec3::new(
            WORLD_CENTER.x + ang.cos() * rad,
            1.0,
            WORLD_CENTER.z + ang.sin() * rad,
        );
        Self {
            id,
            name,
            seq: 0,
            fire_seq: 0,
            predicted: initial,
            last_server_pos: None,
            known: BTreeMap::new(),
            dest,
            rng,
            next_fire_tick: 0,
            next_grapple_tick: 120 + (id as u64 * 37 % 240),
            grapple_attempts: 0,
            grapple_confirms: 0,
            grapple_rejects: 0,
            shots_attempted: 0,
            shots_hit: 0,
        }
    }

    /// Generate this tick's input: sprint toward the bot's destination,
    /// occasionally grapple at the centre tower, rarely jump/slide.
    /// Advances local prediction with the shared `step()`.
    pub fn generate_input(&mut self, world: &VoxelGrid, cfg: &Config, tick: u64) -> PlayerInput {
        if !self.predicted.alive {
            let inp = PlayerInput::neutral(self.seq);
            self.seq += 1;
            return inp;
        }
        // New destination when arrived (deterministic via bot LCG).
        let to_dest = Vec3::new(
            self.dest.x - self.predicted.pos.x,
            0.0,
            self.dest.z - self.predicted.pos.z,
        );
        if to_dest.length() < 3.0 {
            let ang = self.rng.next_f32() * std::f32::consts::TAU;
            let rad = 5.0 + self.rng.next_f32() * 55.0;
            self.dest = Vec3::new(
                WORLD_CENTER.x + ang.cos() * rad,
                1.0,
                WORLD_CENTER.z + ang.sin() * rad,
            );
        }
        let mut aim_dir = if to_dest.length_squared() > 1e-6 {
            to_dest.normalize()
        } else {
            Vec3::NEG_Z
        };
        let mut grapple_held = false;
        if tick >= self.next_grapple_tick {
            grapple_held = true;
            self.grapple_attempts += 1;
            let eye = self.predicted.eye_pos();
            aim_dir = (GRAPPLE_TOWER_B - eye).normalize_or_zero();
            if aim_dir == Vec3::ZERO {
                aim_dir = Vec3::Y;
            }
            self.next_grapple_tick = tick + 300 + self.rng.next_range(240);
        }
        let mut inp = PlayerInput {
            seq: self.seq,
            move_vec: glam::Vec2::new(0.0, 1.0),
            jump: self.predicted.grounded && self.rng.next_f32() < 0.004,
            slide: self.rng.next_f32() < 0.01,
            sprint: true,
            grapple_held,
            aim_dir,
        };
        self.seq += 1;
        inp = inp.sanitized();
        // Mirror the server's yaw-from-aim, then predict locally.
        if Vec3::new(inp.aim_dir.x, 0.0, inp.aim_dir.z).length_squared() > 1e-6 {
            self.predicted.yaw = (-inp.aim_dir.x).atan2(-inp.aim_dir.z);
            self.predicted.pitch = inp.aim_dir.y.clamp(-1.0, 1.0).asin();
        }
        self.predicted = step(&self.predicted, &inp, cfg.tick_dt(), world, cfg);
        inp
    }

    /// Generate a fire request at the nearest known opponent in range,
    /// aimed from the predicted eye at their last snapshot centre.
    pub fn generate_fire(&mut self, tick: u64, dt: f32) -> Option<ClientMsg> {
        if tick < self.next_fire_tick || !self.predicted.alive {
            return None;
        }
        let eye = self.predicted.eye_pos();
        let mut best: Option<(f32, Vec3)> = None;
        for (&oid, &opos) in &self.known {
            if oid == self.id {
                continue;
            }
            let centre = opos + Vec3::new(0.0, 0.9, 0.0);
            let d = eye.distance(centre);
            if d < 70.0 && best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, centre));
            }
        }
        let Some((_, centre)) = best else {
            self.next_fire_tick = tick + 30;
            return None;
        };
        let dir = (centre - eye).normalize_or_zero();
        if dir == Vec3::ZERO {
            self.next_fire_tick = tick + 30;
            return None;
        }
        self.fire_seq += 1;
        self.shots_attempted += 1;
        self.next_fire_tick = tick + 24 + self.rng.next_range(10);
        Some(ClientMsg::Fire {
            seq: self.fire_seq,
            // Bot shares the harness tick clock (a synced client clock).
            server_time_estimate: tick as f32 * dt,
            origin: eye,
            dir,
            weapon_id: "rifle".to_string(),
        })
    }

    pub fn on_server_msg(&mut self, msg: &ServerMsg) {
        match msg {
            ServerMsg::Ack(ack) => {
                let pos = Vec3::new(
                    shared::protocol::dequantize_cm(ack.pos_cm[0]),
                    shared::protocol::dequantize_cm(ack.pos_cm[1]),
                    shared::protocol::dequantize_cm(ack.pos_cm[2]),
                );
                self.last_server_pos = Some(pos);
                self.known.insert(self.id, pos);
            }
            ServerMsg::Snapshot { players, .. } => {
                for p in players {
                    if p.id != self.id {
                        self.known.insert(
                            p.id,
                            Vec3::new(
                                shared::protocol::dequantize_cm(p.pos_cm[0]),
                                shared::protocol::dequantize_cm(p.pos_cm[1]),
                                shared::protocol::dequantize_cm(p.pos_cm[2]),
                            ),
                        );
                    }
                }
            }
            ServerMsg::Reliable(ReliableServerEvent::HitConfirm { .. }) => {
                self.shots_hit += 1;
            }
            ServerMsg::Reliable(ReliableServerEvent::GrappleConfirm { .. }) => {
                self.grapple_confirms += 1;
            }
            ServerMsg::Reliable(ReliableServerEvent::GrappleReject) => {
                self.grapple_rejects += 1;
            }
            ServerMsg::Reliable(ReliableServerEvent::Death { .. }) => {
                self.predicted.alive = false;
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BotFinalStats {
    pub id: u16,
    pub final_pos: Vec3,
    pub alive: bool,
    pub dist_traveled: f32,
    pub grapple_attempts: u32,
    pub grapple_confirms: u32,
    pub grapple_rejects: u32,
    pub shots_attempted: u32,
    pub shots_fired: u32,
    pub shots_hit_server: u32,
    pub shots_hit_client: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BotRunStats {
    pub ticks: u64,
    pub positions_hash: u64,
    pub dropped_up: u64,
    pub dropped_down: u64,
    pub bots: Vec<BotFinalStats>,
}

fn ms_to_ticks(ms: u32) -> u32 {
    ((ms as f32 / 1000.0) * 60.0).round() as u32
}

/// Enqueue with fake lag: per-packet jitter (mutates the queue delay,
/// tools' LagQueue semantics) and probabilistic loss via the harness LCG.
#[allow(clippy::too_many_arguments)]
fn enqueue_with_lag(
    q: &mut LagQueue<Vec<u8>>,
    tick: u64,
    bytes: Vec<u8>,
    base_ms: u32,
    jitter_ms: u32,
    loss_pct: u32,
    rng: &mut Lcg,
    dropped: &mut u64,
) {
    if loss_pct > 0 && rng.next_range(100) < loss_pct as u64 {
        *dropped += 1;
        return;
    }
    let jitter_ticks = ms_to_ticks(jitter_ms);
    q.delay_ticks = ms_to_ticks(base_ms)
        + if jitter_ticks > 0 {
            rng.next_range(jitter_ticks as u64 + 1) as u32
        } else {
            0
        };
    q.push(tick, bytes);
}

/// Headless bot harness: ServerSim + N `BotClient`s in one process, all
/// traffic through per-bot `LagQueue<Vec<u8>>`s (encoded wire bytes, so
/// decode/encode and the <=1200 B chunking are exercised too). Prints a
/// stats block; deterministic for a given seed. Corrections are
/// impossible by construction: the server never accepts a position.
#[allow(clippy::too_many_arguments)] // harness config knobs, grouped in main
pub fn run_bots(
    n_bots: usize,
    seconds: u64,
    seed: u64,
    lag_ms_up: u32,
    lag_ms_down: u32,
    jitter_ms: u32,
    loss_pct: u32,
) -> BotRunStats {
    // Bots: in-memory store, starting Live (no lobby ready flow needed).
    let mut sim = ServerSim::with_data(load_config(), load_weapons(), load_skins());
    let dt = sim.dt();
    let total_ticks = seconds * 60;
    let mut bots: Vec<BotClient> = Vec::new();
    let mut up: Vec<LagQueue<Vec<u8>>> = Vec::new();
    let mut down: Vec<LagQueue<Vec<u8>>> = Vec::new();
    let mut id_to_idx: BTreeMap<u16, usize> = BTreeMap::new();
    for i in 0..n_bots {
        let name = format!("bot-{i}");
        let Some(id) = sim.add_player(name.clone(), None) else {
            eprintln!("[bots] could not add bot {i} (match full)");
            break;
        };
        id_to_idx.insert(id, bots.len());
        let initial = sim.player(id).expect("just added").state;
        bots.push(BotClient::new(id, name, initial, seed));
        up.push(LagQueue::new(0));
        down.push(LagQueue::new(0));
    }
    let mut rng = Lcg::new(seed ^ 0xB07_5EED);
    let mut dropped_up = 0u64;
    let mut dropped_down = 0u64;
    let mut prev_pos: BTreeMap<u16, Vec3> =
        sim.players.values().map(|p| (p.id, p.state.pos)).collect();
    let mut path_len: BTreeMap<u16, f32> = BTreeMap::new();

    let route_outgoing = |outs: Vec<Outgoing>,
                          down: &mut Vec<LagQueue<Vec<u8>>>,
                          id_to_idx: &BTreeMap<u16, usize>,
                          rng: &mut Lcg,
                          dropped: &mut u64,
                          tick: u64| {
        for o in outs {
            let Some(&idx) = id_to_idx.get(&o.to) else {
                continue;
            };
            for chunk in encode_server_chunked(&o.msg) {
                enqueue_with_lag(
                    &mut down[idx],
                    tick,
                    chunk,
                    lag_ms_down,
                    jitter_ms,
                    loss_pct,
                    rng,
                    dropped,
                );
            }
        }
    };

    // Bot predictions step against a clone of the (static) world/config
    // so the mutable server sim can be driven in the same loop.
    let bot_world = sim.world.clone();
    let bot_cfg = sim.cfg.clone();
    for tick in 0..total_ticks {
        // 1) Bots generate inputs/fire from predicted + snapshot state.
        for (i, bot) in bots.iter_mut().enumerate() {
            let inp = bot.generate_input(&bot_world, &bot_cfg, tick);
            let bytes =
                shared::protocol::encode_client(&ClientMsg::InputBatch { inputs: vec![inp] });
            enqueue_with_lag(
                &mut up[i],
                tick,
                bytes,
                lag_ms_up,
                jitter_ms,
                loss_pct,
                &mut rng,
                &mut dropped_up,
            );
            if let Some(fire) = bot.generate_fire(tick, dt) {
                let bytes = shared::protocol::encode_client(&fire);
                enqueue_with_lag(
                    &mut up[i],
                    tick,
                    bytes,
                    lag_ms_up,
                    jitter_ms,
                    loss_pct,
                    &mut rng,
                    &mut dropped_up,
                );
            }
        }
        // 2) Deliver due client packets to the server.
        for i in 0..bots.len() {
            while let Some(bytes) = up[i].poll(tick) {
                let id = bots[i].id;
                if let Ok(msg) = shared::protocol::decode_client(&bytes) {
                    let outs = sim.handle_client_msg(id, &msg);
                    route_outgoing(
                        outs,
                        &mut down,
                        &id_to_idx,
                        &mut rng,
                        &mut dropped_down,
                        tick,
                    );
                }
            }
        }
        // 3) Deliver due server packets to bots.
        for (i, bot) in bots.iter_mut().enumerate() {
            while let Some(bytes) = down[i].poll(tick) {
                if let Ok(msg) = shared::protocol::decode_server(&bytes) {
                    bot.on_server_msg(&msg);
                }
            }
        }
        // 4) Server tick; outputs re-enter the down lag queues.
        let outs = sim.tick();
        route_outgoing(
            outs,
            &mut down,
            &id_to_idx,
            &mut rng,
            &mut dropped_down,
            tick,
        );
        // Server-observed path length per player.
        for p in sim.players.values() {
            if let Some(prev) = prev_pos.get(&p.id) {
                *path_len.entry(p.id).or_insert(0.0) += prev.distance(p.state.pos);
            }
            prev_pos.insert(p.id, p.state.pos);
        }
    }

    // FNV-1a over quantized final positions (sorted by id via BTreeMap).
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut stats: Vec<BotFinalStats> = Vec::new();
    for bot in &bots {
        let entry = sim.player(bot.id);
        let (final_pos, alive, g_conf, g_rej, fired, hit_srv) = match entry {
            Some(e) => (
                e.state.pos,
                e.state.alive,
                e.grapple_confirms,
                e.grapple_rejects,
                e.shots_fired,
                e.shots_hit,
            ),
            None => (Vec3::ZERO, false, 0, 0, 0, 0),
        };
        for v in [final_pos.x, final_pos.y, final_pos.z] {
            let q = quantize_cm(v) as u32;
            for b in q.to_le_bytes() {
                hash ^= b as u64;
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        stats.push(BotFinalStats {
            id: bot.id,
            final_pos,
            alive,
            dist_traveled: path_len.get(&bot.id).copied().unwrap_or(0.0),
            grapple_attempts: bot.grapple_attempts,
            grapple_confirms: g_conf,
            grapple_rejects: g_rej,
            shots_attempted: bot.shots_attempted,
            shots_fired: fired,
            shots_hit_server: hit_srv,
            shots_hit_client: bot.shots_hit,
        });
    }

    println!(
        "bot_harness ticks={} bots={} seed={} lag_up_ms={} lag_down_ms={} jitter_ms={} loss_pct={} dropped_up={} dropped_down={} positions_hash={:#018x}",
        sim.tick_count,
        stats.len(),
        seed,
        lag_ms_up,
        lag_ms_down,
        jitter_ms,
        loss_pct,
        dropped_up,
        dropped_down,
        hash
    );
    for s in &stats {
        println!(
            "bot id={} alive={} pos=({:.2},{:.2},{:.2}) dist_traveled={:.2}m grapple_attempts={} grapple_confirm={} grapple_reject={} shots_attempted={} shots_fired_server={} shots_hit_server={} shots_hit_client={}",
            s.id,
            s.alive,
            s.final_pos.x,
            s.final_pos.y,
            s.final_pos.z,
            s.dist_traveled,
            s.grapple_attempts,
            s.grapple_confirms,
            s.grapple_rejects,
            s.shots_attempted,
            s.shots_fired,
            s.shots_hit_server,
            s.shots_hit_client
        );
    }
    BotRunStats {
        ticks: sim.tick_count,
        positions_hash: hash,
        dropped_up,
        dropped_down,
        bots: stats,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn sim_with(n: usize) -> (ServerSim, Vec<u16>) {
        // Tests never touch the file DB: with_data = in-memory store, Live.
        let mut sim = ServerSim::with_data(load_config(), default_weapons(), default_skins());
        let mut ids = Vec::new();
        for i in 0..n {
            ids.push(
                sim.add_player(format!("p{i}"), None)
                    .expect("join should succeed"),
            );
        }
        (sim, ids)
    }

    #[test]
    fn startup_validation_flags_only_border_on_fixed_dev_map() {
        // Fixed dev map (tests run without BR_MAP selection): with all
        // 20 snapped spiral spawns the default validator must report
        // the pinned BorderOpen error and no spawn errors (docs/MAP.md).
        let grid = shared::voxel::build_test_map(shared::TEST_MAP_SEED);
        let spawns: Vec<Vec3> = (0..20)
            .map(|i| snap_spawn_to_grid(&grid, spawn_position_for(i).0))
            .collect();
        let issues = validate_startup_map(&grid, &spawns);
        assert!(
            issues
                .iter()
                .any(|i| i.kind == tools::mapcheck::MapIssueKind::BorderOpen),
            "{issues:?}"
        );
        assert!(
            issues
                .iter()
                .all(|i| i.kind == tools::mapcheck::MapIssueKind::BorderOpen),
            "expected only BorderOpen on the fixed dev map: {issues:?}"
        );
        // The logging wrapper returns the same verdict.
        assert_eq!(
            log_startup_map_validation(&grid, &spawns).len(),
            issues.len()
        );
    }

    /// Small border-closed arena for startup-loot tests: 16x8x16
    /// voxels, floor at y=0 (surface 0.25 m), perimeter walls solid
    /// for all y (so no `BorderOpen` error can mask the loot verdict
    /// under strict composition).
    fn startup_loot_arena() -> VoxelGrid {
        let mut grid = VoxelGrid::empty(glam::IVec3::new(16, 8, 16));
        grid.fill_box(glam::IVec3::new(0, 0, 0), glam::IVec3::new(15, 0, 15), 1);
        for (min, max) in [
            (glam::IVec3::new(0, 0, 0), glam::IVec3::new(15, 7, 0)),
            (glam::IVec3::new(0, 0, 15), glam::IVec3::new(15, 7, 15)),
            (glam::IVec3::new(0, 0, 0), glam::IVec3::new(0, 7, 15)),
            (glam::IVec3::new(15, 0, 0), glam::IVec3::new(15, 7, 15)),
        ] {
            grid.fill_box(min, max, 1);
        }
        grid
    }

    fn is_loot_kind(kind: tools::mapcheck::MapIssueKind) -> bool {
        matches!(
            kind,
            tools::mapcheck::MapIssueKind::LootOutOfBounds
                | tools::mapcheck::MapIssueKind::LootInsideSolid
                | tools::mapcheck::MapIssueKind::LootNoGround
        )
    }

    #[test]
    fn startup_validation_with_loot_snapped_valid_loot_has_no_loot_issues() {
        // Pure helper (no Sim::build): loot authored at the snapped
        // height (floor surface 0.25 m + 0.5 m = 0.75 m, cell 3
        // voxels above the top solid) is clean, and an empty loot
        // slice is exactly the spawns-only validation (generated
        // modes unchanged).
        let grid = startup_loot_arena();
        let spawns = [Vec3::new(2.0, 0.25, 2.0)];
        let snapped_valid = [Vec3::new(2.0, 0.75, 2.0)];
        let issues = validate_startup_map_with_loot(&grid, &spawns, &snapped_valid);
        assert!(
            issues.iter().all(|i| !is_loot_kind(i.kind)),
            "snapped-valid loot must produce no loot issues: {issues:?}"
        );
        assert_eq!(
            validate_startup_map_with_loot(&grid, &spawns, &[]),
            validate_startup_map(&grid, &spawns),
            "empty loot must match spawns-only validation"
        );
    }

    #[test]
    fn startup_validation_with_loot_flags_authored_inside_solid_despite_snap() {
        // Pins the raw-vs-snapped decision (docs/MAP.md): the
        // authored point sits inside the floor solid (cell y=0),
        // which `snap_loot_to_grid` would silently relocate to the
        // valid snapped position (2.0, 0.75, 2.0). Startup validates
        // the AS-AUTHORED point, so `LootInsideSolid` fires, is
        // appended after every spawn/structure issue, and fails
        // strict composition (warn-only when strict is off).
        let grid = startup_loot_arena();
        let spawns = [Vec3::new(2.0, 0.25, 2.0)];
        let authored_inside_solid = [Vec3::new(2.0, 0.0, 2.0)];
        assert_eq!(
            snap_loot_to_grid(&grid, authored_inside_solid[0]),
            Vec3::new(2.0, 0.75, 2.0),
            "precondition: the server snap would relocate this point"
        );
        let issues = validate_startup_map_with_loot(&grid, &spawns, &authored_inside_solid);
        assert!(
            issues
                .iter()
                .any(|i| i.kind == tools::mapcheck::MapIssueKind::LootInsideSolid),
            "expected LootInsideSolid in composed startup issues: {issues:?}"
        );
        let first_loot = issues
            .iter()
            .position(|i| is_loot_kind(i.kind))
            .expect("loot issue present");
        assert!(
            issues[first_loot..].iter().all(|i| is_loot_kind(i.kind)),
            "loot issues must be a suffix (PR #133 ordering): {issues:?}"
        );
        assert!(
            tools::mapcheck::strict_should_fail(&issues, true),
            "strict mode must fail on a loot error: {issues:?}"
        );
        assert!(
            !tools::mapcheck::strict_should_fail(&issues, false),
            "non-strict (warn-only) mode must not fail: {issues:?}"
        );
    }

    #[test]
    fn spawn_zero_matches_shared_fixed_derivation() {
        use shared::voxel::ActiveMapKind;

        // Pure shared path (env-independent): fixed spawn #0 on the
        // fixed grid is exactly (32, 1, 32), and the legacy pure spiral
        // agrees with the shared fixed-points formula.
        let grid = shared::voxel::build_map_for_kind(ActiveMapKind::Fixed);
        assert_eq!(
            shared::voxel::spawn_points_on_grid(&grid, ActiveMapKind::Fixed, 1)[0],
            Vec3::new(32.0, 1.0, 32.0)
        );
        assert_eq!(spawn_position_for(0).0, Vec3::new(32.0, 1.0, 32.0));
        assert_eq!(
            spawn_position_for(3).0,
            shared::voxel::fixed_spawn_points(4)[3]
        );
        // Live impl path (default fixed test env, no BRMP file): the
        // same derivation the warn-only startup validation snaps in
        // `Self::build`, with the legacy centre yaw preserved verbatim.
        let (pos, yaw) = ServerSim::spawn_pos_yaw_impl(&grid, None, 0);
        assert_eq!(snap_spawn_to_grid(&grid, pos), Vec3::new(32.0, 1.0, 32.0));
        assert_eq!(yaw, (-0.0f32).atan2(-0.0f32));
    }

    #[test]
    fn spawn_pos_yaw_impl_uses_brmp_embedded_modulo_with_centre_yaw() {
        // Pure BRMP-mode helper path (no env mutation): flat floors,
        // authored points on the surface (caller snap is identity).
        let mut grid = VoxelGrid::empty(glam::IVec3::new(256, 40, 256));
        grid.fill_box(glam::IVec3::new(0, 0, 0), glam::IVec3::new(255, 0, 255), 1);
        let embedded = [Vec3::new(8.0, 0.25, 8.0), Vec3::new(40.0, 0.25, 20.0)];
        for index in [0usize, 1, 2, 3, 7] {
            let (pos, yaw) = ServerSim::spawn_pos_yaw_impl(&grid, Some(&embedded), index);
            let want = embedded[index % embedded.len()];
            assert_eq!(pos, want, "index {index}");
            assert_eq!(snap_spawn_to_grid(&grid, pos), want, "index {index}");
            // Yaw faces the map centre (32, 32), as in the large branch.
            let to_centre = Vec3::new(32.0, 0.0, 32.0) - want;
            assert_eq!(yaw, (-to_centre.x).atan2(-to_centre.z), "index {index}");
        }
        // Spawn #0 is embedded #0, not the fixed centre spiral point.
        let (pos0, _) = ServerSim::spawn_pos_yaw_impl(&grid, Some(&embedded), 0);
        assert_eq!(pos0, embedded[0]);
        assert_ne!(pos0, Vec3::new(32.0, 1.0, 32.0));

        // Embedded wins over the large-grid spiral too: a >100 m grid
        // would otherwise spiral around its centre (64, 64) here.
        let mut large = VoxelGrid::empty(glam::IVec3::new(512, 8, 512));
        large.fill_box(glam::IVec3::new(0, 0, 0), glam::IVec3::new(511, 0, 511), 1);
        assert!(is_large_grid(&large));
        let (pos, _) = ServerSim::spawn_pos_yaw_impl(&large, Some(&embedded), 0);
        assert_eq!(pos, embedded[0]);

        // Empty embedded set in BRMP mode falls through to the
        // pre-existing derivations (generated branch in this env:
        // fixed spawn #0 on the fixed grid).
        let (pos, _) = ServerSim::spawn_pos_yaw_impl(&grid, Some(&[]), 0);
        assert_eq!(snap_spawn_to_grid(&grid, pos), Vec3::new(32.0, 0.25, 32.0));
    }

    #[test]
    fn spawn_points_procedural_matches_mapgen() {
        use shared::voxel::ActiveMapKind;

        // Pure shared path (env-independent; the live impl delegates
        // here under BR_MAP=procedural): procedural spawns are the
        // mapgen points for the shared seed, snapped onto the
        // procedural grid (identity snap — same solid set).
        let grid = shared::voxel::build_map_for_kind(ActiveMapKind::Procedural);
        let pts = shared::voxel::spawn_points_on_grid(&grid, ActiveMapKind::Procedural, 20);
        assert_eq!(pts.len(), 20);
        assert_eq!(pts[0], Vec3::new(33.875, 3.25, 26.875));
        assert_eq!(
            pts,
            shared::mapgen::spawn_points(shared::TEST_MAP_SEED as u64, 20)
        );
    }

    #[test]
    fn joined_players_spawn_on_shared_points() {
        // Default (fixed) test env, like the rest of this suite: player
        // 0 sits exactly at the shared fixed spawn #0, player 1 at the
        // shared fixed spawn #1.
        let (sim, ids) = sim_with(2);
        assert_eq!(
            sim.player(ids[0]).unwrap().state.pos,
            Vec3::new(32.0, 1.0, 32.0)
        );
        assert_eq!(
            sim.player(ids[1]).unwrap().state.pos,
            shared::voxel::fixed_spawn_points(2)[1]
        );
    }

    fn input(seq: u32) -> PlayerInput {
        let mut i = PlayerInput::neutral(seq);
        i.move_vec = glam::Vec2::new(0.0, 1.0);
        i.sprint = true;
        i
    }

    fn has_reject(outs: &[Outgoing], id: u16) -> bool {
        outs.iter().any(|o| {
            o.to == id
                && matches!(
                    o.msg,
                    ServerMsg::Reliable(ReliableServerEvent::GrappleReject)
                )
        })
    }

    #[test]
    fn spoofed_grapple_aim_sky_rejected_not_attached() {
        let (mut sim, ids) = sim_with(1);
        let id = ids[0];
        // Known flat spot; aim straight up (nothing in range).
        sim.players.get_mut(&id).unwrap().state.pos = Vec3::new(40.0, 1.0, 40.0);
        let mut inp = input(1);
        inp.grapple_held = true;
        inp.aim_dir = Vec3::Y;
        inp.move_vec = glam::Vec2::ZERO;
        let _ = sim.handle_client_msg(id, &ClientMsg::InputBatch { inputs: vec![inp] });
        let outs = sim.tick();
        let p = sim.player(id).unwrap();
        assert_ne!(p.state.grapple.phase, GrapplePhase::Attached);
        assert!(has_reject(&outs, id), "expected GrappleReject in {outs:?}");
        assert_eq!(p.grapple_attempts, 1);
        assert_eq!(p.grapple_confirms, 0);
    }

    #[test]
    fn valid_grapple_at_tower_confirms_and_attaches() {
        let (mut sim, ids) = sim_with(1);
        let id = ids[0];
        // 4 m west of shared-map grapple tower A (west face x=8), facing +X.
        sim.players.get_mut(&id).unwrap().state.pos = GRAPPLE_TOWER_A + Vec3::new(-5.0, -6.25, 0.0);
        let mut inp = input(1);
        inp.grapple_held = true;
        inp.move_vec = glam::Vec2::ZERO;
        inp.aim_dir = Vec3::X;
        let _ = sim.handle_client_msg(id, &ClientMsg::InputBatch { inputs: vec![inp] });
        let outs = sim.tick();
        let confirmed = outs.iter().any(|o| {
            o.to == id
                && matches!(
                    o.msg,
                    ServerMsg::Reliable(ReliableServerEvent::GrappleConfirm { .. })
                )
        });
        assert!(confirmed, "expected GrappleConfirm in {outs:?}");
        assert_eq!(
            sim.player(id).unwrap().state.grapple.phase,
            GrapplePhase::Attached
        );
    }

    #[test]
    fn duplicate_and_old_seq_ignored() {
        let (mut sim, ids) = sim_with(1);
        let id = ids[0];
        let _ = sim.handle_client_msg(
            id,
            &ClientMsg::InputBatch {
                inputs: vec![input(1)],
            },
        );
        let _ = sim.handle_client_msg(
            id,
            &ClientMsg::InputBatch {
                inputs: vec![input(1), input(0)],
            },
        );
        let p = sim.player(id).unwrap();
        assert_eq!(p.input_queue.len(), 1);
        assert_eq!(p.next_seq, Some(2));
        assert_eq!(p.violations, 0);
    }

    #[test]
    fn seq_jump_1000_rejected_and_flagged() {
        let (mut sim, ids) = sim_with(1);
        let id = ids[0];
        let _ = sim.handle_client_msg(
            id,
            &ClientMsg::InputBatch {
                inputs: vec![input(1)],
            },
        );
        let _ = sim.handle_client_msg(
            id,
            &ClientMsg::InputBatch {
                inputs: vec![input(1001)],
            },
        );
        let p = sim.player(id).unwrap();
        assert_eq!(p.input_queue.len(), 1, "jumped input must not enqueue");
        assert_eq!(p.next_seq, Some(2));
        assert_eq!(p.violations, 1);
    }

    /// Build a history with `target` boxes at `line_pos` at t_line and at
    /// `away_pos` at t_away, then fire from `shooter_eye` along +X at the
    /// given server_time_estimate. Returns (outgoing, target health).
    #[allow(clippy::too_many_arguments)] // test helper: flat position/time knobs at 2 call sites
    fn fire_with_history(
        sim: &mut ServerSim,
        shooter: u16,
        target: u16,
        line_pos: Vec3,
        away_pos: Vec3,
        t_line: f32,
        t_away: f32,
        estimate: f32,
    ) -> (Vec<Outgoing>, f32) {
        let mk_state = |pos: Vec3| {
            let mut s = sim.player(target).unwrap().state;
            s.pos = pos;
            s
        };
        let line_boxes = player_hit_boxes(target, &mk_state(line_pos));
        let away_boxes = player_hit_boxes(target, &mk_state(away_pos));
        sim.history.push(t_line, line_boxes);
        sim.history.push(t_away, away_boxes);
        let eye = sim.player(shooter).unwrap().state.eye_pos();
        // Aim at the target's chest where it was on the firing line
        // (a horizontal eye-level ray would legitimately hit the head box).
        let dir = (line_pos + Vec3::new(0.0, 0.9, 0.0) - eye).normalize();
        let outs = sim.handle_client_msg(
            shooter,
            &ClientMsg::Fire {
                seq: 7,
                server_time_estimate: estimate,
                origin: eye,
                dir,
                weapon_id: "rifle".to_string(),
            },
        );
        let health = sim.player(target).unwrap().state.health;
        (outs, health)
    }

    #[test]
    fn fire_at_strafing_target_with_rewind_registers() {
        let (mut sim, ids) = sim_with(2);
        let (shooter, target) = (ids[0], ids[1]);
        // Settle both onto the floor for 60 ticks (server_time = 1.0 s).
        sim.players.get_mut(&shooter).unwrap().state.pos = Vec3::new(28.0, 1.0, 32.0);
        sim.players.get_mut(&target).unwrap().state.pos = Vec3::new(33.0, 1.0, 37.0);
        for _ in 0..60 {
            let _ = sim.tick();
        }
        // Shooter back at a known eye (neutral ticks did not move anyone).
        sim.players.get_mut(&shooter).unwrap().state.pos = Vec3::new(28.0, 1.0, 32.0);
        sim.players.get_mut(&target).unwrap().state.pos = Vec3::new(33.0, 1.0, 37.0);
        sim.players.get_mut(&target).unwrap().state.shield = 0.0;
        // At t=0.75 (250 ms ago) target was on the +X line z=50; now it
        // has strafed to z=55. Estimate 0.85 -> render 0.75 -> hit.
        let (outs, health) = fire_with_history(
            &mut sim,
            shooter,
            target,
            Vec3::new(33.0, 1.0, 32.0),
            Vec3::new(33.0, 1.0, 37.0),
            0.75,
            1.0,
            0.85,
        );
        assert!(
            outs.iter().any(|o| matches!(
                o.msg,
                ServerMsg::Reliable(ReliableServerEvent::HitConfirm { killed: false, .. })
            )),
            "expected HitConfirm, got {outs:?}"
        );
        assert!(
            (health - 75.0).abs() < 1e-4,
            "health={health} (rifle 25 dmg)"
        );
    }

    #[test]
    fn rewind_400ms_is_clamped_and_misses() {
        let (mut sim, ids) = sim_with(2);
        let (shooter, target) = (ids[0], ids[1]);
        sim.players.get_mut(&shooter).unwrap().state.pos = Vec3::new(28.0, 1.0, 32.0);
        sim.players.get_mut(&target).unwrap().state.pos = Vec3::new(33.0, 1.0, 37.0);
        for _ in 0..60 {
            let _ = sim.tick();
        }
        sim.players.get_mut(&shooter).unwrap().state.pos = Vec3::new(28.0, 1.0, 32.0);
        sim.players.get_mut(&target).unwrap().state.pos = Vec3::new(33.0, 1.0, 37.0);
        sim.players.get_mut(&target).unwrap().state.shield = 0.0;
        // Target was on the firing line only at t=0.60 (400 ms ago) and
        // away by t=0.75. Estimate 0.70 -> render 0.60 requested, but the
        // 250 ms clamp rewinds only to 0.75 -> clean miss, no damage.
        let (outs, health) = fire_with_history(
            &mut sim,
            shooter,
            target,
            Vec3::new(33.0, 1.0, 32.0),
            Vec3::new(33.0, 1.0, 37.0),
            0.60,
            0.75,
            0.70,
        );
        assert!(
            !outs.iter().any(|o| matches!(
                o.msg,
                ServerMsg::Reliable(ReliableServerEvent::HitConfirm { .. })
            )),
            "clamped shot must not register, got {outs:?}"
        );
        assert!((health - 100.0).abs() < 1e-4, "health={health}");
    }

    #[test]
    fn fire_origin_spoof_retracted() {
        let (mut sim, ids) = sim_with(2);
        let shooter = ids[0];
        let eye = sim.player(shooter).unwrap().state.eye_pos();
        let outs = sim.handle_client_msg(
            shooter,
            &ClientMsg::Fire {
                seq: 3,
                server_time_estimate: sim.server_time(),
                origin: eye + Vec3::new(5.0, 0.0, 0.0), // 5 m from server eye
                dir: Vec3::X,
                weapon_id: "rifle".to_string(),
            },
        );
        assert!(outs.iter().any(|o| matches!(
            o.msg,
            ServerMsg::Reliable(ReliableServerEvent::HitRetract { seq: 3 })
        )));
        assert_eq!(sim.player(shooter).unwrap().shots_fired, 0);
    }

    #[test]
    fn zone_kills_outside_player() {
        let (mut sim, ids) = sim_with(1);
        let id = ids[0];
        // Map corner is ~42 m from centre: outside the 40 m test-map start zone.
        let p = sim.players.get_mut(&id).unwrap();
        p.state.pos = Vec3::new(2.0, 1.0, 2.0);
        p.state.health = 0.1;
        p.state.shield = 0.0;
        let mut saw_death = false;
        for _ in 0..30 {
            for o in sim.tick() {
                if o.to == id
                    && matches!(
                        o.msg,
                        ServerMsg::Reliable(ReliableServerEvent::Death { cause })
                            if cause == "zone"
                    )
                {
                    saw_death = true;
                }
            }
        }
        assert!(saw_death, "expected zone Death event");
        assert!(!sim.player(id).unwrap().state.alive);
    }

    #[test]
    fn winner_declared_once_when_one_left() {
        let (mut sim, ids) = sim_with(2);
        let (winner, loser) = (ids[0], ids[1]);
        // Winner near centre, loser outside the zone with minimal health.
        sim.players.get_mut(&winner).unwrap().state.pos = WORLD_CENTER + Vec3::new(0.0, 0.0, 0.0);
        let l = sim.players.get_mut(&loser).unwrap();
        l.state.pos = Vec3::new(2.0, 1.0, 2.0);
        l.state.health = 0.1;
        l.state.shield = 0.0;
        // MatchEnd is broadcast to every player; count emission rounds.
        let mut match_end_rounds = 0u32;
        let mut winner_seen = None;
        for _ in 0..40 {
            let mut round_seen = false;
            for o in sim.tick() {
                if let ServerMsg::Reliable(ReliableServerEvent::MatchEnd { winner_id }) = o.msg {
                    round_seen = true;
                    winner_seen = Some(winner_id);
                }
            }
            if round_seen {
                match_end_rounds += 1;
            }
        }
        assert_eq!(match_end_rounds, 1, "MatchEnd must fire exactly once");
        assert_eq!(winner_seen, Some(winner));
        assert!(sim.match_ended);
    }

    #[test]
    fn shop_purchase_validates_balance_store() {
        let (mut sim, ids) = sim_with(1);
        let id = ids[0];
        // Join-grant landed in the store on add_player.
        assert_eq!(sim.wallet_balance(id), 1000);
        assert_eq!(sim.lock_store().balance(&id.to_string()), 1000);
        // Affordable skin (300): debit + grant.
        let outs = sim.handle_client_msg(
            id,
            &ClientMsg::Reliable(ReliableClientEvent::ShopPurchase {
                skin_id: "ninja_crimson".to_string(),
            }),
        );
        assert!(outs.iter().any(|o| matches!(
            &o.msg,
            ServerMsg::Reliable(ReliableServerEvent::ShopResult { ok: true, .. })
        )));
        assert_eq!(sim.wallet_balance(id), 700);
        assert_eq!(sim.lock_store().balance(&id.to_string()), 700);
        assert_eq!(sim.owned_skins(id), vec!["ninja_crimson".to_string()]);
        // Too expensive now (1500 > 700): rejected, balance unchanged.
        let outs = sim.handle_client_msg(
            id,
            &ClientMsg::Reliable(ReliableClientEvent::ShopPurchase {
                skin_id: "samurai_base".to_string(),
            }),
        );
        assert!(outs.iter().any(|o| matches!(
            &o.msg,
            ServerMsg::Reliable(ReliableServerEvent::ShopResult { ok: false, .. })
        )));
        assert_eq!(sim.wallet_balance(id), 700);
    }

    // -- ammo / reload -------------------------------------------------------

    fn fire_msg(sim: &ServerSim, id: u16, seq: u32, weapon: &str) -> ClientMsg {
        let eye = sim.player(id).unwrap().state.eye_pos();
        ClientMsg::Fire {
            seq,
            server_time_estimate: sim.server_time(),
            origin: eye,
            dir: Vec3::X,
            weapon_id: weapon.to_string(),
        }
    }

    #[test]
    fn accepted_fire_broadcasts_remote_shot_to_others_only() {
        let (mut sim, ids) = sim_with(2);
        let (shooter, other) = (ids[0], ids[1]);
        let outs = sim.handle_client_msg(shooter, &fire_msg(&sim, shooter, 1, "rifle"));
        assert!(
            outs.iter().any(|o| o.to == other
                && matches!(
                    o.msg,
                    ServerMsg::Reliable(ReliableServerEvent::RemoteShot { shooter: s, .. }) if s == shooter
                )),
            "other player must get RemoteShot: {outs:?}"
        );
        assert!(
            !outs.iter().any(|o| o.to == shooter
                && matches!(
                    o.msg,
                    ServerMsg::Reliable(ReliableServerEvent::RemoteShot { .. })
                )),
            "shooter must not get own RemoteShot"
        );
    }

    fn tick_collect(sim: &mut ServerSim, n: u64) -> Vec<Outgoing> {
        let mut all = Vec::new();
        for _ in 0..n {
            all.extend(sim.tick());
        }
        all
    }

    fn has_retract(outs: &[Outgoing], id: u16, seq: u32) -> bool {
        outs.iter().any(|o| {
            o.to == id
                && matches!(
                    o.msg,
                    ServerMsg::Reliable(ReliableServerEvent::HitRetract { seq: s }) if s == seq
                )
        })
    }

    fn ammo_of(sim: &ServerSim, id: u16, weapon: &str) -> (u32, bool) {
        let a = &sim.player(id).unwrap().ammo[weapon];
        (a.ammo_left, a.reloading_until_tick.is_some())
    }

    #[test]
    fn mag_empties_after_mag_size_shots_then_auto_reloads() {
        let (mut sim, ids) = sim_with(1);
        let id = ids[0];
        // Rifle: mag 30, interval 0.12 s = 8 ticks at 60 Hz.
        for shot in 0..30u32 {
            let outs = sim.handle_client_msg(id, &fire_msg(&sim, id, shot + 1, "rifle"));
            assert!(
                !has_retract(&outs, id, shot + 1),
                "shot {} wrongly retracted: {outs:?}",
                shot + 1
            );
            let _ = tick_collect(&mut sim, 8);
        }
        assert_eq!(ammo_of(&sim, id, "rifle"), (0, false));
        // Empty trigger pull: retract + reload starts.
        let outs = sim.handle_client_msg(id, &fire_msg(&sim, id, 31, "rifle"));
        assert!(has_retract(&outs, id, 31), "empty shot must retract");
        assert!(outs.iter().any(|o| matches!(
            &o.msg,
            ServerMsg::Reliable(ReliableServerEvent::AmmoUpdate {
                ammo_left: 0,
                reloading: true
            })
        )));
        assert_eq!(ammo_of(&sim, id, "rifle"), (0, true));
        // Fire while reloading is spoofed/rejected.
        let outs = sim.handle_client_msg(id, &fire_msg(&sim, id, 32, "rifle"));
        assert!(
            has_retract(&outs, id, 32),
            "fire while reloading must retract"
        );
        // Reload (1.6 s) completes in tick(): refill + AmmoUpdate.
        let outs = tick_collect(&mut sim, 150);
        assert!(
            outs.iter().any(|o| {
                o.to == id
                    && matches!(
                        o.msg,
                        ServerMsg::Reliable(ReliableServerEvent::AmmoUpdate {
                            ammo_left: 30,
                            reloading: false
                        })
                    )
            }),
            "expected refill AmmoUpdate, got {outs:?}"
        );
        assert_eq!(ammo_of(&sim, id, "rifle"), (30, false));
    }

    #[test]
    fn manual_reload_event_reloads_current_weapon() {
        let (mut sim, ids) = sim_with(1);
        let id = ids[0];
        let outs = sim.handle_client_msg(id, &fire_msg(&sim, id, 1, "rifle"));
        assert!(!has_retract(&outs, id, 1));
        assert_eq!(ammo_of(&sim, id, "rifle"), (29, false));
        // Manual Reload accepted -> AmmoUpdate reloading=true.
        let outs = sim.handle_client_msg(id, &ClientMsg::Reliable(ReliableClientEvent::Reload));
        assert!(
            outs.iter().any(|o| matches!(
                &o.msg,
                ServerMsg::Reliable(ReliableServerEvent::AmmoUpdate {
                    ammo_left: 29,
                    reloading: true
                })
            )),
            "expected reload-accepted AmmoUpdate, got {outs:?}"
        );
        // Spoofed fire mid-reload rejected.
        let outs = sim.handle_client_msg(id, &fire_msg(&sim, id, 2, "rifle"));
        assert!(has_retract(&outs, id, 2));
        let _ = tick_collect(&mut sim, 150);
        assert_eq!(ammo_of(&sim, id, "rifle"), (30, false));
        // Firing works again afterwards (interval long past).
        let outs = sim.handle_client_msg(id, &fire_msg(&sim, id, 3, "rifle"));
        assert!(
            !has_retract(&outs, id, 3),
            "post-reload shot retracted: {outs:?}"
        );
        assert_eq!(ammo_of(&sim, id, "rifle"), (29, false));
    }

    #[test]
    fn hit_confirm_carries_ammo_left() {
        let (mut sim, ids) = sim_with(2);
        let (shooter, target) = (ids[0], ids[1]);
        sim.players.get_mut(&shooter).unwrap().state.pos = Vec3::new(28.0, 1.0, 32.0);
        sim.players.get_mut(&target).unwrap().state.pos = Vec3::new(33.0, 1.0, 32.0);
        sim.players.get_mut(&target).unwrap().state.shield = 0.0;
        let _ = tick_collect(&mut sim, 10);
        sim.players.get_mut(&shooter).unwrap().state.pos = Vec3::new(28.0, 1.0, 32.0);
        let eye = sim.player(shooter).unwrap().state.eye_pos();
        let dir = (Vec3::new(33.0, 1.9, 32.0) - eye).normalize();
        let outs = sim.handle_client_msg(
            shooter,
            &ClientMsg::Fire {
                seq: 5,
                server_time_estimate: sim.server_time(),
                origin: eye,
                dir,
                weapon_id: "rifle".to_string(),
            },
        );
        assert!(
            outs.iter().any(|o| matches!(
                &o.msg,
                ServerMsg::Reliable(ReliableServerEvent::HitConfirm { ammo_left: 29, .. })
            )),
            "expected HitConfirm ammo_left=29, got {outs:?}"
        );
        assert_eq!(ammo_of(&sim, shooter, "rifle"), (29, false));
    }

    // -- lobby / match state machine ------------------------------------------

    fn lobby_sim(n: usize) -> (ServerSim, Vec<u16>) {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut sim =
            ServerSim::with_lobby_store(load_config(), default_weapons(), default_skins(), store);
        let mut ids = Vec::new();
        for i in 0..n {
            ids.push(
                sim.add_player(format!("p{i}"), None)
                    .expect("join should succeed"),
            );
        }
        (sim, ids)
    }

    fn lobby_update(outs: &[Outgoing], id: u16) -> Option<(Vec<u16>, u16, u8)> {
        // Last match: handler returns may prefix queued join broadcasts.
        outs.iter().rev().find_map(|o| match (&o.msg, o.to == id) {
            (
                ServerMsg::Reliable(ReliableServerEvent::LobbyUpdate {
                    ready,
                    total,
                    state,
                }),
                true,
            ) => Some((ready.clone(), *total, *state)),
            _ => None,
        })
    }

    fn ready(sim: &mut ServerSim, id: u16) -> Vec<Outgoing> {
        sim.handle_client_msg(id, &ClientMsg::Reliable(ReliableClientEvent::Ready))
    }

    #[test]
    fn ready_flow_toggles_then_starts_countdown() {
        let (mut sim, ids) = lobby_sim(2);
        let (a, b) = (ids[0], ids[1]);
        assert_eq!(sim.match_state, MATCH_STATE_LOBBY);
        // Join broadcasts drained on first handler call included.
        let outs = ready(&mut sim, a);
        assert_eq!(
            lobby_update(&outs, a),
            Some((vec![a], 2, MATCH_STATE_LOBBY))
        );
        assert_eq!(sim.match_state, MATCH_STATE_LOBBY);
        // Toggle off again.
        let outs = ready(&mut sim, a);
        assert_eq!(lobby_update(&outs, a), Some((vec![], 2, MATCH_STATE_LOBBY)));
        // Both ready -> Countdown (180 ticks).
        let _ = ready(&mut sim, a);
        let outs = ready(&mut sim, b);
        assert_eq!(
            lobby_update(&outs, a),
            Some((vec![a, b], 2, MATCH_STATE_COUNTDOWN))
        );
        assert_eq!(sim.match_state, MATCH_STATE_COUNTDOWN);
        assert_eq!(sim.countdown_ticks, COUNTDOWN_TICKS);
    }

    #[test]
    fn countdown_freezes_movement_then_match_start_once() {
        let (mut sim, ids) = lobby_sim(2);
        let (a, b) = (ids[0], ids[1]);
        let spawn_pos = sim.player(a).unwrap().state.pos;
        // Movement frozen already in Lobby.
        let _ = sim.handle_client_msg(
            a,
            &ClientMsg::InputBatch {
                inputs: vec![input(1)],
            },
        );
        let _ = tick_collect(&mut sim, 5);
        assert_eq!(sim.player(a).unwrap().state.pos, spawn_pos);
        // Enter countdown.
        let _ = ready(&mut sim, a);
        let _ = ready(&mut sim, b);
        assert_eq!(sim.match_state, MATCH_STATE_COUNTDOWN);
        // Movement + fire frozen during countdown.
        let _ = sim.handle_client_msg(
            a,
            &ClientMsg::InputBatch {
                inputs: vec![input(2)],
            },
        );
        let outs = sim.handle_client_msg(a, &fire_msg(&sim, a, 9, "rifle"));
        assert!(has_retract(&outs, a, 9), "countdown fire must retract");
        let _ = tick_collect(&mut sim, 30);
        assert_eq!(sim.player(a).unwrap().state.pos, spawn_pos);
        // Run the countdown out; MatchStart exactly once per player.
        let mut starts = 0u32;
        let mut guard = 0;
        while sim.match_state != MATCH_STATE_LIVE && guard < 300 {
            for o in sim.tick() {
                if matches!(
                    o.msg,
                    ServerMsg::Reliable(ReliableServerEvent::MatchStart { seed: MATCH_SEED })
                ) && o.to == a
                {
                    starts += 1;
                }
            }
            guard += 1;
        }
        assert_eq!(sim.match_state, MATCH_STATE_LIVE);
        assert_eq!(starts, 1, "MatchStart must fire exactly once");
        let outs = tick_collect(&mut sim, 10);
        assert!(!outs.iter().any(|o| matches!(
            o.msg,
            ServerMsg::Reliable(ReliableServerEvent::MatchStart { .. })
        )));
        // Live now: sprint input moves the player off spawn.
        let start_live_pos = sim.player(a).unwrap().state.pos;
        let _ = sim.handle_client_msg(
            a,
            &ClientMsg::InputBatch {
                inputs: vec![input(3)],
            },
        );
        let _ = tick_collect(&mut sim, 30);
        assert!(
            sim.player(a).unwrap().state.pos.distance(start_live_pos) > 0.05,
            "player should move once Live"
        );
    }

    #[test]
    fn rematch_after_end_returns_to_lobby() {
        let (mut sim, ids) = lobby_sim(2);
        let (winner, loser) = (ids[0], ids[1]);
        let _ = ready(&mut sim, winner);
        let _ = ready(&mut sim, loser);
        // Countdown -> Live.
        let mut guard = 0;
        while sim.match_state != MATCH_STATE_LIVE && guard < 300 {
            let _ = sim.tick();
            guard += 1;
        }
        assert_eq!(sim.match_state, MATCH_STATE_LIVE);
        // End the match via zone death of the loser.
        sim.players.get_mut(&winner).unwrap().state.pos = WORLD_CENTER;
        let l = sim.players.get_mut(&loser).unwrap();
        l.state.pos = Vec3::new(2.0, 1.0, 2.0);
        l.state.health = 0.1;
        l.state.shield = 0.0;
        let mut saw_end = false;
        for _ in 0..60 {
            for o in sim.tick() {
                if matches!(
                    o.msg,
                    ServerMsg::Reliable(ReliableServerEvent::MatchEnd { .. })
                ) {
                    saw_end = true;
                }
            }
            if saw_end {
                break;
            }
        }
        assert!(saw_end, "expected MatchEnd");
        assert_eq!(sim.match_state, MATCH_STATE_ENDED);
        assert!(sim.match_ended);
        // One Ready is not enough to rematch.
        let outs = ready(&mut sim, winner);
        assert_eq!(sim.match_state, MATCH_STATE_ENDED);
        assert_eq!(
            lobby_update(&outs, winner),
            Some((vec![winner], 2, MATCH_STATE_ENDED))
        );
        // All ready -> back to Lobby, reset (alive, ready cleared).
        let outs = ready(&mut sim, loser);
        assert_eq!(sim.match_state, MATCH_STATE_LOBBY);
        assert!(!sim.match_ended);
        assert_eq!(
            lobby_update(&outs, winner),
            Some((vec![], 2, MATCH_STATE_LOBBY))
        );
        assert!(sim.player(loser).unwrap().state.alive);
        assert_eq!(sim.player(loser).unwrap().state.health, 100.0);
        // Rematch counts down again.
        let _ = ready(&mut sim, winner);
        let _ = ready(&mut sim, loser);
        assert_eq!(sim.match_state, MATCH_STATE_COUNTDOWN);
    }

    // -- weapon switching / floor loot ----------------------------------------

    fn switch_msg(weapon: &str) -> ClientMsg {
        ClientMsg::Reliable(ReliableClientEvent::SwitchWeapon {
            weapon_id: weapon.to_string(),
        })
    }

    fn pickup_msg(loot_id: u32) -> ClientMsg {
        ClientMsg::Reliable(ReliableClientEvent::PickupLoot { loot_id })
    }

    fn teleport(sim: &mut ServerSim, id: u16, pos: Vec3) {
        sim.players.get_mut(&id).unwrap().state.pos = pos;
    }

    fn pickup_to(sim: &mut ServerSim, id: u16, loot_idx: usize) -> Vec<Outgoing> {
        let (lid, pos) = {
            let l = &sim.loot[loot_idx];
            (l.loot_id, l.pos)
        };
        teleport(sim, id, pos);
        sim.handle_client_msg(id, &pickup_msg(lid))
    }

    fn pickup_result(outs: &[Outgoing], id: u16) -> Option<(bool, String)> {
        outs.iter().find_map(|o| match (&o.msg, o.to == id) {
            (
                ServerMsg::Reliable(ReliableServerEvent::LootPickupResult { ok, reason, .. }),
                true,
            ) => Some((*ok, reason.clone())),
            _ => None,
        })
    }

    type WeaponSlotTuple = (String, u32, bool);
    type WeaponStateTuple = (String, String, Vec<WeaponSlotTuple>);

    fn weapon_state(outs: &[Outgoing], id: u16) -> Option<WeaponStateTuple> {
        outs.iter().rev().find_map(|o| match (&o.msg, o.to == id) {
            (
                ServerMsg::Reliable(ReliableServerEvent::WeaponState {
                    equipped,
                    previous,
                    slots,
                }),
                true,
            ) => Some((
                equipped.clone(),
                previous.clone(),
                slots
                    .iter()
                    .map(|s| (s.weapon_id.clone(), s.ammo_left, s.reloading))
                    .collect(),
            )),
            _ => None,
        })
    }

    #[test]
    fn switch_requires_ownership_then_previous_and_cooldown() {
        let (mut sim, ids) = sim_with(1);
        let id = ids[0];
        // Default catalog: loot point 0 is the shotgun (catalog minus starter).
        assert_eq!(sim.loot[0].weapon_id, "shotgun");
        // Unowned switch: rejected, equipped/resync unchanged, violation counted.
        let outs = sim.handle_client_msg(id, &switch_msg("shotgun"));
        assert_eq!(weapon_state(&outs, id).unwrap().0, "rifle");
        assert_eq!(sim.player(id).unwrap().owned_weapons, vec!["rifle"]);
        assert!(sim.player(id).unwrap().violations >= 1);
        // Pickup grants + equips the shotgun, previous = rifle.
        let outs = pickup_to(&mut sim, id, 0);
        assert_eq!(pickup_result(&outs, id), Some((true, "ok".to_string())));
        assert_eq!(sim.player(id).unwrap().current_weapon, "shotgun");
        assert_eq!(sim.player(id).unwrap().previous_weapon, "rifle");
        assert_eq!(
            sim.player(id).unwrap().owned_weapons,
            vec!["rifle", "shotgun"]
        );
        // Switch back to the rifle, then Q is cooldown-rejected...
        let outs = sim.handle_client_msg(id, &switch_msg("rifle"));
        assert_eq!(weapon_state(&outs, id).unwrap().0, "rifle");
        let outs = sim.handle_client_msg(
            id,
            &ClientMsg::Reliable(ReliableClientEvent::SwitchWeaponPrevious),
        );
        assert_eq!(
            weapon_state(&outs, id).unwrap().0,
            "rifle",
            "immediate Q must be cooldown-rejected"
        );
        // ...and accepted after the cooldown elapses.
        let _ = tick_collect(&mut sim, SWITCH_COOLDOWN_TICKS);
        let outs = sim.handle_client_msg(
            id,
            &ClientMsg::Reliable(ReliableClientEvent::SwitchWeaponPrevious),
        );
        let (equipped, previous, _) = weapon_state(&outs, id).unwrap();
        assert_eq!((equipped.as_str(), previous.as_str()), ("shotgun", "rifle"));
        assert_eq!(sim.player(id).unwrap().current_weapon, "shotgun");
    }

    #[test]
    fn pickup_range_and_los_rejections_then_success() {
        let (mut sim, ids) = sim_with(1);
        let id = ids[0];
        // Spawn (32,1,32) is >3 m from loot 1 (28,1,28): out of range.
        let lid = sim.loot[0].loot_id;
        let outs = sim.handle_client_msg(id, &pickup_msg(lid));
        let (ok, reason) = pickup_result(&outs, id).unwrap();
        assert!(!ok && reason.contains("range"), "got {reason}");
        assert!(!sim.loot[0].taken);
        // Within range of loot 5 (6.5,1,9) but tower A's column blocks LOS.
        assert_eq!(sim.loot[4].weapon_id, "sniper");
        teleport(&mut sim, id, Vec3::new(9.2, 1.0, 7.8));
        assert!(
            sim.player(id).unwrap().state.pos.distance(sim.loot[4].pos)
                <= shared::protocol::LOOT_PICKUP_RANGE_M,
            "LOS test must start inside pickup range"
        );
        let lid5 = sim.loot[4].loot_id;
        let outs = sim.handle_client_msg(id, &pickup_msg(lid5));
        let (ok, reason) = pickup_result(&outs, id).unwrap();
        assert!(!ok && reason.contains("line of sight"), "got {reason}");
        assert!(!sim.loot[4].taken);
        assert_eq!(sim.player(id).unwrap().owned_weapons, vec!["rifle"]);
        // In range with clear LOS on the open plateau: success + despawn.
        let outs = pickup_to(&mut sim, id, 0);
        assert_eq!(pickup_result(&outs, id), Some((true, "ok".to_string())));
        assert!(sim.loot[0].taken);
        assert!(outs.iter().any(|o| matches!(
            &o.msg,
            ServerMsg::Reliable(ReliableServerEvent::LootDespawn { loot_id: 1 })
        )));
        // Second attempt on the taken item: already taken.
        let _ = tick_collect(&mut sim, PICKUP_COOLDOWN_TICKS);
        let loot0_pos = sim.loot[0].pos;
        teleport(&mut sim, id, loot0_pos);
        let outs = sim.handle_client_msg(id, &pickup_msg(1));
        let (ok, reason) = pickup_result(&outs, id).unwrap();
        assert!(!ok && reason.contains("already taken"), "got {reason}");
    }

    #[test]
    fn duplicate_pickup_refills_no_slot_and_full_inventory_rejects() {
        let (mut sim, ids) = sim_with(1);
        let id = ids[0];
        // Loot cycle with default_weapons: shotgun, sniper, smg, shotgun, ...
        let outs = pickup_to(&mut sim, id, 0); // shotgun
        assert!(pickup_result(&outs, id).unwrap().0);
        assert_eq!(ammo_of(&sim, id, "shotgun"), (6, false));
        // Drain the shotgun magazine, then pick up the duplicate shotgun.
        sim.players
            .get_mut(&id)
            .unwrap()
            .ammo
            .get_mut("shotgun")
            .unwrap()
            .ammo_left = 1;
        let _ = tick_collect(&mut sim, PICKUP_COOLDOWN_TICKS);
        assert_eq!(sim.loot[3].weapon_id, "shotgun");
        let outs = pickup_to(&mut sim, id, 3);
        assert_eq!(pickup_result(&outs, id), Some((true, "ok".to_string())));
        assert_eq!(
            sim.player(id).unwrap().owned_weapons,
            vec!["rifle", "shotgun"],
            "duplicate must not add a slot"
        );
        assert_eq!(
            ammo_of(&sim, id, "shotgun"),
            (6, false),
            "duplicate refills"
        );
        assert_eq!(sim.player(id).unwrap().current_weapon, "shotgun");
        // Third slot: sniper. Fourth distinct weapon (smg): inventory full.
        let _ = tick_collect(&mut sim, PICKUP_COOLDOWN_TICKS);
        let outs = pickup_to(&mut sim, id, 1); // sniper
        assert!(pickup_result(&outs, id).unwrap().0);
        assert_eq!(sim.player(id).unwrap().owned_weapons.len(), 3);
        assert_eq!(sim.player(id).unwrap().current_weapon, "sniper");
        let _ = tick_collect(&mut sim, PICKUP_COOLDOWN_TICKS);
        assert_eq!(sim.loot[2].weapon_id, "smg");
        let outs = pickup_to(&mut sim, id, 2); // smg, inventory full
        let (ok, reason) = pickup_result(&outs, id).unwrap();
        assert!(!ok && reason.contains("inventory full"), "got {reason}");
        assert!(!sim.loot[2].taken, "rejected pickup leaves loot on the map");
        assert_eq!(sim.player(id).unwrap().current_weapon, "sniper");
        assert!(
            !sim.player(id)
                .unwrap()
                .owned_weapons
                .iter()
                .any(|w| w == "smg")
        );
    }

    #[test]
    fn fire_requires_equipped_weapon() {
        let (mut sim, ids) = sim_with(1);
        let id = ids[0];
        // Unowned + unequipped weapon: retracted, no shot consumed.
        let outs = sim.handle_client_msg(id, &fire_msg(&sim, id, 1, "shotgun"));
        assert!(has_retract(&outs, id, 1));
        assert_eq!(sim.player(id).unwrap().shots_fired, 0);
        // After pickup the shotgun is equipped and fires (mag -1).
        let _ = pickup_to(&mut sim, id, 0);
        let outs = sim.handle_client_msg(id, &fire_msg(&sim, id, 2, "shotgun"));
        assert!(
            !has_retract(&outs, id, 2),
            "equipped shot retracted: {outs:?}"
        );
        assert_eq!(ammo_of(&sim, id, "shotgun"), (5, false));
        assert_eq!(sim.player(id).unwrap().shots_fired, 1);
        // The holstered rifle now retracts and keeps its full magazine.
        let outs = sim.handle_client_msg(id, &fire_msg(&sim, id, 3, "rifle"));
        assert!(has_retract(&outs, id, 3));
        assert_eq!(ammo_of(&sim, id, "rifle"), (30, false));
        assert_eq!(sim.player(id).unwrap().shots_fired, 1);
    }

    #[test]
    fn switch_and_pickup_rejected_when_dead_or_not_live() {
        // Lobby: pickup and switch are inert (state resync only).
        let (mut sim, ids) = lobby_sim(1);
        let id = ids[0];
        let outs = pickup_to(&mut sim, id, 0);
        let (ok, reason) = pickup_result(&outs, id).unwrap();
        assert!(!ok && reason.contains("not live"), "got {reason}");
        let outs = sim.handle_client_msg(id, &switch_msg("shotgun"));
        assert_eq!(weapon_state(&outs, id).unwrap().0, "rifle");
        assert_eq!(sim.player(id).unwrap().owned_weapons, vec!["rifle"]);
        assert!(!sim.loot[0].taken);
        // Dead (Live): same gates by aliveness.
        let (mut sim, ids) = sim_with(1);
        let id = ids[0];
        sim.players.get_mut(&id).unwrap().state.alive = false;
        let outs = pickup_to(&mut sim, id, 0);
        let (ok, reason) = pickup_result(&outs, id).unwrap();
        assert!(!ok && reason == "dead", "got {reason}");
        let outs = sim.handle_client_msg(id, &switch_msg("shotgun"));
        assert_eq!(weapon_state(&outs, id).unwrap().0, "rifle");
        assert_eq!(sim.player(id).unwrap().owned_weapons, vec!["rifle"]);
    }

    #[test]
    fn loot_and_inventory_reset_on_match_reset() {
        let (mut sim, ids) = sim_with(1);
        let id = ids[0];
        let _ = pickup_to(&mut sim, id, 0);
        assert_eq!(sim.player(id).unwrap().owned_weapons.len(), 2);
        assert!(sim.loot[0].taken);
        sim.reset_players_to_spawns();
        assert_eq!(sim.player(id).unwrap().owned_weapons, vec!["rifle"]);
        assert_eq!(sim.player(id).unwrap().current_weapon, "rifle");
        assert_eq!(sim.player(id).unwrap().previous_weapon, "");
        assert!(sim.loot.iter().all(|l| !l.taken), "loot respawns");
        assert_eq!(sim.loot.len(), loot_points().len());
        assert_eq!(ammo_of(&sim, id, "rifle"), (30, false));
    }

    #[test]
    fn embedded_loot_build_snaps_and_cycles_weapons() {
        // Pure embedded path (no env mutation): a grid with a floor
        // (surface y=0.25) and a raised platform block (voxels
        // x 160..192, z 80..112, y 0..8; surface y=2.0). Authored
        // loot y values are deliberately wrong — the snap replaces
        // them with surface + 0.5, mirroring derived snapped loot.
        let mut grid = VoxelGrid::empty(glam::IVec3::new(256, 40, 256));
        grid.fill_box(glam::IVec3::new(0, 0, 0), glam::IVec3::new(255, 0, 255), 1);
        grid.fill_box(
            glam::IVec3::new(160, 1, 80),
            glam::IVec3::new(191, 7, 111),
            1,
        );
        let weapons = default_weapons();
        let embedded = [
            Vec3::new(8.0, 99.0, 8.0),   // floor column
            Vec3::new(44.0, 9.9, 24.0),  // platform column
            Vec3::new(20.0, -3.0, 52.0), // floor column
            Vec3::new(12.5, 0.0, 30.25), // floor column
        ];
        let loot = build_loot_on_grid_with_embedded(&weapons, &grid, &embedded);
        assert_eq!(loot.len(), embedded.len(), "one entity per embedded point");
        // xz preserved as authored; y = column surface + 0.5.
        let want_y = [0.75, 2.5, 0.75, 0.75];
        for (i, (entity, authored)) in loot.iter().zip(&embedded).enumerate() {
            assert_eq!(entity.loot_id, (i + 1) as u32, "entity {i}");
            assert_eq!(entity.pos.x, authored.x, "entity {i} xz preserved");
            assert_eq!(entity.pos.z, authored.z, "entity {i} xz preserved");
            assert_eq!(entity.pos.y, want_y[i], "entity {i} snapped y");
            assert_eq!(
                entity.pos,
                snap_loot_to_grid(&grid, *authored),
                "entity {i} matches snap_loot_to_grid"
            );
            assert!(!entity.taken, "entity {i}");
        }
        // Weapon assignment is the derived cycle verbatim: catalog
        // minus starter (index 0), cycling, full magazine.
        let cycle = &weapons[1..];
        for (i, entity) in loot.iter().enumerate() {
            let want = &cycle[i % cycle.len()];
            assert_eq!(entity.weapon_id, want.id, "entity {i} weapon cycle");
            assert_eq!(entity.ammo_left, want.mag_size, "entity {i} full mag");
        }
        // Same cycle prefix as derived loot for the same catalog:
        // derived point i and embedded point i carry the same weapon.
        let derived = build_loot_on_grid(&weapons, &grid);
        for (i, entity) in loot.iter().enumerate() {
            assert_eq!(entity.weapon_id, derived[i].weapon_id, "entity {i}");
            assert_eq!(entity.ammo_left, derived[i].ammo_left, "entity {i}");
            assert_eq!(entity.loot_id, derived[i].loot_id, "entity {i}");
        }
        // No weapons -> no loot entities, embedded or not.
        assert!(build_loot_on_grid_with_embedded(&[], &grid, &embedded).is_empty());
    }

    #[test]
    fn embedded_loot_empty_falls_back_to_derived() {
        // Empty embedded set (generated modes / file embedding
        // none) is exactly the derived build, entity for entity.
        let grid = shared::voxel::build_test_map(shared::TEST_MAP_SEED);
        let weapons = default_weapons();
        assert_eq!(
            build_loot_on_grid_with_embedded(&weapons, &grid, &[]),
            build_loot_on_grid(&weapons, &grid)
        );
    }

    #[test]
    fn reset_rebuilds_loot_from_stored_embedded_points() {
        // Match-reset path (reset_players_to_spawns): a stored
        // embedded set drives the rebuilt loot, snapped onto the
        // sim world (spawn-plateau surface y=1.0 -> loot y=1.5).
        let (mut sim, _ids) = sim_with(1);
        sim.brmp_loot_points = Some(vec![
            Vec3::new(28.0, 42.0, 28.0),
            Vec3::new(36.0, -1.0, 36.0),
        ]);
        sim.reset_players_to_spawns();
        assert_eq!(sim.loot.len(), 2);
        assert_eq!(sim.loot[0].pos, Vec3::new(28.0, 1.5, 28.0));
        assert_eq!(sim.loot[1].pos, Vec3::new(36.0, 1.5, 36.0));
        // Clearing the stored set restores derived loot on reset.
        sim.brmp_loot_points = None;
        sim.reset_players_to_spawns();
        assert_eq!(sim.loot.len(), loot_points().len());
    }

    #[test]
    fn bot_picks_up_loot_on_contact() {
        let (mut sim, _ids) = sim_with(0);
        let bot = sim.add_bot("bot-loot".into(), 99).expect("bot joins");
        // Teleport the bot onto the first loot point; drive_bots must
        // pick it up through the validated handler within a few ticks.
        let loot_pos = sim.loot[0].pos;
        let loot_id = sim.loot[0].loot_id;
        sim.players.get_mut(&bot).unwrap().state.pos = loot_pos;
        for _ in 0..10 {
            sim.tick();
        }
        let entry = sim.player(bot).unwrap();
        assert!(
            entry.owned_weapons.len() > 1,
            "bot should own a second weapon after pickup, owns {:?}",
            entry.owned_weapons
        );
        assert!(
            sim.loot
                .iter()
                .find(|l| l.loot_id == loot_id)
                .unwrap()
                .taken,
            "loot entity must be taken"
        );
    }

    #[test]
    fn live_bots_move_and_lobby_ready_starts_countdown() {
        // Live-state sim: bots registered via add_bot are driven inside
        // tick() — they leave spawn and traverse real distance.
        let (mut sim, _ids) = sim_with(0);
        let b1 = sim.add_bot("bot-1".into(), 42).expect("bot joins");
        let b2 = sim.add_bot("bot-2".into(), 42).expect("bot joins");
        assert_eq!(sim.bots.len(), 2);
        let start1 = sim.player(b1).unwrap().state.pos;
        let start2 = sim.player(b2).unwrap().state.pos;
        assert_ne!(start1, start2);
        let mut travelled = 0.0f32;
        let mut prev = sim.player(b1).unwrap().state.pos;
        for _ in 0..600 {
            sim.tick();
            let p = sim.player(b1).unwrap().state.pos;
            travelled += prev.distance(p);
            prev = p;
        }
        assert!(
            travelled > 10.0,
            "bot-1 travelled only {travelled:.1}m in 10s"
        );
        // Bots are ordinary players: snapshots are produced for them.
        let mut saw_snapshot = false;
        for _ in 0..120 {
            for o in sim.tick() {
                if o.to == b2 && matches!(o.msg, ServerMsg::Snapshot { .. }) {
                    saw_snapshot = true;
                }
            }
        }
        assert!(saw_snapshot, "bot never received a snapshot in 2s");
    }

    #[test]
    fn live_bots_in_lobby_are_ready_and_match_starts() {
        let store = SqliteStore::open_in_memory().expect("store");
        let mut sim =
            ServerSim::with_lobby_store(load_config(), default_weapons(), default_skins(), store);
        sim.add_bot("bot-0".into(), 7).expect("bot joins");
        // Single ready bot: first tick flips Lobby -> Countdown.
        for _ in 0..5 {
            sim.tick();
        }
        assert_eq!(sim.match_state, MATCH_STATE_COUNTDOWN);
        // Countdown runs out into Live with the bot driven thereafter.
        for _ in 0..300 {
            sim.tick();
        }
        assert_eq!(sim.match_state, MATCH_STATE_LIVE);
    }

    #[test]
    fn bot_harness_short_run_deterministic() {
        let a = run_bots(2, 1, 4242, 75, 75, 0, 0);
        let b = run_bots(2, 1, 4242, 75, 75, 0, 0);
        assert_eq!(a.ticks, 60);
        assert_eq!(a.positions_hash, b.positions_hash);
        assert_eq!(a.bots.len(), 2);
        for s in &a.bots {
            assert!(
                s.dist_traveled > 0.5,
                "bot {} barely moved: {}",
                s.id,
                s.dist_traveled
            );
        }
    }
}
