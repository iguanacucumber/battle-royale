# Battle Royale (voxel)

A first-person voxel battle royale in Rust with Bevy 0.20. Twenty players
drop onto a static voxel map, loot hitscan weapons, and fight while a zone
shrinks every 90 seconds. Movement is Apex-style — sprint, slide, slide-jump,
mantle, air-strafe — plus a grapple gun everyone carries. No building.

The hard constraint is hardware. This targets integrated graphics (Intel
UHD 620 / Vega 8 class, Vulkan 1.1), 2 cores / 4 threads, 4 GB RAM, 720p at
60 FPS. Everything below (greedy chunk meshing, baked lighting, fixed-tick
simulation, quantized snapshots) follows from that.

Status: playable locally against the authoritative server, and the sim runs
headless with bots. It is not yet tuned or measured on the actual low-end
target GPU — see [Performance](#performance) for what is and isn't known.

## Quick start

You need Rust 1.97.1 or newer (stable works; we build with 1.100) and a
Vulkan driver. On Linux, Mesa's RADV/ANV drivers are fine. `WGPU_BACKEND=gl`
forces the OpenGL fallback if Vulkan isn't available.

```sh
cargo test                       # 152 tests across the workspace
cargo run -p server -- --bots 4 --seconds 10   # headless sim, no window
```

To play, run the server in one terminal and the client in another:

```sh
cargo run -p server              # UDP 0.0.0.0:7777
cargo run -p client              # windowed, connects to 127.0.0.1:7777
```

Click the window to capture the mouse. The client spawns you at the same
plateau the server assigns spawn #0, so in the normal case there is nothing
to reconcile at join.

Headless bots are the fastest way to sanity-check the sim. They run the
real server code with 75 ms of simulated latency each way, fire at each
other through the lag-compensation path, try grapples, and print a
positions hash. Two runs with the same seed print the same hash.

### Controls

| Input | Action |
|---|---|
| `W A S D` + mouse | move, look |
| `Space` | jump (while sliding: slide-jump) |
| `Shift` | sprint |
| `C` | slide |
| Right mouse or `F` | grapple (hold) |
| Left mouse | fire |
| `R` | reload (key is bound; reload timing is cosmetic client-side so far) |
| `F1` | netcode debug overlay |
| `F2` / `F3` / `F4` | quality preset / anti-aliasing mode / sharpening |
| `F5` / `F6` | wireframe / fog |
| `F7` | mute toggle |
| `F8` | audio debug gizmos |
| `H` | help overlay |

Keys live in a `KeyBindings` resource in `crates/client/src/game.rs`, so
rebinding means editing one struct's `Default` impl. Gamepad input is
polled for movement/sticks/buttons where a pad is present.

### Test matrices and knobs

```sh
AA_TEST=1 cargo run -p client                     # AA test geometry (poles, fences, stairs)
SERVER_FAKE_LAG_MS=150 SERVER_FAKE_JITTER_MS=20 SERVER_FAKE_LOSS_PCT=5 cargo run -p server
BR_SERVER=127.0.0.1:7777 BR_NAME=alice cargo run -p client
BOT_SEED=42 cargo run -p server -- --bots 8 --seconds 20
```

The fake-lag variables wrap the server's UDP send/receive queues, so you
can reproduce the milestone-2/3 acceptance conditions (150 ms ping, jitter,
loss) from a terminal without a proxy in between.

## What works, what doesn't

Working, in the current build:

- One shared voxel test map (64 m, fixed seed) used by the server
  simulation, the renderer, and client prediction. Same grid everywhere,
  which is what makes rollback boring instead of exciting.
- Deterministic 60 Hz movement in a pure function (`shared::step`) shared
  by client and server: sprint/slide/slide-jump (measured 1.22x sprint
  distance over 10 s in the unit benchmark), mantle, step-up, swept
  capsule-vs-voxel collision.
- Grapple with server validation: range, line of sight, cooldown, cancel
  rules. A spoofed grapple at the sky gets rejected and the client rolls
  back without a rubber-band.
- Server-authoritative UDP netcode: input batches every 2 ticks carrying
  the last 3 unacked inputs, acks at 30 Hz, snapshots at 20 Hz with
  distance-based interest, reconciliation (ignore < 3 cm, replay with a
  decaying visual offset up to 1.1 m, snap beyond that), remote players
  interpolated 100 ms in the past.
- Hitscan combat with lag compensation: fire requests rewind up to 250 ms
  against a 1 s hitbox history, origin validated against the shooter's
  server position, shield-then-health damage from the weapons table.
- Match loop basics server-side: spawn spread, zone shrink and damage,
  death, winner declaration.
- Economy primitives: token balances behind a `Store` trait, daily
  6-slot shop rotation by server day, purchase validation, and a SQLite
  implementation (`SqliteStore`) with an append-only transaction audit.
  The live server still uses an in-memory wallet stub; wiring the SQLite
  store into `ServerSim` is a small, listed next step.
- Rendering: greedy meshing per 32³ chunk with baked per-vertex ambient
  occlusion, one shared material, distance culling. Quality presets
  (Low/Medium/High) pick render scale, shadow size/distance, view
  distance, texture cap and voice limits; integrated GPUs start on Low.
  Anti-aliasing offers SMAA, TAA, FXAA and contrast-adaptive sharpening,
  switchable live with F3/F4. Only one temporal mode runs at a time.
- Audio (manager only): full SFX taxonomy from the design doc, spatial
  attenuation ranges, voxel-DDA occlusion with smoothed low-pass and gain
  drop, voice caps with priority stealing, bus volumes and ducking,
  backed by `bevy_seedling` 0.9 (which supports Bevy 0.20). No sounds
  play yet because no audio assets exist — see Assets below.
- Tools: `.vox` (MagicaVoxel) importer, deterministic replay digest,
  jitter/loss queue, asset fetch + credits scripts.

Not there yet, honestly:

- No downloaded art or audio. Characters, weapons and sounds are
  placeholders (`PLACEHOLDER_*` in `assets/MISSING.md`).
- No FSR upscaler or CMAA2. Built-in SMAA/TAA are wired; FSR compute and
  frame generation are future work. The frame-generation feasibility
  report (`docs/FRAME_GEN_FEASIBILITY.md`) recommends against it for v1.
- The big 400 m map doesn't exist. The 64 m test map is the whole world
  right now, and the zone start radius is overridden to 40 m in the
  server to suit it.
- Viewmodel weapon shares the world FOV (no separate pass yet), there is
  no lobby/menus flow yet, and per-weapon reload/ammo is only partly
  simulated.

## How it's put together

```
crates/shared   pure simulation. No rendering, no sockets.
  movement.rs     step(): the one function client and server both run
  voxel.rs/world.rs  the grid is the collision world; DDA raycast,
                     swept AABB, ground probes, build_test_map()
  netcode.rs      input queues, reconciliation, interpolation buffer,
                  clock sync, lag-comp history, interest management
  protocol.rs     versioned postcard packets, quantized snapshots,
                  everything under 1200 bytes
  data.rs         weapons/skins tables, daily shop, Store trait
  combat.rs/zone.rs  damage falloff, shield/health, zone shrink curve
crates/server   headless authoritative server (Bevy MinimalPlugins)
  sim.rs          ServerSim: players, queues, firing, zone, bots harness
  store.rs        SqliteStore (rusqlite, bundled)
crates/client   prediction, camera, rendering, HUD, audio
  render.rs       greedy meshing + baked AO, presets, AA modes
  game.rs         FPS input, prediction/reconciliation, remote players,
                  grapple rope, tracers, viewmodel
  hud.rs          health/shield/ammo, F1 netcode overlay, help
  audio.rs        spatial audio manager, voice pool, occlusion
crates/tools    fake lag, .vox import, replay digest
data/           config.ron, weapons.ron, skins.ron — all tuning here
assets/         MANIFEST.csv, MISSING.md, generated CREDITS.md
docs/           decisions, contracts, perf notes, AA test plan
tools/          fetch_assets.py, gen_credits.py, convert_sfx.sh
```

Three rules shape the code:

1. The server never accepts a position. Clients send inputs; the server
   runs the same `step()` and tells clients what happened. Every network
   message is sanitized, range-checked and rate-limited on arrival.
2. Tunables live in `data/config.ron` (mirrored by `Config::default()`),
   weapons in `data/weapons.ron`, skins in `data/skins.ron`. Adding a
   skin is one RON row — rarity, price, palette index — no code change.
   Skins are palette swaps over shared voxel parts with one shared
   material, per the design's draw-call budget.
3. Assets are downloaded, never made. Code can convert, split and
   re-palette them; nobody draws or synthesizes replacement art. Missing
   pieces are named `PLACEHOLDER_*` and tracked in `assets/MISSING.md`
   with search queries.

The design document is [`plan.md`](plan.md). It is long, and it is the
source of truth for milestone acceptance tests. Where the code deviates
(and it does, knowingly, in a few places), `docs/DECISIONS.md` says so and
why.

## Match flow (current implementation)

Spawn on the plateau → move/shoot with prediction → server validates
grapples and shots (rewound up to 250 ms) → zone shrinks every 90 s and
hurts more each stage → last player alive gets the win event. Shop
purchases are server-validated against the daily rotation; token names,
prices and rarities come from the data files. There is no real-money
purchase path, by design.

## Performance

Budgets from the design: 720p60 on integrated Vulkan 1.1 hardware, under
1500 draw calls, under 15 KB/s down and 3 KB/s up per player, simulation
fixed at 60 Hz in `FixedUpdate`. These are targets, not measurements on
target hardware — nobody here has a UHD 620 on the bench.

What we can say from the dev machine (Ryzen 7 7840HS, Radeon 780M, RADV):
the test map meshes to about 26k triangles across 64 chunks at startup,
so chunk draw calls are nowhere near the budget on this map. That says
little about the eventual 400 m map.

To approximate a low-end machine:

```sh
taskset -c 0,1 cargo run --release -p client   # pin to 2 cores
```

plus a 720p window. The F1 overlay shows frame time, ping, pending
inputs, last reconciliation error and bandwidth. `docs/PERF.md` has the
procedure and an empty results table waiting for real hardware numbers.
If you measure, please fill the table in rather than quoting the budgets
here as results.

Release profile notes: thin LTO, `codegen-units = 1`, stripped,
`panic = "abort"`. Dev builds use `opt-level = 1` with dependencies at
`opt-level = 3`, and Bevy is pulled with `default-features = false` plus
only the features each binary needs, which keeps shader/pipeline count
down. Shipped builds should target `x86-64-v2`, never `target-cpu=native`.

## Assets

Everything artistic is fetched, not created (see the policy in
`plan.md`). `assets/MANIFEST.csv` is the ledger: source URL, author,
license, attribution flag, whether we modified it. `tools/gen_credits.py`
turns it into `assets/CREDITS.md` for the eventual on-screen credits.

`tools/fetch_assets.py` downloads only rows already in the manifest,
verifies SHA-256 when a hash column is present, and refuses to overwrite
a file whose hash changed. It contains no URLs of its own.

`tools/convert_sfx.sh` is the audio prep pipeline (48 kHz, mono for
positional sources, loudness normalization, click-free fades) once real
SFX land.

Preferred licenses, in order: CC0/public domain, then attribution-only
licenses that allow commercial use. NC/ND/GPL-art and unclear licenses
are rejected. `assets/MISSING.md` lists every needed model and sound
with candidate search queries.

## Editing the data

- `data/config.ron` — movement, grapple, netcode rates, zone, health.
  The file must stay a complete Config map; `cargo test -p shared` checks
  the round-trip.
- `data/weapons.ron` — damage, headshot multiplier, fire interval, mag,
  reload, range, pellets, automatic. The server loads this when present
  and falls back to defaults baked into `crates/server/src/sim.rs`.
- `data/skins.ron` — id, name, archetype, rarity, price in tokens, mesh
  placeholder, palette/atlas index, and `licensed`/`license_ref` fields
  reserved for future collaborations. Cosmetics only; nothing in this
  file may affect stats.

Token currency is called "VOX TOKEN" in config. It is a placeholder name
from the design doc's open bracket, changeable in one place.

## Development

The workspace was built in parallel branches (one per subsystem), each
landing as a pull request. Contracts between crates — frozen signatures
in `shared`, file ownership per branch — are written down in
`docs/CONTRACTS.md`. If you reshape a frozen signature, expect to update
every crate that calls it in the same change.

Useful checks before pushing:

```sh
cargo test
cargo fmt --check
```

Conventional Commits, please (`feat(server): ...`, `fix(shared): ...`).
Clippy should stay clean for the files you touch.

## License

Code: MIT or Apache-2.0, as declared in the workspace `Cargo.toml`.
Downloaded assets keep their own licenses, recorded row-by-row in
`assets/MANIFEST.csv` and rendered into `assets/CREDITS.md`.
