# Frozen contracts & file ownership (parallel PRs)

All branches start from skeleton `main`. **Only edit files you own.**
If a contract below is wrong, stop and report — do not silently change a
signature other branches compile against.

## Frozen shared API (`crates/shared`)
- `Config` (config.rs) — all tunables, `Default` = plan values, RON round-trip.
- `PlayerInput`, `PlayerState`, `MoveState`, `GrappleState`, `GrapplePhase` (movement.rs)
- `step(state, input, dt, world, cfg) -> PlayerState` — pure, deterministic.
- `validate_grapple(state, input, world, cfg) -> (GrappleVerdict, Option<Vec3>)`
- `WorldQuery` trait (world.rs): `is_solid`, `is_no_grapple`, `palette_at`,
  `raycast` (DDA default), `voxel_size`, `ground_height`.
- `VoxelGrid` (voxel.rs): dims, palette Vec<u8> (0=empty), `fill_box`, `set/get`.
- `protocol` (protocol.rs): `PROTOCOL_VERSION=1`, `MAX_PACKET_BYTES=1200`,
  `ClientMsg`/`ServerMsg`, `encode_client/server`, `decode_*`, quantization fns.
- `netcode` (netcode.rs): `PendingBuffer`, `reconcile`, `classify_recon_error`,
  `SnapshotBuffer`, `LagCompHistory`.
- `data` (data.rs): `WeaponDef`, `SkinDef`, `Rarity`, `daily_shop(day, len)`.
- `combat::apply_damage`, `zone::ZoneState::update/is_outside/damage_per_second`.

## Ownership
| Agent | Branch | Owns (only these) |
|---|---|---|
| 1 movement+voxel | feat/movement-voxel | crates/shared/src/movement.rs, voxel.rs, world.rs |
| 2 netcode logic | feat/netcode-logic | crates/shared/src/netcode.rs, protocol.rs |
| 3 economy/data | feat/economy-data | crates/shared/src/data.rs, combat.rs, zone.rs, data/*.ron |
| 4 server | feat/server | crates/server/** (+ server Cargo deps) |
| 5 client render | feat/client-render | crates/client/src/render.rs (new), crates/client/src/shaders/** if any |
| 6 client game/net | feat/client-game | crates/client/src/game.rs (new), crates/client/src/hud.rs (new) |
| 7 client audio | feat/client-audio | crates/client/src/audio.rs (new) |
| 8 tools/assets/docs | feat/tools-assets | crates/tools/**, assets/**, docs/** (except DECISIONS/CONTRACTS), tools scripts |

Shared integration points:
- Agents 5,6,7: `crates/client/src/main.rs` gets a **3-line wiring block**
  appended in a marked region (`// === SUBAGENT WIRING ===`). Conflict there
  is expected to be trivial; keep each block self-contained:
  `mod render; render::install(&mut app);` style. Prefer a public
  `pub fn install(app: &mut App)` in your module.
- Agent 4: server may add cmds/bin only inside crates/server.
- Agent 3: may add rusqlite **only** in crates/server/Cargo.toml? No —
  persistence impl goes in crates/server/src/store.rs but that file is
  agent 4's tree. Coordination: agent 3 delivers the `Store` trait +
  in-memory impl in shared (data.rs/economy module inside data.rs tree? put
  trait in crates/shared/src/data.rs), agent 4 wires SQLite impl later or
  agent 3's PR includes server store.rs as a new file only (no edits to
  existing server files). New file = safe.

## Rules for every PR
- `cargo test -p <your crate>` passes; note results in PR body.
- No fabricated asset URLs/licenses. Placeholders named `PLACEHOLDER_*`,
  listed in assets/MISSING.md (agent 8 owns that file; others just use names).
- No new external crate without checking crates.io compat with Bevy 0.20
  (state version+source in PR).
- Conventional Commit messages. One PR per branch (`gh pr create`).
