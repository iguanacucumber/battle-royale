# Decisions & assumptions (plan.md v4)

## Pinned versions (verified 2026-12-10 via crates.io / docs.rs)
- Bevy **0.20.1** (latest 0.20 patch; plan targets 0.20). Rust 1.97.1 MSRV, we use 1.100.
- `bevy_seedling` **0.9.0** — its compatibility table lists Bevy 0.20 → 0.9.
  Features enabled: `hrtf`, `effects`. Bevy's own `audio` feature stays OFF.
- `glam` **0.33** (same major Bevy 0.20 uses, so `glam::Vec3` == Bevy's).
- `serde` 1, `ron` 0.12, `postcard` 1 (alloc). `rusqlite` latest stable *at
  implementation time* — economy subagent must verify before pinning.
- Networking: **thin custom UDP layer** (std sockets + postcard packets),
  NOT lightyear/bevy_renet. Why: plan allows it when a crate fights custom
  prediction; our design (input batches every 2 ticks, manual ack/replay,
  100 ms interp buffer, lag-comp rewind) is hand-rolled anyway. Lightyear
  0.31 does support Bevy 0.20 (verified) and remains the fallback if the
  custom layer proves insufficient. ASSUMPTION: single unreliable UDP
  socket + reliable-event resend queue is enough for 20 players, <1200 B.

## Gameplay defaults (plan bracketed items)
- **ASSUMPTION: first-person** (plan says "[or third-person]"). Change:
  client camera only; sim is view-agnostic.
- **ASSUMPTION: token name "VOX TOKEN"** ([TOKEN NAME] in plan). One place:
  `Config::token_display_name` + `data/config.ron`.
- **ASSUMPTION: SQLite via rusqlite bundled**, behind a `Store` trait in
  server crate. Verify crate version resolves with rustc 1.100 before use.

## Deviations / honest limits (skeleton state)
- `movement::step` takes `cfg: &Config` in addition to the plan signature —
  tunables must live somewhere; passing Config keeps step pure.
- Voxel rendering v1 (client render subagent): greedy meshing + baked AO
  into vertex colours on ONE shared `StandardMaterial`, not a custom
  packed-vertex shader. Plan asks ≤8 B/vertex unpacked in shader; vertex
  colour path is the safer compile-first step. Revisit if profiling demands.
- FSR compute port, CMAA2 port, frame generation: **not in skeleton**.
  AA subagent delivers built-in SMAA/TAA/FXAA/CAS wiring + test map +
  frame-gen feasibility report (plan 7B: no FG code before approval).
- No downloaded assets yet (plan ASSETS: download, never create). Everything
  in-game that lacks a real asset is named `PLACEHOLDER_*` and listed in
  `assets/MISSING.md` with search queries. No fabricated URLs anywhere.
- Performance targets (60 FPS @720p Low on UHD 620 class) are **targets to
  measure**, not claims. Each PR reports frame time before/after where it
  can measure; the 400×400 m map test needs real target hardware.

## Milestones
Built in parallel branches/PRs per user instruction (overrides plan's
one-at-a-time gate). Milestone 0 = skeleton on `main`.
