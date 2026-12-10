# Game Prompt v4: Voxel Art / Bevy / Vulkan / Low-End PC / AA + FSR / Server-Authoritative Netcode

**How to use:** paste everything below the line into your AI coding tool.
Fill or confirm the `[brackets]`. Build one milestone at a time. Paste exact compiler errors and logs back when something breaks.

---

## ROLE

Act as a senior Rust game engine engineer with deep Bevy, wgpu/Vulkan, real-time rendering (temporal AA, upscalers, voxel rendering, custom compute and WGSL/WESL shaders), spatial audio, and netcode experience.

Before writing any code:

1. State the exact Bevy version and every crate version you will use. Target **Bevy 0.20** (released Oct 2026) unless I say otherwise.
2. Ask me up to 5 clarifying questions if anything below is ambiguous.
3. Do not guess Bevy APIs from memory of older versions. Bevy changes APIs every release. If you are not sure an API exists in the pinned version, say so and check the examples of that release tag. Never invent function names.

Then build milestone by milestone. Do not start the next milestone until I confirm the current one works.

---

## GAME

- Genre: first-person [or third-person] arena / battle royale shooter. PC, Windows and Linux.
- Players: up to 20 per match. Match length 8–10 minutes.
- Win: last player alive. Zone shrinks every 90 seconds. Damage outside the zone increases each stage.
- Spawn: random spread points on the map. No drop ship in v1.
- Movement: Apex Legends style (slide, slide-jump momentum, mantle, air strafe), plus a grapple gun for everyone.
- Cosmetics: Fortnite style (premium token currency, rarity tiers, rotating item shop, skins). **Cosmetic only.**
- **No building.** The map has fixed cover and verticality instead.
- **Art style: voxel art.** See ART STYLE and RENDERING. Rendering quality is a primary goal, alongside low-end performance.
- Combat: hitscan weapons from floor loot, health 100 plus shield 50. Weapon stats live in a data table.

---

## PERFORMANCE TARGET (primary requirement)

The game must run well on **low-end computers**. Treat this as a hard design constraint, not a polish step.

| Item | Target |
|---|---|
| Minimum GPU | Integrated graphics, Intel UHD 620 / Vega 8 class, Vulkan 1.1 |
| Minimum CPU | 2 cores / 4 threads, around 2.5 GHz |
| RAM | 4 GB total system |
| Resolution | 720p on Low preset at **60 FPS** |
| Draw calls | Under 1500 per frame on Low |
| Frame time | Under 16 ms with headroom, no spikes above 33 ms during play |
| Bandwidth | Under 15 KB/s down, under 3 KB/s up, per player average |

### Backend

- Vulkan first, GL fallback for old GPUs:

```rust
RenderPlugin {
    render_creation: RenderCreation::Automatic(WgpuSettings {
        backends: Some(Backends::VULKAN | Backends::GL),
        power_preference: PowerPreference::HighPerformance,
        ..default()
    }),
    ..default()
}
```

(Verify the exact paths and field names in the pinned Bevy version.)

### Build settings

```toml
[profile.dev]
opt-level = 1
[profile.dev.package."*"]
opt-level = 3

[profile.release]
lto = "thin"
codegen-units = 1
panic = "abort"
strip = true
```

- `default-features = false` on bevy. Enable only the features used. Fewer features means fewer shaders and pipelines.
- Never ship with `-C target-cpu=native`. Use `x86-64-v2` for shipped builds.
- Dynamic linking for dev builds only.

### Quality presets (auto-picked at first launch, changeable in menu)

Detect the GPU with `RenderAdapterInfo`. Integrated or software adapter starts on Low. Discrete starts on Medium or High.

| Setting | Low | Medium | High |
|---|---|---|---|
| Render scale (when no FSR) | 0.70 | 0.85 | 1.0 |
| Anti-aliasing / upscaler | FSR Balanced/Performance or SMAA 1x (pick by measurement) | TAA or FSR Quality | TAA or FSR Native AA |
| Shadows | Off or 1 cascade, 1024 map, 40 m | 2 cascades, 1024 map, 80 m | 3 cascades, 2048 map, 150 m |
| Max texture size | 512 | 1024 | 2048 |
| Post FX (bloom, SSAO, etc.) | None | None | Bloom only |
| View distance | 150 m | 250 m | 400 m |
| Dynamic lights | 2 | 4 | 8 |
| VFX density | 50% | 75% | 100% |

Rules for all presets:

- Forward rendering only. No deferred. No SSAO. No volumetrics, atmosphere, Solari, or meshlets.
- GPU occlusion culling is off on Low. It needs compute and a depth prepass. Measure before enabling anywhere.
- Render scale and upscaling: see ANTI-ALIASING, UPSCALING, FRAME GENERATION. UI always draws at native resolution.

### Draw call and memory rules

- Share meshes and materials. Identical mesh+material pairs auto-instance.
- Skins use a **texture atlas or texture array**, not one material per skin.
- Merge static map meshes by region. Use `VisibilityRange` for LOD and distance fade.
- Textures: KTX2 compressed (BC7 or Basis Universal), always mipmapped.
- Characters: rigid voxel part meshes (no skeletal skinning), few parts, shared palette material.
- Stream or chunk the map. Cull aggressively.
- Reuse entities for bullets, tracers, and VFX (pooling). No per-frame allocations in hot systems.

### CPU rules

- Fixed 60 Hz simulation in `FixedUpdate`, decoupled from rendering.
- Thread pool size set from detected core count. On 2-core CPUs, disable pipelined rendering if profiling shows it hurts.
- Use change detection and query filters. Keep systems small and parallel-friendly.
- Cap FPS option. `PresentMode::AutoVsync` default.

### Shader / pipeline stutter

Pipelines compile on first use and cause hitches. On the loading screen, spawn every material, skin, weapon model, and VFX once off-screen for a few frames (warm-up). No new pipeline may first appear during a match.

### Measurement (required, not optional)

- On-screen overlay: FPS, frame time, draw calls if available, entity count.
- Tracy support behind a cargo feature. RenderDoc-friendly debug names on passes and buffers.
- Document how to simulate a low-end machine: `taskset` to 2 cores, capped CPU and GPU clocks, small window.
- Every milestone ends with a performance note: frame time before and after.

---

## ARCHITECTURE (strict)

### Workspace layout

```
/crates
  shared/    movement + grapple + data types + config (no rendering, no networking)
  server/    headless Bevy app (MinimalPlugins), authoritative simulation
  client/    rendering, input, prediction, UI, audio
  tools/     fake-lag harness, replay and test helpers
/assets
/data        skins.ron, weapons.ron, config.ron
```

### Rules

- **Server authoritative:** movement, damage, grapple validation, zone, currency, inventory, shop.
- Client handles input, camera, prediction, VFX, audio, UI only.
- **Custom kinematic character controller** collided against the voxel grid. No dynamic rigid body for players and no physics engine required. Capsule radius 0.4 m, height 1.8 m (swept against voxels).
- Movement and grapple live in the `shared` crate as one pure function:

```rust
pub fn step(
    state: &PlayerState,
    input: &PlayerInput,
    dt: f32,
    world: &impl WorldQuery,
) -> PlayerState
```

- `WorldQuery` is a trait (shape cast, ray cast) so tests can mock the world.
- No globals, no wall-clock time, no randomness, no reads outside `WorldQuery`. Client and server call the **exact same function**.
- All tunable numbers live in one `Config` (loaded from `data/config.ron`). No magic numbers in code.
- Never trust network input. Validate type, range, rate on every message.
- Message types are versioned structs with a protocol version check at connect.

---

## MOVEMENT (starting values, all in Config)

- Walk 4.5 m/s, sprint 7.0 m/s, jump height about 1.2 m, gravity 20 m/s².
- Slide: starts while sprinting, up to 1.0 s, initial boost +10%, friction on flat ground, speeds up on downhill (slope above 5°).
- Slide-jump: keeps 100% horizontal speed, total speed capped at 1.25× sprint.
- Air control: 30%, no speed loss when turning in air (air strafe).
- Mantle: ledges up to 2.0 m, 0.3 s.
- Input: keyboard + mouse and gamepad. Rebindable keys.
- Edge cases to handle: slopes, stairs (step-up), ceiling hit while sliding, low ceiling, sliding off a ledge, capsule penetration recovery.

---

## GRAPPLE GUN

- Every player has one. Not droppable, not lootable.
- Pull-to-point. Range 25 m, cooldown 6 s, max pull time 1.5 s, pull speed 20 m/s.
- Ray from the camera center. Anchors: any static surface not tagged `NoGrapple`. Cannot attach to players.
- Cancel on: jump press, line of sight blocked, death, timeout, within 1.5 m of the anchor.
- Keep momentum on release.
- Grapple state (attached, anchor, pull timer, cooldown) is **part of the simulated `PlayerState`**, so it is predicted and replayed like movement.
- Server validates: range, line of sight, cooldown. Reject otherwise.
- Rope visual is client only.
- Edge cases: grapple + slide combo, anchor destroyed, rope blocked mid-pull, death while attached. For v1, treat the anchor as a fixed world point sampled at attach time (no moving anchors).

---

## NETCODE

Transport: UDP-based, with an unreliable channel for inputs and snapshots and a reliable channel for events. State which networking crate you choose (for example `bevy_replicon`, `lightyear`, or `renet`) and why. If the crate fights the custom prediction design, use a thin custom layer. Keep every packet **under 1200 bytes**, pack and quantize.

### Fixed timestep

- Simulation tick 60 Hz fixed (`FixedUpdate`). Rendering interpolates between ticks.

### Input and prediction (local player)

- Each tick: sample input into `{seq, move_vec, jump, slide, grapple_held, aim_dir}`. `seq` increments by 1.
- Client applies it immediately with `step()` (prediction). Stores `{seq, input, resulting_state}` in a pending buffer.
- Send inputs every 2 ticks (30 Hz), batched. Each packet carries the last 3 unacked inputs (loss redundancy).
- Reliable channel only for discrete events: grapple confirm/reject, death, respawn, hard resync, match events.

### Server

- Per-player input queue. Process strictly in `seq` order, one per tick, using the shared `step()`. Ignore duplicates and old `seq`.
- Queue empty on a tick: repeat the last input for up to 5 ticks, then stop movement.
- Rate limit: max 2 inputs per tick per player. Reject `seq` jumps over 60. Reject impossible state (speed above Config max × 1.25).
- Ack to owner at 30 Hz: `{last_processed_seq, pos, vel, move_state, grapple_state}`. Quantize position to 0.01 m.

### Reconciliation (local player)

- On ack: drop pending inputs with `seq <= last_processed_seq`. Compare server state to the stored predicted state at that `seq`.
- Error under 0.03 m: ignore.
- 0.03 m to 1.1 m: replay unacked inputs from server state. Apply the difference as a visual offset that decays to 0 over 100 ms (camera and model smoothing only; the simulation corrects instantly).
- Error over 1.1 m: snap to server state, replay unacked inputs.
- Pending buffer cap 120 inputs. If exceeded, request a hard resync.

### Remote players

- Server broadcasts snapshots at 20 Hz: `{server_time, per player: pos, vel, yaw, move_state, grappling}`. Delta or bitpacked. Use interest management (distance-based) so far players update less often.
- Client keeps a 1 s buffer and renders remote players **100 ms in the past**, interpolating between two snapshots.
- Buffer dry: extrapolate with velocity for max 150 ms, then freeze.
- Clock sync: ping-pong every 2 s, median of the last 5 samples.

### Shooting and lag compensation

- Client predicts muzzle flash, tracer, recoil, ammo, tentative hit marker.
- Fire request: `{seq, server_time_estimate, origin, dir, weapon_id}`.
- Server keeps 1 s of hitbox history, one sample per tick.
- On fire: rewind targets to `client_render_time` (estimate minus 100 ms interpolation delay), clamp rewind to **250 ms max**, raycast against rewound hitboxes plus current static map. Validate origin against the shooter's server position (tolerance 1 m).
- Server decides damage. Client confirms or retracts the hit marker. Fire rate enforced server side.

### Anti-cheat touchpoints

- Server never accepts a client position. Only inputs.
- Log and flag: speed violations, input flooding, impossible aim snaps, rewind requests at the clamp limit.

### Debug tools (required, toggle with a key)

- Overlay: ping, packet loss, pending input count, last reconciliation error (m), corrections per second, bandwidth.
- Gizmo ghost of the last server-acked position.
- Config-driven fake lag: added latency, jitter, packet loss %, both directions, wrapped around the transport layer.
- Headless test harness: server + N bot clients in one process with simulated latency.

---

## ART STYLE (VOXEL)

- Clean, readable, saturated voxel art. Strong silhouettes, high contrast between players and map, enemies readable at 50 m. Target look: a polished modern voxel game. Not noisy, not blurry.
- Sizes (confirm with me, then keep consistent): world voxel `[0.25 m]`, character voxel `[0.0625 to 0.1 m]`.
- Palette driven: one global world palette (max 256 colors), max 32 colors per character skin. Colors come from palette indices, not big textures.
- The map is **static** in v1: assembled by code from downloaded voxel kits or `.vox` scenes plus a fixed-seed layout script, stored in 32x32x32 chunks, meshed at load or offline. No runtime voxel editing.
- Characters and weapons come from **downloaded** voxel models. Preferred: models already split into rigid parts (head, torso, arms, legs, weapon) animated with transforms by code (procedural run, slide, jump, grapple), or pre-made voxel animation frames. No skeletal skinning unless profiling shows it fits the budget. If a downloaded character is one mesh, split it by code along coordinate regions (no new art).
- **The voxel grid is the collision world.** `WorldQuery` is implemented on the voxel grid (swept AABB vs grid, DDA raycast). Deterministic, cheap, no physics engine needed. Grapple, line of sight, and hitscan all use the same DDA code.

---

## RENDERING (voxel, low-end friendly)

Goal: very good looking at low cost. Quality comes from clean meshing, baked lighting, and good AA, not from expensive effects.

- Meshing: greedy meshing per chunk, hidden-face culling, built on background threads, with the correct quad-diagonal flip for AO (avoids anisotropy artifacts). Mesh at load or bake offline.
- Packed vertices: 8 bytes or less per vertex (position, face index, AO level, palette index). Unpack in the shader. One shared material for all terrain.
- Baked lighting: per-vertex ambient occlusion and baked sun/sky light for static terrain. Static map shadows are baked. Only dynamic objects (players, projectiles) cast real-time shadows, from one small shadow map. Low preset: blob or very cheap shadows.
- One directional sun, hemisphere ambient, gradient sky, distance fog. No volumetrics, no ray-traced or voxel-cone GI.
- Culling: frustum plus distance per chunk. Optional CPU chunk-visibility flood fill (cave culling). GPU occlusion culling is optional, High preset only, and must be measured.
- Chunk LOD: distant chunks re-meshed from downsampled voxels (2x, 4x) with skirts or cross-fade so there are no cracks. No visible popping at normal play speed.
- Color: HDR internal, filmic tonemapper (state which and why), one cheap color grade, mild bloom on High only. No SSAO (baked AO replaces it).
- First-person weapon viewmodel renders in its own pass with its own FOV and depth, so it does not break temporal AA.
- Particles: pooled, billboards or tiny voxel cubes, capped per preset.
- Debug views: wireframe, chunk bounds, AO only, lighting only, overdraw.

---

## ANTI-ALIASING, UPSCALING, FRAME GENERATION

Goal: **no visible artifacts.** No ghosting, no shimmer, no crawling edges, no halos, no jitter in static scenes. Voxel art has hard axis-aligned edges and thin high-contrast details that expose every AA flaw. Every mode must pass the artifact tests below before it ships. Quality over feature count.

### Modes (menu option plus per-preset default)

| Mode | Kind | Notes |
|---|---|---|
| Off | none | |
| FXAA | post, LDR | Fallback only. Blurs voxel edges. |
| SMAA 1x | post, LDR | Use Bevy's built-in if it passes the tests. |
| CMAA2 | post, compute | Intel's algorithm. As far as I know it is not built into Bevy, so this is a custom compute port. Compare against SMAA on the same test scenes. Keep only if it wins on quality per ms. |
| TAA | temporal | Bevy's built-in TAA is a starting point. Needs motion vectors and jitter. Fix known weaknesses (ghosting, disocclusion, thin features) or replace the resolve. |
| FSR upscaling | temporal upscaler | FSR 2/3.1-class algorithm (open source), ported to wgpu compute so it runs on any GPU and OS. Modes: Native AA 1.0x, Quality 1.5x, Balanced 1.7x, Performance 2.0x, Ultra Performance 3.0x. Includes its own sharpening (RCAS). |
| FSR 4 (ML) | optional backend | AMD ML upscaler. AMD documents it as needing its signed FidelityFX SDK DLLs and RX 6000/7000/9000 class GPUs (verify current requirements). Stretch goal behind a capability check, with automatic fallback to the compute FSR above. |

Rules:

- Only **one temporal mode** active at a time. TAA or FSR, never both.
- No MSAA. Bandwidth cost on integrated GPUs and a poor fit with temporal modes.
- Low preset default: pick whichever of "FSR Balanced/Performance" or "SMAA 1x" measures best on the target iGPU, since temporal upscaling has its own GPU cost. Decide from measurements and report the numbers.

### Frame order

1. Apply sub-pixel jitter to the projection (Halton 2,3, 8 to 16 phases, scaled for render vs display resolution). Apply the matching texture/LOD bias.
2. Render opaque geometry at render resolution. Output depth and **per-pixel motion vectors** for everything that moves: rigid voxel parts (store previous-frame transforms), projectiles, particles. Static terrain uses camera motion only.
3. Temporal resolve or FSR upscale on **linear HDR**, before bloom and tonemapping.
4. Bloom, tonemap, color grade.
5. Sharpen once (CAS or RCAS). Never twice.
6. If a non-temporal mode (SMAA, CMAA2, FXAA) is selected, run it on LDR output **after** tonemapping.
7. Draw UI at display resolution, un-jittered, after everything. UI never goes through AA or upscaling.

### Artifact requirements (all temporal modes)

- Reset history on: camera cut, respawn, teleport, resolution or render-scale change, mode change, window resize.
- Disocclusion handling and neighborhood clamping (variance clipping) so fast strafing, grapple whip-pans, and slides leave **no ghost trails**.
- Reactive/transparency mask for particles, tracers, muzzle flash, glass.
- Viewmodel weapon handled separately (own depth and velocity, or excluded from reprojection).
- Thin features (1-voxel poles, fences, wires) must not shimmer or break up at distance.
- Static scene must be pixel stable: no crawl, no boiling, no flicker on the first frame after a reset.
- No sharpening halos or ringing around bright voxel edges.
- Exposure and tonemap changes must not cause temporal pumping.

### Test scenes and acceptance tests (required)

Build a dedicated AA test map and a capture tool containing:

- Thin poles and fences at 5, 20, 80 m
- Stair-step diagonal edges
- High-contrast rooftop edges against sky
- Fast strafe, fast 180 degree turn, grapple whip-pan
- Particle burst and tracers over dark and bright backgrounds
- First-person weapon sweep
- Respawn/teleport cut

Debug views: motion vectors, jitter pattern, history validity / disocclusion mask, reactive mask, A/B split-screen against AA Off, screenshot dump for diffing.

Pass criteria (measured on the target low-end GPU):

- No ghost trail longer than 3 frames after a fast pan.
- No flicker in a static scene over 10 s.
- Edge quality equal to or better than SMAA 1x on the stair-step scene.
- GPU ms per mode logged at Low and Medium. Report a table.

### Frame generation (optional, experimental, feasibility first)

- **Off by default. Never auto-enabled. Not part of the Low preset.** It needs a decent base frame rate (aim for 60+ FPS), adds about one frame of latency, and generated frames are not real simulation. For a competitive shooter on weak hardware it is usually the wrong tool. Never present it as a fix for low FPS.
- Technical blocker to investigate first: FSR frame generation controls presentation and pacing. In Bevy, wgpu owns the swapchain and presents once per update. The `bevy_metalfx` crate hit exactly this problem with frame interpolation and needed its own presentation layer. Expect something similar here.
- **Do not implement before a feasibility spike.** Deliver a short report: options (FidelityFX frame-interpolation swapchain through wgpu-hal Vulkan handles, a custom presentation layer, or skip FG and ship upscaling only), licensing and redistribution limits (FSR SDK 2.x ships signed prebuilt DLLs), supported hardware, latency impact, and a go/no-go recommendation.
- If go: HUD composited after interpolation, vendor low-latency API where available, frame pacing graph in the debug overlay, simulation and netcode ticks completely unaffected by generated frames, toggle gated by a capability check and hidden when unsupported.

### Settings UI

AA mode, upscaler quality, render scale slider (when no upscaler), sharpness slider, FG toggle (only if supported). Settings apply live, with a "revert in 10 s" confirmation.

---

## AUDIO (spatial audio and sound effects)

Goal: audio that lets players locate enemies, grapple use, and gunfire by ear, inside a small CPU budget. All sound content is **downloaded, never made** (see ASSETS). Audio code (mixing, routing, attenuation, occlusion) is written normally.

### Engine

- Pick one audio backend that works with the pinned Bevy version and justify it. Candidate: `bevy_seedling` (Firewheel based: spatial audio nodes, buses, effects, optional HRTF data). It replaces `bevy_audio`, so `bevy_audio` must be disabled. Its releases track Bevy versions, so check its compatibility table against the pinned Bevy version before choosing. Alternatives: `bevy_kira_audio`, or Bevy's built-in spatial audio. If none supports the pinned version, say so and propose a fix.
- Audio runs on its own thread. Game code only sends events. No blocking and no allocation in audio callbacks.
- Format rules: 48 kHz. Short SFX decoded in memory. Long ambience and music streamed from disk (Ogg Vorbis). Audio RAM budget under 100 MB on Low.

### Spatial audio

- 3D positional sounds for everyone else's actions: footsteps, slide, land, grapple fire/attach/pull/release, weapon fire, reload, impacts, bullet whiz-by, pickups, deaths. The local player's own footsteps, weapon, and UI sounds are 2D and centered.
- Listener = camera position and orientation, with velocity.
- Distance attenuation: per-category curves in Config (example starting ranges: footsteps about 25 m, gunfire about 150 m, sniper about 250 m). Sources beyond range are not played at all.
- Occlusion: cheap voxel-grid DDA ray from source to listener. Blocked means low-pass filter plus volume drop. Max N checks per frame, about 10 Hz per active source, results cached. No clicks when occlusion changes (smooth the filter).
- Stereo and headphones: HRTF option (if the backend supports it), default on for headphones, plain pan for speakers. Without HRTF, add a subtle low-pass for sources behind the listener as a front/back cue.
- Reverb: 2 or 3 shared reverb buses (outdoor, small room, large hall), chosen from zone volumes in the map data or a cheap enclosure estimate with a few rays. No per-source reverb.
- Doppler: optional, off by default.
- Voice limits: 32 voices on Low, 64 on High. Voice stealing by priority, then distance, then age. Per-category caps (example: 4 footsteps, 6 gunshots audible at once).

### Network rules for audio

- Audio never affects simulation and the server never sends audio.
- Remote footsteps, slides, and landings are **derived locally from replicated movement state** (animation phase / ground contact), not sent as packets. They must line up with the interpolated remote player, not with snapshot arrival time.
- Remote gunfire and grapple sounds come from replicated events carrying position and weapon id. Rate-limited.
- Local player sounds play instantly (predicted). If the server rejects the action (example: grapple rejected), fade out the predicted sound within 150 ms.
- Fairness: sound events only exist inside the interest range the server already sends. Same audible range for all players. No audio wallhack.

### Sound effects list (source every item from downloads)

| Group | Events |
|---|---|
| Movement | footsteps per surface (stone, metal, dirt, grass, wood) walk and sprint, land soft/hard, jump, slide start/loop/end, mantle |
| Grapple | fire, rope travel, attach, pull loop, release, cooldown ready |
| Weapons | fire per weapon (close, and far or distant version), dry fire, reload start/end, equip, surface impacts, bullet whiz-by |
| Combat feedback | hit marker, headshot, shield damage, shield break, health damage, low health, kill confirm, death |
| Match | zone warning, zone shrink loop, countdown, victory/defeat stinger |
| Loot | pickup per rarity, drop |
| UI and shop | click, hover, token gain, purchase success/fail, shop rotate, skin unlock per rarity |
| Ambience | outdoor wind and distant ambience loops per map area |
| Music | menu loop, win/lose stingers. No music during matches by default, so players hear footsteps. Optional toggle. |

Variation rules (done in code): 3 to 6 variations for frequent sounds, random pitch plus or minus 5%, random volume plus or minus 1 dB, never the same variation twice in a row. If only one distance version of a sound exists, derive far versions in engine with distance low-pass and volume.

### Mix

- Buses: master, sfx (weapons, footsteps, movement, grapple), ui, ambience, music. Sliders for each in settings. Limiter on master.
- Ducking: loud events duck ambience and music briefly. A "competitive mix" preset lowers ambience and music and keeps footsteps and gunfire clear.
- Accessibility: optional directional indicators for damage and footsteps (visual), so sound is not the only source of information.

### Asset prep (build pipeline, by tool, not by hand)

Use `ffmpeg` or similar in the asset script: convert to 48 kHz, downmix positional sources to mono, trim silence, normalize loudness per group, add short fades to stop clicks, encode Ogg. Record "modified: yes" in the manifest for every converted file.

### Debug tools

Overlay: active voices (by category), dropped voices, audio thread CPU %, underrun count. Gizmos: source positions, attenuation radius, occlusion rays. Mute and solo per bus. A test room that plays every sound in the list.

### Acceptance tests (milestone 7C)

- With headphones, a tester gets left/right/behind correct in 9 of 10 trials for a footstep source at 10 m.
- Walking behind a voxel wall muffles a sound within 100 ms, with no clicks.
- 20 players sprinting and shooting: voices stay under the cap, audio thread stays under 3% of one core on the target CPU, zero underruns in 10 minutes.
- No pops at loop points or on voice stealing.
- A rejected grapple stops its predicted sound within 150 ms.

---

## ECONOMY, SHOP, SKINS

### Currency

- Premium currency named `[TOKEN NAME]`. Earned from match completion, kills, daily challenges.
- Real-money purchase is **out of scope for v1.** Design the inventory and grant code so a payment provider can be added later, server-granted only.
- Stored server side in `[SQLite]` behind a trait (so the store can be swapped). Transactions, retry, autosave, no client-side grants. The client can only request; the server validates and grants.

### Shop

- Rotating item shop, 6 slots, daily rotation, server clock.
- Cosmetic only. Zero stat effects.

### Skins

- Rarities: common, rare, epic, legendary.
- Data driven: `data/skins.ron` with `id, name, rarity, price, mesh/texture refs, atlas index`. Adding a skin means adding one row, no code change.
- **Crossover-style skins:** original designs built from archetypes (ninja, mecha pilot, magical girl, space marine, cyber samurai). No copyrighted characters, names, logos, or catchphrases. The data schema includes a `licensed: bool` and `license_ref` field so real licensed collabs can be added later.
- Skins are voxel models (rigid parts) plus a palette. Many skins are **palette swaps** of a base model. Performance rule: all skins share one palette-texture material. No per-skin material.

---

## ASSETS

**Policy: download, do not create.** Do not model, draw, paint, synthesize, record, or compose any 3D model, texture, image, icon, font, sound effect, or music yourself. Search the internet and download existing assets. Writing code is fine (shaders, procedural animation, level layout scripts, palette math, audio mixing). Creating art or audio content is not.

- **Allowed licenses, in order of preference:** CC0 / public domain first. Then licenses that allow commercial use with attribution only (CC-BY, Pixabay Content License, Sonniss GDC bundle license, itch.io asset licenses that allow commercial use). **Reject:** CC-BY-NC, CC-ND, GPL-only art, "personal use only", unclear or missing license, and anything ripped from commercial games, anime, films, or music.
- **Where to search** (verify each site's license terms yourself, do not trust memory): Kenney, Quaternius, OpenGameArt (filter CC0), itch.io free assets, Poly Pizza, Freesound (filter CC0), Sonniss GameAudioGDC bundles, Pixabay sound effects, Mixkit, ambientCG, Poly Haven. For voxel content, search for CC0 voxel packs and `.vox` (MagicaVoxel) or glTF voxel models on those sites.
- **Never fabricate URLs.** If you cannot browse or download in your environment, say so and output the exact search queries and the manifest template instead.
- **Manifest (required):** `assets/MANIFEST.csv` with columns `id, type, file, source_url, author, license, license_url, attribution_required, modified, used_in`. Generate `CREDITS.md` from it and show it on an in-game credits screen.
- **Reproducible fetch:** a `tools/fetch_assets` script downloading from pinned URLs and checking SHA-256 hashes. No hot-linking at runtime. Do not commit files with unclear licenses.
- **Allowed edits:** format conversion, resizing, loudness normalization, palette extraction, splitting a model into parts by coordinates, palette swaps. Only when the license allows modification. Record `modified: yes`.
- **If no suitable free asset exists:** do not make a substitute. Use a clearly named `PLACEHOLDER_*`, add it to `MISSING.md` with what is needed and 3 candidate search queries, and tell me.
- **License unclear?** Do not use it. Ask me.
- **Skins:** original-archetype characters (ninja, mecha pilot, magical girl, space marine) found as downloaded voxel models. No unlicensed anime or game characters.
- Before downloading a batch, list the chosen assets with their licenses and wait for my OK on anything that is not CC0.
- Asset pipeline: `.vox` import tool (voxel models to packed meshes at build time), palette extraction, KTX2 for the few real textures (UI, decals). Document the commands.

---

## OUT OF SCOPE (v1)

Building, vehicles, trading, clans, ranked, voice chat, moving platforms, being pushed by other players, real-money purchases, console and mobile ports, copyrighted characters, runtime voxel editing or destruction, ray-traced or voxel-cone GI, frame generation in the default path, dynamic music system, physically simulated audio propagation, creating any asset by hand or generating it with AI.

---

## MILESTONES (each has an acceptance test)

0. **Workspace + baseline.** Cargo workspace, three crates, pinned versions, Vulkan backend set, FPS/frame-time overlay, empty test map. *Test:* app runs on Vulkan and prints adapter and backend; overlay shows frame time.
0B. **Voxel world + renderer.** `.vox` import, greedy chunk meshing with AO, baked lighting, chunk culling and LOD, voxel-grid `WorldQuery`. *Test:* 400 m x 400 m map holds 60 FPS on Low on the target iGPU, under 1500 draw calls, no cracks between LOD levels, no light leaks.
1. **Shared `step()` controller on the voxel grid, local only.** *Test:* deterministic. Same input list run twice gives identical states. Slide-jump chain beats plain sprint by 20%+ over 30 m.
2. **Netcode layer.** Input buffer, server sim, ack, reconciliation, interpolation, debug overlay, fake lag tool. Movement only. *Test at 150 ms ping, 20 ms jitter, 5% loss:* under 1 correction above 0.03 m per 10 s of normal running.
3. **Grapple with prediction.** *Test:* spoofed out-of-range grapple is rejected and the client rolls back cleanly. No rubber-band over 1.1 m at 100 ms ping with valid grapples.
4. **Combat with lag compensation.** *Test:* at 150 ms ping, shots on a strafing target that visually lined up on the client register 90%+. A shot 400 ms late is clamped, not trusted.
5. **Match loop.** Lobby, spawn, zone, loot, win screen.
6. **Economy, shop, skins, persistence.**
7. **Performance pass.** Presets, render scale, pipeline warm-up, LOD, texture compression. *Test:* Low preset holds 60 FPS at 720p on the target low-end spec with 20 players, no spike above 33 ms, bandwidth within target.
7B. **AA, FSR, frame-gen feasibility.** SMAA, CMAA2 (evaluate), TAA, compute FSR upscaler, AA test map, capture and debug tools. *Test:* all pass criteria in the artifact section, plus a table of GPU ms per mode on the target iGPU. Then the frame-gen feasibility report with go/no-go. No frame-gen code before I approve.
7C. **Audio.** Backend choice with compatibility check, spatial sources, occlusion, reverb buses, voice limits, mix and buses, network audio rules, sound list sourced from downloads, debug tools. *Test:* all acceptance tests in the AUDIO section.
8. **Polish.** VFX, menus, settings, credits screen from the manifest, packaging for Windows and Linux.

---

## OUTPUT RULES

- Full working files. No `...` or "rest of code here".
- File path above every code block. State which crate it belongs to.
- Code must compile. Run `cargo clippy` mentally and fix obvious warnings. Include unit tests for `step()` and the reconciliation logic.
- After each milestone, give: how to run and test, performance note, known limits, next step.
- When something is a guess, label it **ASSUMPTION** and tell me how to verify.
- Never invent asset URLs, licenses, crate names, or API names. If you cannot verify, say so.
- If a requirement here conflicts with the performance target, tell me and propose options. Do not silently drop either.
