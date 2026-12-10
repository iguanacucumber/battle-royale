# Downloaded CC0 assets (2026-12-10)

Branch `feat/cc0-assets`. Scope: `assets/**`, `tools/convert_sfx.sh`
(bugfix, see Conversion), and this document. No Rust code changed.
Nothing below is wired in code yet: `crates/client/src/audio.rs` still
expects `audio/sfx/<slug>.ogg` files and `data/skins.ron` still points
at `PLACEHOLDER_*` mesh refs. This document is the handoff for wiring
(file names here are source stems, mostly not `audio.rs` slugs).

Totals: **308 committed files, 3,732,510 bytes (3.73 MB / 3.56 MiB)** —
132 model files (`modified: no`) + 176 sfx files (`modified: yes`).
Per-file hashes: `assets/SHA256SUMS.txt` (`sha256sum -c` from repo
root; it does not contain its own hash). The frozen
`assets/MANIFEST.csv` schema has no hash column, so hashes live in
that auxiliary file instead of breaking the schema.
`assets/CREDITS.md` regenerated via `python3 tools/gen_credits.py`
(308 rows; script needed no change).

## Fetch method (how to reproduce)

Kenney pack pages contain no static `.zip` href. The page's inline
script defines `initiateDownload()`, which requests a signed link:

```
GET https://kenney.nl/download-link/<hex("assets/"+slug)>
    Referer: https://kenney.nl/assets/<slug>
    (same session that just fetched the pack page)
-> {"url": "https://kenney.nl/download/<hex>/<signature>?expires=<epoch>"}
```

Failure observed: calling `download-link` cold (no prior pack-page
fetch in the session) returns `{"error":"forbidden"}` for all five
packs. Fetching the pack page first in the same session, then the
endpoint with the page as Referer, returned a signed URL for every
pack. Treat signed URLs as session-scoped; reproducible identifiers
are the page URLs + zip SHA-256s below. All five slugs returned
HTTP 200 (voxel-kit, blocky-characters, impact-sounds,
interface-sounds, music-jingles); no slug 404s, no search fallback
was needed. Zips were downloaded to `/tmp/opencode` only, never
committed raw.

## License evidence (verified on fetched pages, 2026-12-10)

Every pack page carries (profile meta tag, quoted verbatim):

> `Download this package (N assets) for free, CC0 licensed!`

…plus a metadata link rendered as `CC0 License` pointing to
`https://creativecommons.org/publicdomain/zero/1.0/`. Each zip also
contains its own `License.txt` (not committed; manifest records
license per file), e.g. Voxel Kit / Blocky Characters / Impact
Sounds / Interface Sounds:

> `License: (Creative Commons Zero, CC0)` /
> `http://creativecommons.org/publicdomain/zero/1.0/`

Music Jingles' file reads `License (Creative Commons Zero, CC0)`
(same URL). No file was committed from any pack without this
verification. Author recorded as `Kenney` in every manifest row;
`attribution_required=false` (CC0; the pack texts say crediting
Kenney is welcome but "not mandatory" / "not a requirement").

## Packs downloaded (zip inventory, hashed before extraction)

| Pack (page) | Zip SHA-256 | Zip bytes | Zip entries | Contents |
|---|---|---|---|---|
| https://kenney.nl/assets/voxel-kit | `7c50fd9ee2b9b6b2a692d62ba5bf5a0b58000ddf7c3ea6e4bbeebdb39d8107c3` | 855,735 | 252 | 48 blocks × (FBX, glTF, OBJ) + Unity package + Preview.png + License.txt |
| https://kenney.nl/assets/blocky-characters | `5e123859aa0c1598342b600c6db197024a1d63eb9ec531398b310725f589887e` | 2,148,510 | 158 | 18 characters (a–r) × (FBX, GLB, OBJ) + per-format Textures, Previews, Overview.html |
| https://kenney.nl/assets/impact-sounds | `029d734af1582474edf3a694d1b0cebc97c1c152f2f39fa34d4c2bafc5de77f8` | 800,850 | 134 | 130 `.ogg` (44.1 kHz) |
| https://kenney.nl/assets/interface-sounds | `f2193d072726d6758a5f7871b2dcc54dcce0d5c35c6f0a62f92549b327c81232` | 834,536 | 104 | 100 `.ogg` (44.1 kHz) |
| https://kenney.nl/assets/music-jingles | `b729ba57959bd58793d2c5cafa348aaf2655d354f3da35ec4729e03ec77197b8` | 1,239,525 | 95 | 85 jingles (5 families × 17, stereo 44.1 kHz) + Preview.ogg |

Note: the blocky-characters page meta says "20 assets" while the zip
actually contains 18 characters (a–r; its bundled Overview.html also
says 18 models / 486 animations = 18 × 27). Inventory above follows
the zip, not the meta count.

## Committed subset (curated, smallest useful format)

| Pack | Kept | Files | Bytes | Omitted |
|---|---|---|---|---|
| Voxel Kit | `assets/models/voxel-kit/` glTF only: `block`, `block 1`…`block 47`, each `.gltf` + `.bin` (original names, spaces preserved) | 96 | 206,434 | FBX, OBJ, Unity package, Preview.png, `.url` files |
| Blocky Characters | `assets/models/blocky-characters/` GLB only: `character-a`…`character-r`.glb + `Textures/texture-a`…`texture-r`.png | 36 | 2,346,571 | FBX, OBJ (incl. their duplicate Textures), Previews, Overview.html |
| Impact Sounds | `assets/sfx/` all 130, converted (see Conversion) | 130 | 817,184 | — (whole pack audio) |
| Interface Sounds | `assets/sfx/` 41 of 100, converted: click×5, tick×3, select×5, confirmation×4, error×4, back×4, open×2, close×2, drop×4, switch×2, toggle×2, bong×1, glass×1, pluck×2 | 41 | 232,669 | maximize/minimize/scroll/scratch/glitch/question groups, remaining variations |
| Music Jingles | `assets/sfx/` 5 longest-per-family jingles, converted stereo: `jingles_NES00`, `jingles_HIT15`, `jingles_PIZZI07`, `jingles_SAX07`, `jingles_STEEL07` | 5 | 129,652 | other 80 jingles, Preview.ogg |

Models are byte-identical extracts from the zips (`modified: no`);
file-name spaces in voxel-kit were preserved so the `.gltf` files'
internal `"uri": "block N.bin"` references stay valid untouched.

## Format notes for the integrator (Bevy 0.20.1)

Client currently enables bevy `3d` features
(`crates/client/Cargo.toml`); `bevy_gltf` is already in `Cargo.lock`
as part of that feature set, so `.gltf`/`.glb` loading needs no new
crate. Bevy has no built-in OBJ/FBX loader — that is why only
glTF/GLB were committed; adding OBJ/FBX would need an extra loader
crate plus its own verification, out of scope here.

- **Voxel Kit glTF** (`block*.gltf` + sibling `.bin`, external buffer
  referenced by bare file name — keep `.gltf` and `.bin` in the same
  folder). Inspected honestly: all 48 `.bin` files are byte-identical
  (one unique hash); the blocks differ only in the node
  `translation`. Geometry is a single cube (glTF POSITION accessor
  spans −1…1; the omitted OBJ spans 0…−10, so units/scale differ per
  format — normalise on load, do not assume metres). Material is
  colourless (`blocks-_defaultMat`, white, no texture/baseColor) in
  both glTF and OBJ — tint/colour must come from game palette code.
  Committing all 48 preserves the pack; the integrator can dedupe to
  one cube geometry and place/scale it in code (plan map meshing
  works from the voxel grid, not from these meshes directly).
- **Blocky Characters GLB** (binary glTF). **Not self-contained**:
  each GLB references its texture externally
  (`"uri": "Textures/texture-<x>.png"`), hence the committed
  `Textures/` subfolder — do not flatten it away. Rig nodes in
  `character-a.glb`: `root`, `torso`, `head`, `arm-left`,
  `arm-right`, `leg-left`, `leg-right` (6 meshes, unlit material).
  27 embedded animations per GLB, including `idle`, `walk`,
  `sprint`, `die`, `pick-up`, `holding-right/left/both`,
  `holding-*-shoot`, `attack-melee-*`, `attack-kick-*`,
  `interact-*`, `emote-yes/no`, `sit`, `drive`, wheelchair clips —
  suitable for rigid-part procedural animation or direct clip
  playback. There is **no weapon node/mesh** (weapon part remains a
  gap). Materials use extensions `KHR_materials_unlit` and
  `KHR_texture_transform`; confirm the pinned loader accepts them at
  wiring time. 18 GLBs share the rig template and differ by texture
  variant (a–r); they are a generic base, not the
  ninja/mecha/magical-girl/marine/samurai archetypes.

## Conversion (audio)

`tools/convert_sfx.sh` was broken under ffmpeg 8.1.3: its fade-out
used `afade=t=out:st=-0.01`, which ffmpeg now rejects
(`Value -0.010000 for parameter 'st' out of range`). Fixed in that
script (tools scope) using the reverse trick
`afade=t=in:st=0:d=0.01,areverse,afade=t=in:st=0:d=0.01,areverse`;
no other pipeline change. Pipeline per file: silence-trim head/tail,
single-pass `loudnorm=I=-16:TP=-1.5:LRA=11`, 10 ms fades, 48 kHz,
Ogg Vorbis q5. Impact + Interface files: mono (`-ac 1`, positional
sources; local/UI are 2D in code regardless). The 5 music jingles
were converted with the same chain but kept stereo (`-ac 2`, music
bus), because `convert_sfx.sh` is a mono-only skeleton and jingles
are not positional. Originals were 44.1 kHz Ogg Vorbis. All 176 sfx
rows: `modified: yes`.

Exact reproduction (from repo root, sources staged from the zips
under /tmp): `tools/convert_sfx.sh <staged-impact-dir> assets/sfx`,
`tools/convert_sfx.sh <staged-interface-selected-dir> assets/sfx`,
plus one ffmpeg call per jingle with `-ac 2` and the filter chain
above.

## Audio mapping (event → committed file)

Mapping is by source file name/pack semantics. "Candidate" means a
generic sound that could serve the event; it was not auditioned and
must be listened to before wiring. Sprint is derived in code
(rate/pitch) from the walk set — the packs contain no separate
sprint recordings. `audio.rs` slugs (e.g. `footstep_stone_walk`)
do **not** exist as files; wiring must rename or map.

| Event / need | File(s) in `assets/sfx/` | Status |
|---|---|---|
| Footstep grass (walk/sprint) | `footstep_grass_000`–`004.ogg` | Satisfied (pack-labelled; x5 variations) |
| Footstep wood (walk/sprint) | `footstep_wood_000`–`004.ogg` | Satisfied (pack-labelled; x5) |
| Footstep stone | — | **Missing.** `footstep_concrete_000`–`004.ogg` downloaded as nearest neighbour only; not relabelled stone |
| Footstep metal | — | **Missing** (no footstep_metal in pack; metal impacts are not footsteps) |
| Footstep dirt | — | **Missing** (no footstep_dirt in pack) |
| Footsteps carpet / snow | `footstep_carpet_000`–`004.ogg`, `footstep_snow_000`–`004.ogg` | Downloaded extra; not in plan `Surface` enum (carpet = interior candidate) |
| Surface impact metal | `impactMetal_light/medium/heavy_000`–`004.ogg` | Satisfied (pack-labelled; x5 per weight) |
| Surface impact wood | `impactWood_light/medium/heavy_000`–`004.ogg`, `impactPlank_medium_000`–`004.ogg` | Satisfied (pack-labelled) |
| Surface impact stone | — | **Missing** (no stone-named impact; `impactMining_*` not claimed as stone) |
| Surface impact dirt / grass | candidate `impactSoft_medium/heavy_000`–`004.ogg` | Generic soft impacts only; audition pending, rows kept in MISSING.md |
| Land soft / land hard | candidate `impactSoft_medium_*` / `impactSoft_heavy_*` | Generic candidates only; not dedicated landing sounds |
| Other impacts (general hit palette) | `impactBell_heavy_*`, `impactGeneric_light_*`, `impactGlass_light/medium/heavy_*`, `impactMining_*`, `impactPlate_light/medium/heavy_*`, `impactPunch_medium/heavy_*`, `impactTin_medium_*` (x5 each) | Downloaded; use for hits/trigger impacts after audition. Not mapped to grapple or weapon fire |
| Weapon fire (close/far, all weapons), dry fire, reload, equip, whiz-by | — | **Missing.** No gunshot-like file in any of the three audio packs; directional gunshots remain a gap |
| Grapple fire/attach/pull/release/cooldown | — | **Missing** (no dedicated grapple sounds in packs) |
| Jump, slide start/loop/end, mantle | — | **Missing** |
| UI click | `click_001`–`005.ogg` | Satisfied (x5) |
| UI hover | candidate `tick_001`, `tick_002`, `tick_004.ogg` (no `tick_003` exists in pack) | Tick sounds; audition pending |
| Hit marker | candidate same `tick_*` files | Generic candidate only |
| Purchase success | candidate `confirmation_001`–`004.ogg` | Generic candidate |
| Purchase fail | candidate `error_001`–`004.ogg` | Generic candidate |
| Token gain | candidate `bong_001.ogg`, `pluck_001`–`002.ogg` | Generic candidates |
| Shop rotate/refresh | candidate `switch_001`–`002.ogg` | Generic candidate |
| Loot drop | `drop_001`–`004.ogg` | Pack-labelled drop sounds (audition for loot semantics) |
| Shield break | candidate `glass_001.ogg` (interface pack) | Weak generic candidate; dedicated shield sounds missing |
| Headshot, shield damage, health damage, low health, kill confirm (dedicated), death, zone warning/shrink, countdown, pickups per rarity, skin unlock per rarity | — | **Missing** as dedicated sounds (confirmation/pluck are generic candidates at most) |
| Victory / defeat stinger | candidates `jingles_NES00.ogg` (1.76 s), `jingles_SAX07.ogg` (1.74 s), `jingles_STEEL07.ogg` (1.55 s), `jingles_PIZZI07.ogg` (1.32 s), `jingles_HIT15.ogg` (1.16 s) | Numbered jingles have no win/lose semantics in source; choose by ear. Longest per family selected so one candidate per timbre was kept |
| Menu music loop (and match music) | — | **Missing** (jingles are <2 s one-shots, not loops) |
| Ambience loops (outdoor/room/hall) | — | **Missing** (no ambience in any pack) |

`assets/MISSING.md` was updated accordingly: satisfied rows removed
(voxel-kit map kit, grass/wood footsteps, metal/wood impacts, UI
click); all rows above marked Missing/Candidate kept with their
original search queries.

## Manifest rows

308 rows appended to the previously header-only `assets/MANIFEST.csv`:
`voxel_kit_*` (96, model), `blocky_character_*_glb` (18, model),
`blocky_texture_*_png` (18, model), `sfx_*` (176). IDs are stable
slugs derived from file names; every row's `source_url` is its pack
page; `license=CC0`, `license_url=https://creativecommons.org/publicdomain/zero/1.0/`,
`author=Kenney`, `attribution_required=false`.

## Round 2 (2026-12-10): RPG Audio + Tabasco gunshots

- Kenney RPG Audio (https://kenney.nl/assets/rpg-audio, CC0 verified on page
  and in-zip License.txt): zip sha256
  `6dbeaf8544da958d8f2adcb4a4a4b76c1ade34a05f8ab9edccd327da7375f38b`,
  29 files converted (footsteps, cloth, knife slices/draws, metal
  click/latch, coins, belt handles) → `assets/sfx/rpg_*.ogg`, used as
  grapple/reload/equip/dirt-footstep candidates in audio.rs (audition
  pending; source files are unlabelled by surface/event).
- Tabasco Gunshot Sounds (https://opengameart.org/content/gunshot-sounds):
  page metadata said CC0 but the in-zip `creativecommons.txt` says
  CC-BY 3.0 — committed under the stricter CC-BY terms (author Vincent
  Sevedge, attribution required). Zip sha256
  `5b3960083a94e18ee47bc84376615a476debc884b18f25b93ea4b6ab3f278e4f`;
  multi-shot recordings split by onset detection into 16 single shots
  (SKS→rifle, Mosin→sniper, CZ-52→sidearm, shotgun), loudnorm mono ogg.

## Round 3 (2026-12-10): ambience, whiz-by, surface footsteps, viewmodels, archetypes

Scope unchanged (`assets/**`, this doc, `assets/MISSING.md`, README
count line). No Rust code changed; nothing below is wired in code yet.
Totals after round 3: **395 committed manifest files, 8,575,570 bytes**
(42 added: 33 sfx `modified: yes` + 9 model `modified: no`). All
licenses below were verified by fetching the source page myself; where
a zip carries its own license file the stricter of page vs in-zip terms
was committed (Tabasco precedent). Every new sound still needs
auditioning by ear before wiring — descriptions/envelopes were
inspected programmatically, not listened to.

### Footsteps: genuine stone/metal sets, dirt remains a candidate gap

- **Stone (CC0)** — OpenGameArt `fantozzis-footsteps-grasssand-stone`
  (author Fantozzi; page license CC0), zip
  `Fantozzi-footsteps.7z` sha256
  `415d360e0911c1c1c5355ee94023b772e6f4044f59b9b580610e7dbffd1840fd`
  (476,363 B; no in-zip license file). Committed the 6 FLAC stone
  takes (L1/R1/L2/R2/L3/R3 interleaved) as
  `footstep_stone_000`–`005.ogg`; the 6 sand takes as
  `footstep_sand_000`–`005.ogg` (honestly labelled sand — a dirt
  *alternate* candidate, not relabelled dirt). Sprint derives from
  the walk set in code, as with grass/wood.
- **Metal (CC0)** — OpenGameArt `metal-footsteps-on-concrete`
  (author Thimras; page CC0), zip `metal_steps_48k24b.7z` sha256
  `3df6f81f669dd2f5bf83b8dab46cd0942bd86e7d33cc4409f1ba8470a9df488d`
  (672,381 B, 25 stereo WAVs, no in-zip license file). Committed 6
  spread takes (`metal_steps_01/06/11/16/21/25`) as
  `footstep_metal_000`–`005.ogg`. These are metal-on-concrete steps;
  audition pending.
- **Dirt candidate (CC-BY 3.0 by stricter terms)** — OpenGameArt
  `footsteps-on-different-surfaces` (page author congusbongus, page
  CC-BY 3.0), zip `footsteps_0.zip` sha256
  `542564e7f6b3a0b89a0d08542438e030e77a46303855fe5bf1644a48185861e9`
  (414,824 B). The gravel folder's in-zip `license.txt` says CC0
  (derived from Ali_6868's Freesound gravel pack), which is *less*
  strict than the page's CC-BY 3.0, so gravel was committed under
  CC-BY 3.0 (attribution required, author Ali_6868 via congusbongus):
  5 takes (`gravel/0,2,4,6,8.ogg`) as `footstep_gravel_000`–`004.ogg`.
  The pack has no dirt folder (wood/boots/water/dog/metal/grass/
  tile/gravel/bones/mech); gravel is the nearest loose-ground set and
  stays labelled gravel. Its metal/tile folders were not committed
  (CC-BY there too, and metal/tile needs are now covered by CC0 sets).

### Bullet whiz-by (near miss) — Freesound, per-sound pages verified

Individual sound pages were fetched and their license text read
(Freesound CC0 = "copy, modify, distribute … even for commercial
purposes, without asking permission"; CC-BY pages state attribution
terms). Sources are Freesound **HQ preview MP3s** (the original WAV
needs a Freesound account/API token; previews are the same licensed
recording). Previews were envelope-checked (rise/fall pass-by shapes)
but not listened to. Committed, converted mono per the standard
pipeline:

| File | Source sound | Author | License | Preview sha256 |
|---|---|---|---|---|
| `bullet_whizby_real_000.ogg` (0.08 s) | https://freesound.org/people/qubodup/sounds/855248/ "Real Bullet Flyby Sound" | qubodup | CC0 | `46a7506c5b5c5429ea81235146957584924cc00641cbad206ffa5890d057d8b5` |
| `bullet_whizby_subsonic_000.ogg` (0.53 s after trim) | https://freesound.org/people/modusmogulus/sounds/789222/ "Fly-by whiz SFX (subsonic)" | modusmogulus | CC0 | `3d63db596f172f7df101484c951c556fd249d7db224b3a27b5ba87a9f2170849` |
| `bullet_whizby_kmoon_002/003/004.ogg` (0.15–0.21 s) | https://freesound.org/people/kMoon/sounds/90782/ , /90783/ , /90784/ "Bullet_Flyby_2/3/4.wav" | kMoon | CC-BY 3.0 | `23330b5ee566fdb245939be6b3e4c7d5bf2538e961db1af88fce23a6cc15e317`, `839e8de1f83a8bed54ae6dbd27e69e253a943a8862be2ac39cc6812b3627db27`, `bc9b0cc707305d215db8c4691767a1553f362776dfc5b3765db6bccbc028c129` |
| `bullet_whizby_cgeffex_000.ogg` (0.67 s after trim) | https://freesound.org/people/CGEffex/sounds/123222/ "Bullet_whiz.wav" | CGEffex | CC-BY 4.0 | `50ed8f0280f07e0884c89ff0a529501d8872592bed141c1330b66d6b71b103ed` |

Not committed: Audionautics "Bullet passbys.wav" (CC-BY 3.0,
https://freesound.org/people/Audionautics/sounds/134024/, HQ preview
sha256 `4c0629ba246f6f3c6d8504a43ea09bbdded75f03affb78a2835afe8e7b2fea9e`)
— ~13 pass-by events in one 15.8 s file; usable only after onset
splitting like Tabasco, deferred rather than rushed. LiamG_SFX
"Futuristic Bullet Flyby" (323076) is CC-BY-NC — rejected. Kenney
Sci-fi Sounds (zip sha256
`119340f351a5098ad814f78719438c0da355a9ce8a4c8a3af6a8d48aa3d49e04`,
CC0 page + in-zip License.txt verified) was downloaded and inventoried
(70 files: lasers, engines, explosions, doors) — it contains **no**
bullet whiz-by and no ambience loop, so no files were taken from it.

### Ambience loops + menu music (stereo conversion deviation)

Loop files were converted with loudnorm only (48 kHz, Ogg q5,
channels preserved; **no silence trim and no fades**, which would
break the author's loop seam). Loop points were not auditioned;
audition pending for all. Committed:

| File | Source | Author | License | Length |
|---|---|---|---|---|
| `ambience_wind_loop.ogg` | https://opengameart.org/content/wind-loop (`wind-01_0.ogg` sha256 `46fb46bd4b4a89ae523a2f4de781e9a1552fc8febaa2b2b6f039990648240121`) — original by InspectorJ, looped by AntumDeluge | InspectorJ via AntumDeluge | CC-BY 3.0 | 48.9 s stereo |
| `ambience_crickets_loop.ogg` | https://opengameart.org/content/crickets-ambient-noise-loopable (`crickets_1.mp3` sha256 `5b5bd1f744087888c5623543c3ff80be9c2ce106093993e7c8a8492b0280b2c0`); author says loopable. Page author Wolfgang_; an "(optional) Ted Kerr" copyright notice also appears on the page — CC0 either way | Wolfgang_ | CC0 | 11.5 s stereo |
| `ambience_cyber_city_loop.ogg` | https://opengameart.org/content/scifi-city-ambient-loop (`busy_cyberworld.ogg` sha256 `db06a538d562b031771f791fe1f5798037030f97dc13d94664b1d7087018ac51`); author: "loops (kinda) seamlessly" | TinyWorlds | CC0 | 29.4 s mono (source mono 22.05 kHz) |
| `music_menu_loop.ogg` | https://opengameart.org/content/menu-music-loop (`Menu Music.ogg` sha256 `a674a28eedf4fec4110567a2c185f52571e4327ea4917671fd792c0e3f43a56b`); "a short loop used in a little game" | HorrorPen | CC-BY 3.0 | 35.6 s stereo |

Inspected but **not** committed (quality/size/seam reasons):
IgnasD `wind.zip` (CC0, sha256
`8f6185f6eb836a5c35c492e8dabd276e507ba3e4dca0e7d551d04c689d0c0d63`;
6.6 s gusts — repeats too obviously), SketchMan3 wind-woosh loop
(CC0, 6.0 s, sha256 `0cfdbd3f21ed449689a9024264edf267d0037a6495813a7010827672ec191dac`), pmiller wind-chimes loops (CC0,
3×~180 s sparse loops, zip sha256 `db5e24a8f6b8e63fd78cbc6d524a3b48545a23e254296acadd0cd5c5ad18443f` — oversized for this
need), yd dungeon ambience (CC0, 206 s music piece, sha256
`18da6d6c4492d744f5ebde5bb128a636770df4197d2d4a0b5e8d65df6e27f57b` — no loop claim; small-room/large-hall rows stay missing),
marcelofg55 "Airy Ambience" (CC-BY 3.0 FLAC, 236 s / 38 MB, sha256
`b70767fb74c3b786cb08091a0cd4c56212ef5da60fa7b987c538c65f68e42061`), mrpoly "Menu Music" (CC0 wav `awesomeness.wav`,
sha256 `8fa296fe15051c7030ae16f61f825c83ef50c9d25fa0a9dfc7bf7e38769e1ee7`; HorrorPen's explicit loop preferred). Kenney's
audio catalogue (casino/digital/impact/interface/music-jingles/
rpg/sci-fi/ui) contains no ambience pack — category page inventoried.

### Weapon viewmodels — Kenney Blaster Kit candidates (not voxel)

Kenney Blaster Kit (https://kenney.nl/assets/blaster-kit): page tag
"CC0 licensed" **and** in-zip `License.txt` "(Creative Commons Zero,
CC0)" verified; zip sha256
`91e3093e95427d59625e7e2ce2d0399b861600160fd0b4ada7714796b67cea8c`
(1,724,676 B, 220 entries). Committed GLB only, byte-identical
(`modified: no`), mirroring Blocky Characters (external texture kept:
`assets/models/blaster-kit/Textures/colormap.png`, GLB uri
`Textures/colormap.png` resolves unchanged). Five of 18 blasters were
chosen by inspected preview silhouettes + geometry (node/vertex/bbox
stats + preview PNGs) as *provisional* assignments — these are
low-poly toy blasters, **not voxel** and not modern firearms, so the
`PLACEHOLDER_viewmodel_*` rows in MISSING.md stay open:

| File | Provisional weapon | Why |
|---|---|---|
| `blaster-e.glb` (1,386 verts, z≈1.64, scope+magazine nodes) | sniper | longest gun in kit, scoped |
| `blaster-f.glb` (1,328 verts, z≈1.31, scope+magazine) | rifle | long scoped gun |
| `blaster-o.glb` (1,116 verts, widest) | shotgun | preview shows twin muzzles |
| `blaster-b.glb` (632 verts, shortest z≈0.42) | smg | stubby short gun |
| `blaster-h.glb` (516 verts, tube body) | grapple | weakest match — generic launcher tube; no grapple-shaped model in kit |

Dimensions are per-GLB accessor bounds (units differ per pack;
normalise on load). Visual/FP-pass check pending at wiring time.

### Skin archetypes — Quaternius via Poly Pizza candidates (not voxel)

Each Poly Pizza page was fetched and its license badge verified
individually (Poly Pizza mixes CC0 and CC-BY per model — e.g. the
other Quaternius "Soldier" page oAArCNHjFB is CC-BY and was **not**
used). Direct GLB URLs are on `static.poly.pizza`. Committed
byte-identical (`modified: no`), self-contained GLBs (no external
textures):

| File | Page (verified CC0: "Public Domain (CC0)" + zero/1.0 link) | Intended archetype | sha256 |
|---|---|---|---|
| `assets/models/archetypes/quaternius-ninja.glb` (447 KB) | https://poly.pizza/m/xGYmeDpfTu | ninja | `f9d38ed5156252a675b40a16c8a01795c16b78b464edbde1ab9fc46951ae420e` |
| `assets/models/archetypes/quaternius-robot.glb` (392 KB) | https://poly.pizza/m/QCm7qe9uNJ | mecha_pilot | `54f1a6999cca701cdc2f8fb67bcd9a283e1154cb80cac356f031bed7c2e74cbe` |
| `assets/models/archetypes/quaternius-soldier.glb` (1.3 MB) | https://poly.pizza/m/PpLF4rt4ah | space_marine | `06597e2cd20840eee8bed03790f32138e379ba3d6c7f61eb87e29f0c672d4d54` |

Honest limits: all three are **skeletally skinned low-poly** models
(1 skin, 14 embedded animations each; soldier 18 meshes/14 materials),
**not** voxel rigid-part models, and have no weapon node. They do not
satisfy the MISSING.md archetype spec (rigid head/torso/armL/armR/
legL/legR/weapon, ≤32 palette colours) — those rows stay open; the
files are downloaded candidates for the integrator to accept, reject,
or use as silhouette/animation reference. Scale is unchecked
(accessor extents suggest cm-scale exports for ninja) — normalise on
load. No verified CC0 **magical_girl** or **cyber_samurai** model was
found (Quaternius Witch QBEOV9ZUT8 is CC-BY 3.0 and is a witch, not a
magical girl — not taken); those rows remain missing.

### Proposed event → file mapping (for the wiring agent, not yet wired)

| Event / need | Proposed file(s) | Status |
|---|---|---|
| Footstep stone (walk; sprint derived) | `footstep_stone_000`–`005.ogg` | Pack-labelled stone (Fantozzi CC0); audition pending |
| Footstep metal (walk; sprint derived) | `footstep_metal_000`–`005.ogg` | Pack-labelled metal-on-concrete (Thimras CC0); audition pending |
| Footstep dirt (walk; sprint derived) | `footstep_gravel_000`–`004.ogg` first choice, `footstep_sand_000`–`005.ogg` alternate | **Candidate only** — no dedicated dirt set found; audition both, keep gravel labelling if used |
| Bullet whiz-by | `bullet_whizby_real_000`, `bullet_whizby_subsonic_000`, `bullet_whizby_kmoon_002`–`004`, `bullet_whizby_cgeffex_000` | Labelled flybys (CC0 ×2 + CC-BY ×4); audition pending |
| Outdoor wind ambience loop | `ambience_wind_loop.ogg` | Author-looped (CC-BY 3.0); seam audition pending |
| Distant outdoor ambience loop | `ambience_crickets_loop.ogg`, `ambience_cyber_city_loop.ogg` | Loopable claims by authors (CC0); seam audition pending |
| Small-room / large-hall ambience loops | — | **Still missing** (candidates inspected were music pieces without loop claims, or oversized) |
| Menu music loop | `music_menu_loop.ogg` | Author-stated loop (CC-BY 3.0); seam audition pending. Win/lose stingers unchanged from round 1 |
| Weapon viewmodels rifle/shotgun/sniper/smg/grapple | `blaster-f/o/e/b/h.glb` (+ shared `Textures/colormap.png`) | Provisional silhouette assignments; not voxel, visual check pending |
| Skin archetypes ninja/mecha_pilot/space_marine | `quaternius-ninja/robot/soldier.glb` | Skinned low-poly candidates; not voxel rigid-part spec |
| Skin archetypes magical_girl/cyber_samurai | — | **Still missing** — no verified CC0 match found |

Rejected on license during this round: Red Eclipse sounds (OGA,
CC-BY-SA 3.0 — share-alike not in allowed set), Crystal Cave ambience
(CC-BY-SA/GPL), Dark Ambience Loop (CC-BY/GPL — skipped in favour of
cleaner sources), Futuristic Bullet Flyby (CC-BY-NC). Zip/file hashes
for rejected-but-inspected sources cited above where downloaded.
