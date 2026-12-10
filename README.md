# Battle Royale — voxel FPS (Bevy 0.20, Vulkan, low-end PC)

Server-authoritative 20-player voxel battle royale. First-person
(**ASSUMPTION**, see docs/DECISIONS.md), Apex-style movement + grapple gun,
no building, hitscan combat, shrinking zone, cosmetic-only shop/skins.

Plan: [`plan.md`](plan.md) · Decisions: [`docs/DECISIONS.md`](docs/DECISIONS.md)
· Parallel-PR contracts: [`docs/CONTRACTS.md`](docs/CONTRACTS.md)

## Workspace
```
crates/shared   pure sim: step() movement+grapple, voxel grid collision,
                protocol (postcard, <1200B), reconciliation, data tables
crates/server   headless authoritative server (MinimalPlugins, UDP)
crates/client   Bevy renderer/input/prediction/UI/audio
crates/tools    fake lag, bot harness, .vox import, asset fetch
data/           config.ron weapons.ron skins.ron
assets/         MANIFEST.csv (required), MISSING.md (placeholders)
```

## Run (skeleton, milestone 0)
```sh
cargo run -p client    # window, Vulkan|GL, FPS overlay, placeholder cube
cargo run -p server    # UDP 0.0.0.0:7777, tick log every second
cargo test             # shared sim tests (determinism, grapple reject, ...)
```

## Perf targets (plan, unverified until measured on target iGPU)
720p Low @60 FPS on Intel UHD 620 / Vega 8 class, <1500 draw calls,
<15 KB/s down + <3 KB/s up per player, fixed 60 Hz sim in `FixedUpdate`.

Low-end simulation: `taskset -c 0,1 cargo run -p client` + small window.

## Assets policy
Downloaded only, CC0-first (see plan ASSETS + assets/MANIFEST.csv).
Nothing is AI/hand-made. Missing art = `PLACEHOLDER_*` + MISSING.md entry.
