//! HUD: health/shield bars (ghost trail + damage flash), ammo counter +
//! reload bar, hitmarker, kill feed, compass, zone/alive status, token
//! line, countdown, low-HP vignette, death screen, F1 debug, H help.
//! All Bevy 0.20 UI nodes/text (native window res; render scale only
//! affects the 3D pass). Text refreshes at ~10 Hz; bar widths/colours are
//! per-frame `Val`/`Color` writes with no allocation.
//!
//! Data sources (existing client-side protocol state only — no fabricated
//! values; `game.rs` HUD-state feed feeds the counters):
//! - HP/shield: `LocalPlayer.state` (Ack scalars) vs `LocalWorld.cfg` maxes.
//! - Ammo: `LocalPlayer.ammo`/`reloading` (AmmoUpdate + HitConfirm carry
//!   the authoritative counts; reload duration from the weapon def).
//! - Hitmarker: `hitmarker_timer` + last HitConfirm (damage/killed).
//! - Compass: `CameraState.yaw` (local camera heading).
//! - Zone/alive: ZoneWarning radius (`LocalPlayer.zone_radius`) + cfg
//!   shrink interval counted from the local Live transition; alive =
//!   snapshot remotes with health > 0 plus self (interest-managed
//!   snapshots may undercount distant players — labelled as observed).
//! - Kill feed: own HitConfirm kills + remote snapshot health -> 0
//!   transitions (protocol carries no killer/victim ids for others).
//! - Token: balance is NOT in the protocol (server wallet only); shows
//!   the last server-revealed balance parsed from a failed-purchase
//!   ShopResult reason, else "—". Kills beside it are real.
//! - Damage direction indicator: intentionally absent. `HitConfirm`
//!   is outbound-only {seq, damage, killed, ammo_left} — no attacker
//!   or direction — and inbound damage has no event (Ack health delta
//!   only), so a direction arrow would be invented data.

use bevy::prelude::*;
use shared::movement::GrapplePhase;
use std::collections::{HashMap, VecDeque};

use crate::game::{CameraState, KeyBindings, LocalPlayer, LocalWorld, NetClient, RemotePlayers};

/// Server countdown length: 180 ticks at 60 Hz (server `COUNTDOWN_TICKS`).
/// `LobbyUpdate` carries no ticks-remaining field, so the big countdown
/// numbers count down locally from the state-1 broadcast and end when
/// `MatchStart`/state 2 arrives.
const COUNTDOWN_S: f32 = 3.0;
const GHOST_DELAY_S: f32 = 0.6;
const GHOST_DRAIN_PER_S: f32 = 0.35;
const FEED_MAX: usize = 5;
const FEED_TTL_S: f32 = 6.0;
const LOW_HP_FRAC: f32 = 0.30;

#[derive(Resource)]
pub struct HudState {
    debug_visible: bool,
    help_visible: bool,
    refresh_timer: f32,
    frames: u32,
    acc: f32,
    fps: f32,
    ghost: GhostBar,
    prev_hp: f32,
    flash: f32,
    feed: VecDeque<(String, f32)>,
    prev_remote_health: HashMap<u16, u8>,
    prev_kills: u32,
    prev_lobby_state: u8,
    state_elapsed: f32,
    live_elapsed: f32,
    countdown_shown: u32,
}

impl Default for HudState {
    fn default() -> Self {
        Self {
            debug_visible: true,
            help_visible: false,
            refresh_timer: 0.0,
            frames: 0,
            acc: 0.0,
            fps: 0.0,
            ghost: GhostBar::default(),
            prev_hp: f32::INFINITY,
            flash: 0.0,
            feed: VecDeque::new(),
            prev_remote_health: HashMap::new(),
            prev_kills: 0,
            prev_lobby_state: 2,
            state_elapsed: 0.0,
            live_elapsed: 0.0,
            countdown_shown: u32::MAX,
        }
    }
}

/// Delayed damage-trail bar: holds after a drop, then drains to the
/// current fraction. Pure reducer (unit-tested).
#[derive(Clone, Copy)]
struct GhostBar {
    value: f32,
    last_target: f32,
    delay_left: f32,
}

impl Default for GhostBar {
    fn default() -> Self {
        Self {
            value: 1.0,
            last_target: 1.0,
            delay_left: 0.0,
        }
    }
}

impl GhostBar {
    fn step(&mut self, target: f32, dt: f32) {
        let target = target.clamp(0.0, 1.0);
        if target < self.last_target {
            self.delay_left = GHOST_DELAY_S;
        }
        self.last_target = target;
        if target >= self.value {
            self.value = target;
            self.delay_left = 0.0;
        } else {
            self.delay_left -= dt;
            if self.delay_left <= 0.0 {
                self.value = (self.value - GHOST_DRAIN_PER_S * dt).max(target);
            }
        }
    }
}

fn frac(value: f32, max: f32) -> f32 {
    if max > 0.0 && value.is_finite() {
        (value / max).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Compass bearing (deg clockwise from -Z/North) for a camera yaw.
/// Forward is `(-sin yaw, -cos yaw)` (see game::aim_dir), so at yaw 0
/// the heading is North; turning right decreases yaw toward East.
fn bearing_deg(yaw: f32) -> f32 {
    let fx = -yaw.sin();
    let fz = -yaw.cos();
    fx.atan2(-fz).to_degrees().rem_euclid(360.0)
}

fn cardinal(bearing: f32) -> &'static str {
    match (bearing.rem_euclid(360.0) / 45.0).round() as u32 % 8 {
        0 => "N",
        1 => "NE",
        2 => "E",
        3 => "SE",
        4 => "S",
        5 => "SW",
        6 => "W",
        _ => "NW",
    }
}

/// Top-centre compass strip: heading + cardinal ticks every 15° over
/// ±60°, centre bracketed. Pure (unit-tested).
fn compass_line(yaw: f32) -> String {
    let heading = bearing_deg(yaw);
    let mut strip = String::with_capacity(48);
    for off in -4..=4i32 {
        let b = (heading + off as f32 * 15.0).rem_euclid(360.0);
        let snapped = (b / 15.0).round() * 15.0;
        let sym: &str = match snapped.rem_euclid(360.0) as u32 {
            0 => "N",
            90 => "E",
            180 => "S",
            270 => "W",
            v if v % 45 == 0 => "+",
            _ => ".",
        };
        if off < 4 {
            strip.push_str(sym);
            strip.push(' ');
        } else {
            strip.push_str(sym);
        }
    }
    format!(
        "{} {:03}  {}",
        cardinal(heading),
        heading.round() as u32 % 360,
        strip
    )
}

/// Seconds until the next zone shrink, counted locally from Live start
/// (server ZoneState shrinks on the same cfg interval). Pure.
fn zone_remaining(live_elapsed: f32, interval: f32) -> f32 {
    if interval <= 0.0 || !interval.is_finite() {
        return 0.0;
    }
    let e = if live_elapsed.is_finite() && live_elapsed > 0.0 {
        live_elapsed
    } else {
        0.0
    };
    interval - (e % interval)
}

/// Alive count from observed snapshot remotes plus self. Pure.
fn alive_count(remote_alive: usize, self_alive: bool) -> u32 {
    remote_alive as u32 + u32::from(self_alive)
}

/// Red vignette alpha: damage flash decays in `flash`; below the low-HP
/// threshold a slow pulse. Pure (unit-tested).
fn vignette_alpha(hp_frac: f32, flash: f32, t: f32) -> f32 {
    let flash_a = flash.clamp(0.0, 1.0) * 0.35;
    let low_a = if hp_frac < LOW_HP_FRAC && hp_frac > 0.0 {
        let depth = 1.0 - (hp_frac / LOW_HP_FRAC).clamp(0.0, 1.0);
        (0.10 + 0.22 * depth) * (0.75 + 0.25 * (t * 5.0).sin())
    } else {
        0.0
    };
    flash_a.max(low_a).clamp(0.0, 0.5)
}

/// Big countdown number from time spent in lobby state 1. Pure.
fn countdown_num(elapsed: f32, total: f32) -> u32 {
    let remain = (total - elapsed.max(0.0)).ceil() as i64;
    remain.clamp(1, total.ceil() as i64).max(1) as u32
}

/// Zone/alive status line (top-centre). Pure (unit-tested).
fn format_status(
    lobby_state: u8,
    zone_remain: f32,
    zone_radius: f32,
    alive: u32,
    total: u16,
    ready: usize,
) -> String {
    match lobby_state {
        1 => "MATCH STARTING".to_string(),
        3 => "MATCH ENDED".to_string(),
        2 => {
            let mm = (zone_remain as u32) / 60;
            let ss = (zone_remain as u32) % 60;
            if total > 0 {
                format!("ZONE {mm}:{ss:02} | R{zone_radius:.0}m | ALIVE {alive}/{total}")
            } else {
                format!("ZONE {mm}:{ss:02} | R{zone_radius:.0}m | ALIVE {alive}")
            }
        }
        _ => {
            if total > 0 {
                format!("LOBBY {ready}/{total} READY")
            } else {
                "WAITING FOR PLAYERS".to_string()
            }
        }
    }
}

fn feed_push(feed: &mut VecDeque<(String, f32)>, msg: String) {
    feed.push_front((msg, 0.0));
    while feed.len() > FEED_MAX {
        feed.pop_back();
    }
}

#[derive(Component)]
struct HealthText;
#[derive(Component)]
struct AmmoText;
#[derive(Component)]
struct AmmoSubText;
#[derive(Component)]
struct CrosshairText;
#[derive(Component)]
struct HitmarkerText;
#[derive(Component)]
struct HitSubText;
#[derive(Component)]
struct GrappleText;
#[derive(Component)]
struct DebugText;
#[derive(Component)]
struct DeathText;
#[derive(Component)]
struct HelpText;
#[derive(Component)]
struct TokenText;
#[derive(Component)]
struct CompassText;
#[derive(Component)]
struct StatusText;
#[derive(Component)]
struct CountdownText;
#[derive(Component)]
struct KillFeedText;
/// Fill bars + vignette pieces (single &mut Node/BackgroundColor query).
#[derive(Component)]
struct UiFill;

/// Marker on the bottom-left/right HUD panel containers (bars + their
/// numeric texts). Hidden while a menu screen is open.
#[derive(Component)]
struct HudPanel;
#[derive(Component)]
struct HpFill;
#[derive(Component)]
struct GhostFill;
#[derive(Component)]
struct ShieldFill;
#[derive(Component)]
struct ReloadFill;
#[derive(Component)]
struct VignettePiece;

/// One HUD text row (marker Options select the element). A struct
/// QueryData instead of a 17-tuple (Bevy tuple impls stop at 16).
#[derive(bevy::ecs::query::QueryData)]
#[query_data(mutable)]
struct HudTextRow<'w> {
    text: &'w mut Text,
    color: Option<&'w mut TextColor>,
    health: Option<&'w HealthText>,
    ammo: Option<&'w AmmoText>,
    ammo_sub: Option<&'w AmmoSubText>,
    hit: Option<&'w HitmarkerText>,
    hit_sub: Option<&'w HitSubText>,
    grapple: Option<&'w GrappleText>,
    debug_: Option<&'w DebugText>,
    death: Option<&'w DeathText>,
    help: Option<&'w HelpText>,
    token: Option<&'w TokenText>,
    compass: Option<&'w CompassText>,
    status: Option<&'w StatusText>,
    countdown: Option<&'w CountdownText>,
    feed: Option<&'w KillFeedText>,
    vis: Option<&'w mut Visibility>,
}

pub fn install(app: &mut App) {
    app.init_resource::<HudState>()
        .add_systems(Startup, spawn_hud)
        .add_systems(Update, update_hud);
}

fn text_node(
    commands: &mut Commands,
    label: &str,
    node: Node,
    font_size: f32,
    color: Color,
) -> Entity {
    commands
        .spawn((
            Text::new(label.to_string()),
            node,
            TextFont {
                font_size: FontSize::Px(font_size),
                ..default()
            },
            TextColor(color),
            // Explicit component so update_hud's row query always finds
            // a Visibility to drive (menu gate + per-row show logic).
            Visibility::Visible,
            Name::new(label.to_string()),
        ))
        .id()
}

fn child_text(
    commands: &mut Commands,
    parent: Entity,
    label: &str,
    font_size: f32,
    color: Color,
) -> Entity {
    commands
        .spawn((
            Text::new(label.to_string()),
            TextFont {
                font_size: FontSize::Px(font_size),
                ..default()
            },
            TextColor(color),
            ChildOf(parent),
            Name::new(label.to_string()),
        ))
        .id()
}

fn abs(left: Val, top: Val, right: Val, bottom: Val) -> Node {
    Node {
        position_type: PositionType::Absolute,
        left,
        top,
        right,
        bottom,
        ..default()
    }
}

fn track(commands: &mut Commands, parent: Entity, width: f32, height: f32, name: &str) -> Entity {
    commands
        .spawn((
            Node {
                width: Val::Px(width),
                height: Val::Px(height),
                ..default()
            },
            BackgroundColor(Color::srgba(0.05, 0.06, 0.08, 0.85)),
            ChildOf(parent),
            Name::new(name.to_string()),
        ))
        .id()
}

fn fill_node(commands: &mut Commands, parent: Entity, color: Color, name: &str) -> Entity {
    commands
        .spawn((
            Node {
                position_type: PositionType::Absolute,
                left: Val::Px(0.0),
                top: Val::Px(0.0),
                width: Val::Percent(0.0),
                height: Val::Percent(100.0),
                ..default()
            },
            BackgroundColor(color),
            UiFill,
            ChildOf(parent),
            Name::new(name.to_string()),
        ))
        .id()
}

fn spawn_hud(mut commands: Commands) {
    // Low-HP / damage-flash vignette frame (4 edge pieces, HUD-side UI
    // only — no render.rs post work). Alpha 0 while healthy.
    let frame = [
        (
            abs(Val::Px(0.0), Val::Px(0.0), Val::Px(0.0), Val::Auto),
            Val::Px(44.0),
            Val::Percent(100.0),
        ),
        (
            abs(Val::Px(0.0), Val::Auto, Val::Px(0.0), Val::Px(0.0)),
            Val::Px(44.0),
            Val::Percent(100.0),
        ),
        (
            abs(Val::Px(0.0), Val::Px(0.0), Val::Auto, Val::Px(0.0)),
            Val::Percent(100.0),
            Val::Px(44.0),
        ),
        (
            abs(Val::Auto, Val::Px(0.0), Val::Px(0.0), Val::Px(0.0)),
            Val::Percent(100.0),
            Val::Px(44.0),
        ),
    ];
    for (mut node, w, h) in frame {
        node.width = w;
        node.height = h;
        if h == Val::Percent(100.0) {
            node.bottom = Val::Auto;
        }
        if w == Val::Percent(100.0) {
            node.right = Val::Auto;
        }
        commands.spawn((
            node,
            BackgroundColor(Color::srgba(1.0, 0.08, 0.04, 0.0)),
            UiFill,
            VignettePiece,
            Name::new("HudVignette"),
        ));
    }

    // Bottom-left: HP/shield bar tracks + numeric line.
    let bl = commands
        .spawn((
            Node {
                position_type: PositionType::Absolute,
                left: Val::Px(16.0),
                bottom: Val::Px(16.0),
                flex_direction: FlexDirection::Column,
                row_gap: Val::Px(6.0),
                ..default()
            },
            Visibility::Inherited,
            HudPanel,
            Name::new("HudBottomLeft"),
        ))
        .id();
    let hp_track = track(&mut commands, bl, 240.0, 18.0, "HpTrack");
    let g = fill_node(
        &mut commands,
        hp_track,
        Color::srgb(0.96, 0.55, 0.32),
        "GhostFill",
    );
    commands.entity(g).insert(GhostFill);
    let h = fill_node(
        &mut commands,
        hp_track,
        Color::srgb(0.25, 0.85, 0.35),
        "HpFill",
    );
    commands.entity(h).insert(HpFill);
    let sh_track = track(&mut commands, bl, 240.0, 10.0, "ShieldTrack");
    let s = fill_node(
        &mut commands,
        sh_track,
        Color::srgb(0.35, 0.75, 1.0),
        "ShieldFill",
    );
    commands.entity(s).insert(ShieldFill);
    let e = child_text(&mut commands, bl, "HP --", 16.0, Color::WHITE);
    commands.entity(e).insert(HealthText);

    // Bottom-right: big ammo counter + subline + reload bar.
    let br = commands
        .spawn((
            Node {
                position_type: PositionType::Absolute,
                right: Val::Px(16.0),
                bottom: Val::Px(16.0),
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::FlexEnd,
                row_gap: Val::Px(4.0),
                ..default()
            },
            Visibility::Inherited,
            HudPanel,
            Name::new("HudBottomRight"),
        ))
        .id();
    let e = child_text(&mut commands, br, "--", 42.0, Color::WHITE);
    commands.entity(e).insert(AmmoText);
    let e = child_text(&mut commands, br, "", 14.0, Color::srgb(0.8, 0.85, 0.9));
    commands.entity(e).insert(AmmoSubText);
    let r_track = track(&mut commands, br, 176.0, 8.0, "ReloadTrack");
    let r = fill_node(
        &mut commands,
        r_track,
        Color::srgb(0.95, 0.75, 0.3),
        "ReloadFill",
    );
    commands.entity(r).insert(ReloadFill);

    // Centre crosshair (absolute % offsets).
    let e = text_node(
        &mut commands,
        "+",
        abs(Val::Percent(49.3), Val::Percent(47.0), Val::Auto, Val::Auto),
        20.0,
        Color::WHITE,
    );
    commands.entity(e).insert(CrosshairText);
    // Hitmarker + damage/kill subline.
    let e = text_node(
        &mut commands,
        "X",
        abs(
            Val::Percent(49.15),
            Val::Percent(43.5),
            Val::Auto,
            Val::Auto,
        ),
        34.0,
        Color::WHITE,
    );
    commands.entity(e).insert(HitmarkerText);
    commands.entity(e).insert(Visibility::Hidden);
    let e = text_node(
        &mut commands,
        "",
        abs(Val::Percent(48.6), Val::Percent(40.0), Val::Auto, Val::Auto),
        16.0,
        Color::srgb(1.0, 0.85, 0.5),
    );
    commands.entity(e).insert(HitSubText);
    commands.entity(e).insert(Visibility::Hidden);
    // Big centre countdown (lobby state 1 only).
    let e = text_node(
        &mut commands,
        "",
        abs(Val::Percent(46.5), Val::Percent(33.0), Val::Auto, Val::Auto),
        92.0,
        Color::srgb(0.95, 0.85, 0.40),
    );
    commands.entity(e).insert(CountdownText);
    commands.entity(e).insert(Visibility::Hidden);
    // Above ammo: grapple state/cooldown.
    let e = text_node(
        &mut commands,
        "grapple",
        abs(Val::Auto, Val::Auto, Val::Px(16.0), Val::Px(96.0)),
        15.0,
        Color::srgb(1.0, 0.8, 0.4),
    );
    commands.entity(e).insert(GrappleText);
    // Top-left: token balance (last server-revealed) + kills. Below the
    // main.rs perf overlay (top-left, ~2 lines).
    let e = text_node(
        &mut commands,
        "token",
        abs(Val::Px(16.0), Val::Px(64.0), Val::Auto, Val::Auto),
        15.0,
        Color::srgb(0.95, 0.9, 0.6),
    );
    commands.entity(e).insert(TokenText);
    // Top-centre: compass + zone/alive status, below the F1 debug block
    // (top-right, ~7 lines) so the centre strip stays readable.
    let e = text_node(
        &mut commands,
        "compass",
        abs(Val::Percent(38.0), Val::Px(120.0), Val::Auto, Val::Auto),
        16.0,
        Color::WHITE,
    );
    commands.entity(e).insert(CompassText);
    let e = text_node(
        &mut commands,
        "status",
        abs(Val::Percent(36.0), Val::Px(144.0), Val::Auto, Val::Auto),
        15.0,
        Color::srgb(0.75, 0.9, 1.0),
    );
    commands.entity(e).insert(StatusText);
    // Top-right: debug overlay (F1) + kill feed under it.
    let e = text_node(
        &mut commands,
        "debug",
        abs(Val::Auto, Val::Px(12.0), Val::Px(12.0), Val::Auto),
        13.0,
        Color::srgb(0.75, 0.95, 0.75),
    );
    commands.entity(e).insert(DebugText);
    let e = text_node(
        &mut commands,
        "",
        abs(Val::Auto, Val::Px(168.0), Val::Px(12.0), Val::Auto),
        14.0,
        Color::srgb(1.0, 0.8, 0.55),
    );
    commands.entity(e).insert(KillFeedText);
    commands.entity(e).insert(Visibility::Hidden);
    // Centre death screen (hidden while alive).
    let e = text_node(
        &mut commands,
        "death",
        abs(Val::Percent(40.0), Val::Percent(40.0), Val::Auto, Val::Auto),
        28.0,
        Color::srgb(1.0, 0.25, 0.2),
    );
    commands.entity(e).insert(DeathText);
    commands.entity(e).insert(Visibility::Hidden);
    // Bottom-centre help list (H toggles).
    let e = text_node(
        &mut commands,
        "help",
        abs(Val::Percent(30.0), Val::Auto, Val::Auto, Val::Px(90.0)),
        13.0,
        Color::srgb(0.85, 0.85, 0.85),
    );
    commands.entity(e).insert(HelpText);
    commands.entity(e).insert(Visibility::Hidden);
}

#[allow(clippy::too_many_arguments)]
fn update_hud(
    time: Res<Time>,
    keys: Res<ButtonInput<KeyCode>>,
    bindings: Res<KeyBindings>,
    cam: Res<CameraState>,
    local: Res<LocalPlayer>,
    world: Res<LocalWorld>,
    net: Res<NetClient>,
    remotes: Res<RemotePlayers>,
    mut hud: ResMut<HudState>,
    menu: Option<Res<crate::menu::MenuState>>,
    // Panels + text rows both fetch Visibility mutably -> ParamSet.
    mut panels_texts: ParamSet<'_, '_, (Query<&mut Visibility, With<HudPanel>>, Query<HudTextRow>)>,
    mut fills: Query<
        (
            &mut Node,
            &mut BackgroundColor,
            Option<&HpFill>,
            Option<&GhostFill>,
            Option<&ShieldFill>,
            Option<&ReloadFill>,
            Option<&VignettePiece>,
        ),
        With<UiFill>,
    >,
) {
    let dt = time.delta_secs();
    let t = time.elapsed_secs();
    // Menu gate: HUD panels + sibling texts hide while any menu screen
    // is open (in-game HUD must not render over the main/settings UI).
    let menu_open = menu
        .as_deref()
        .is_some_and(|m| m.screen != crate::menu::MenuScreen::Hidden);
    for mut v in &mut panels_texts.p0() {
        *v = if menu_open {
            Visibility::Hidden
        } else {
            Visibility::Inherited
        };
    }
    if keys.just_pressed(bindings.debug) {
        hud.debug_visible = !hud.debug_visible;
    }
    if keys.just_pressed(bindings.help) {
        hud.help_visible = !hud.help_visible;
    }
    hud.frames += 1;
    hud.acc += dt;
    if hud.acc >= 0.5 {
        hud.fps = hud.frames as f32 / hud.acc;
        hud.frames = 0;
        hud.acc = 0.0;
    }

    let cfg = &world.cfg;
    let hp_frac = frac(local.state.health, cfg.max_health);
    let sh_frac = frac(local.state.shield, cfg.max_shield);

    // Damage flash trigger + ghost trail (per frame, no alloc).
    if local.state.health < hud.prev_hp - 0.5 {
        hud.flash = 1.0;
    }
    hud.prev_hp = local.state.health;
    hud.flash = (hud.flash - dt * 2.5).max(0.0);
    hud.ghost.step(hp_frac, dt);

    // Lobby-state timing: countdown + zone clock.
    if local.lobby_state != hud.prev_lobby_state {
        hud.state_elapsed = 0.0;
        if local.lobby_state == 2 {
            hud.live_elapsed = 0.0;
        }
        hud.prev_lobby_state = local.lobby_state;
    } else {
        hud.state_elapsed += dt;
        if local.lobby_state == 2 {
            hud.live_elapsed += dt;
        }
    }
    let countdown: Option<u32> = if local.lobby_state == 1 {
        Some(countdown_num(hud.state_elapsed, COUNTDOWN_S))
    } else {
        None
    };

    // Kill feed ageing + events (own kills, observed remote deaths).
    for (_, age) in hud.feed.iter_mut() {
        *age += dt;
    }
    while hud.feed.back().is_some_and(|(_, a)| *a > FEED_TTL_S) {
        hud.feed.pop_back();
    }
    if local.kills > hud.prev_kills {
        hud.prev_kills = local.kills;
        feed_push(&mut hud.feed, "You > kill confirmed".to_string());
    }
    {
        // In-place prev-health sync (no per-frame clone): collect deaths
        // first, then update the map.
        let mut died: Vec<u16> = Vec::new();
        for (id, h) in remotes.health.iter() {
            if *h == 0 && hud.prev_remote_health.get(id).copied().unwrap_or(1) > 0 {
                died.push(*id);
            }
        }
        for (id, h) in remotes.health.iter() {
            hud.prev_remote_health.insert(*id, *h);
        }
        hud.prev_remote_health
            .retain(|id, _| remotes.health.contains_key(id));
        died.sort_unstable();
        for id in died {
            feed_push(&mut hud.feed, format!("#{id} eliminated"));
        }
    }

    // Bar fills (per frame Val writes, no alloc).
    let reload_frac = if local.reloading > 0.0 && local.weapon.reload_s > 0.0 {
        (1.0 - local.reloading / local.weapon.reload_s).clamp(0.0, 1.0)
    } else {
        frac(local.ammo as f32, local.weapon.mag_size as f32)
    };
    let vig = if menu_open {
        0.0
    } else {
        vignette_alpha(hp_frac, hud.flash, t)
    };
    let low_ammo = local.weapon.mag_size > 0 && local.ammo <= (local.weapon.mag_size / 4).max(1);
    let hp_color = if hud.flash > 0.05 || hp_frac < LOW_HP_FRAC {
        Color::srgb(0.92, 0.28, 0.20)
    } else {
        Color::srgb(0.25, 0.85, 0.35)
    };
    let reload_color = if local.reloading > 0.0 {
        Color::srgb(0.95, 0.75, 0.30)
    } else if low_ammo && local.state.alive {
        Color::srgb(0.92, 0.28, 0.20)
    } else {
        Color::srgb(0.55, 0.62, 0.72)
    };
    for (mut node, mut bg, hp, ghost, sh, rl, vig_piece) in fills.iter_mut() {
        if hp.is_some() {
            node.width = Val::Percent(hp_frac * 100.0);
            bg.0 = hp_color;
        } else if ghost.is_some() {
            node.width = Val::Percent(hud.ghost.value * 100.0);
        } else if sh.is_some() {
            node.width = Val::Percent(sh_frac * 100.0);
        } else if rl.is_some() {
            node.width = Val::Percent(reload_frac * 100.0);
            bg.0 = reload_color;
        } else if vig_piece.is_some() {
            bg.0 = Color::srgba(1.0, 0.08, 0.04, vig);
        }
    }

    let show_hit = local.hitmarker_timer > 0.0;
    let death_line: Option<String> = if local.state.alive {
        None
    } else {
        let mut s = format!(
            "YOU DIED\ncause: {}",
            local.death_cause.as_deref().unwrap_or("unknown")
        );
        if let Some(p) = local.placement_est {
            s.push_str(&format!("\nplacement ~#{p} | kills {}", local.kills));
        }
        Some(s)
    };

    hud.refresh_timer += dt;
    let refresh = hud.refresh_timer >= 0.1;
    if refresh {
        hud.refresh_timer = 0.0;
    }

    let health_line: Option<String> = refresh.then(|| {
        format!(
            "HP {:.0} | SH {:.0}",
            local.state.health.max(0.0),
            local.state.shield.max(0.0)
        )
    });
    let ammo_line: Option<String> = refresh.then(|| format!("{}", local.ammo));
    let ammo_sub: Option<String> = refresh.then(|| {
        let mut sub = if local.reloading > 0.0 {
            format!("RELOADING {:.1}s", local.reloading)
        } else {
            format!(
                "/ {} MAG | {}",
                local.weapon.mag_size,
                local.weapon.name.to_uppercase()
            )
        };
        if !local.interact_prompt.is_empty() {
            sub.push('\n');
            sub.push_str(&local.interact_prompt);
        }
        sub
    });
    let hit_sub: Option<String> = refresh.then(|| {
        if local.last_hit_killed {
            "ELIMINATED".to_string()
        } else if local.last_hit_damage > 0.0 {
            format!("-{:.0}", local.last_hit_damage)
        } else {
            String::new()
        }
    });
    let grapple_line: Option<String> = refresh.then(|| {
        if local.grapple_rejected_timer > 0.0 {
            "GRAPPLE REJECTED".to_string()
        } else {
            match local.state.grapple.phase {
                GrapplePhase::Attached => "GRAPPLE ATTACHED".to_string(),
                GrapplePhase::Cooldown => {
                    format!("GRAPPLE CD {:.1}s", local.state.grapple.cooldown_timer)
                }
                GrapplePhase::Ready => "GRAPPLE READY".to_string(),
            }
        }
    });
    let frame_ms = if hud.fps > 0.0 { 1000.0 / hud.fps } else { 0.0 };
    let debug_line: Option<String> = refresh.then(|| {
        format!(
        "{:.0} FPS {:.2} ms\nping {:.0} ms  loss~{:.0}%\npending {}\nrecon {:.3} m  {:.1}/s corr\n{:.1} KB/s\nseq {} ack {} srv {}\ntoken: balance only from failed purchase (protocol has no balance field)",
        hud.fps,
        frame_ms,
        net.ping_ms,
        net.loss_est_pct,
        local.pending.len(),
        local.last_recon_error_m,
        local.corrections_per_sec,
        net.bandwidth_kb_s,
        local.seq,
        local.acked_seq,
        net.server_addr,
        )
    });
    let help_line: Option<String> = if hud.help_visible && refresh {
        Some(format!(
            "move {:?}/{:?}/{:?}/{:?}  jump {:?}  slide {:?}  sprint {:?}\ngrapple RMB/{:?}  fire LMB  reload {:?}\nweapons 1/2/3  Q: prev weapon  E: pick up loot\nclick: lock mouse  Esc: unlock  {:?}: debug  {:?}: help",
            bindings.forward,
            bindings.back,
            bindings.left,
            bindings.right,
            bindings.jump,
            bindings.slide,
            bindings.sprint,
            bindings.grapple_alt,
            bindings.reload,
            bindings.debug,
            bindings.help,
        ))
    } else {
        None
    };
    let remote_alive = remotes.health.values().filter(|h| **h > 0).count();
    let alive = alive_count(remote_alive, local.state.alive);
    let token_line: Option<String> = refresh.then(|| match local.token_balance {
        Some(b) => format!("{} {b} | KILLS {}", cfg.token_display_name, local.kills),
        None => format!("{} - | KILLS {}", cfg.token_display_name, local.kills),
    });
    let compass: Option<String> = refresh.then(|| compass_line(cam.yaw));
    let status: Option<String> = refresh.then(|| {
        format_status(
            local.lobby_state,
            zone_remaining(hud.live_elapsed, cfg.zone_shrink_interval_s),
            local.zone_radius,
            alive,
            local.lobby_total,
            local.lobby_ready.len(),
        )
    });
    let feed_line: Option<String> = refresh.then(|| {
        hud.feed
            .iter()
            .map(|(m, _)| m.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    });

    // Apply to rows in one pass. Text writes only on change.
    for row in panels_texts.p1().iter_mut() {
        let HudTextRowItem {
            text: mut text,
            color,
            health,
            ammo,
            ammo_sub: ammo_sub_m,
            hit,
            hit_sub: hit_sub_m,
            grapple,
            debug_: debug,
            death,
            help,
            token,
            compass: compass_m,
            status: status_m,
            countdown: countdown_m,
            feed: feed_m,
            vis,
        } = row;
        let mut show = !menu_open;
        if health.is_some() {
            if let Some(s) = &health_line {
                if **text != *s {
                    **text = s.clone();
                }
            }
        } else if ammo.is_some() {
            if let Some(s) = &ammo_line {
                if **text != *s {
                    **text = s.clone();
                }
            }
            if let Some(mut c) = color {
                c.0 = if local.reloading > 0.0 {
                    Color::srgb(0.95, 0.75, 0.30)
                } else if low_ammo && local.state.alive {
                    Color::srgb(0.92, 0.28, 0.20)
                } else {
                    Color::WHITE
                };
            }
        } else if ammo_sub_m.is_some() {
            if let Some(s) = &ammo_sub {
                if **text != *s {
                    **text = s.clone();
                }
            }
        } else if grapple.is_some() {
            if let Some(s) = &grapple_line {
                if **text != *s {
                    **text = s.clone();
                }
            }
        } else if hit.is_some() {
            show = show && show_hit;
            if let Some(mut c) = color {
                c.0 = if local.last_hit_killed {
                    Color::srgb(1.0, 0.25, 0.18)
                } else {
                    Color::WHITE
                };
            }
        } else if hit_sub_m.is_some() {
            show = show && show_hit;
            if let Some(s) = &hit_sub {
                if **text != *s {
                    **text = s.clone();
                }
            }
        } else if countdown_m.is_some() {
            let cd_show = countdown.is_some();
            show = show && cd_show;
            if cd_show && hud.countdown_shown != countdown.unwrap_or(0) {
                hud.countdown_shown = countdown.unwrap_or(0);
                **text = countdown.unwrap().to_string();
            }
            if !cd_show {
                hud.countdown_shown = u32::MAX;
            }
        } else if token.is_some() {
            if let Some(s) = &token_line {
                if **text != *s {
                    **text = s.clone();
                }
            }
        } else if compass_m.is_some() {
            if let Some(s) = &compass {
                if **text != *s {
                    **text = s.clone();
                }
            }
        } else if status_m.is_some() {
            if let Some(s) = &status {
                if **text != *s {
                    **text = s.clone();
                }
            }
        } else if feed_m.is_some() {
            show = show && !hud.feed.is_empty();
            if let Some(s) = &feed_line {
                if **text != *s {
                    **text = s.clone();
                }
            }
        } else if debug.is_some() {
            if let Some(s) = &debug_line {
                if **text != *s {
                    **text = s.clone();
                }
            }
            show = show && hud.debug_visible;
        } else if death.is_some() {
            if let Some(s) = &death_line {
                if **text != *s {
                    **text = s.clone();
                }
            }
            show = show && death_line.is_some();
        } else if help.is_some() {
            if let Some(s) = &help_line {
                if **text != *s {
                    **text = s.clone();
                }
            }
            show = show && hud.help_visible;
        }
        if let Some(mut v) = vis {
            *v = if show {
                Visibility::Visible
            } else {
                Visibility::Hidden
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frac_clamps_and_guards() {
        assert!((frac(50.0, 100.0) - 0.5).abs() < 1e-6);
        assert_eq!(frac(150.0, 100.0), 1.0);
        assert_eq!(frac(-5.0, 100.0), 0.0);
        assert_eq!(frac(10.0, 0.0), 0.0);
        assert_eq!(frac(f32::NAN, 100.0), 0.0);
    }

    #[test]
    fn ghost_holds_then_drains() {
        let mut g = GhostBar::default();
        g.step(1.0, 0.016);
        assert!((g.value - 1.0).abs() < 1e-6);
        // Damage drop: value holds during the delay window.
        g.step(0.5, 0.1);
        assert!((g.value - 1.0).abs() < 1e-6, "held:value={}", g.value);
        g.step(0.5, 0.3);
        assert!((g.value - 1.0).abs() < 1e-6, "held:value={}", g.value);
        // After delay expires it drains toward target, never below.
        for _ in 0..40 {
            g.step(0.5, 0.1);
        }
        assert!((g.value - 0.5).abs() < 1e-6, "drained:value={}", g.value);
        // Heal snaps ghost up immediately.
        g.step(0.9, 0.016);
        assert!((g.value - 0.9).abs() < 1e-6);
    }

    #[test]
    fn compass_cardinals() {
        // yaw 0 faces -Z = North.
        assert!(
            compass_line(0.0).starts_with("N 000"),
            "{}",
            compass_line(0.0)
        );
        // yaw -90deg faces +X = East (mouse right decreases yaw).
        let east = compass_line(-std::f32::consts::FRAC_PI_2);
        assert!(east.starts_with("E 090"), "{east}");
        let south = compass_line(std::f32::consts::PI);
        assert!(south.starts_with("S 180"), "{south}");
        let west = compass_line(std::f32::consts::FRAC_PI_2);
        assert!(west.starts_with("W 270"), "{west}");
    }

    #[test]
    fn zone_remaining_wraps_each_interval() {
        assert!((zone_remaining(0.0, 90.0) - 90.0).abs() < 1e-6);
        assert!((zone_remaining(45.0, 90.0) - 45.0).abs() < 1e-6);
        assert!((zone_remaining(95.0, 90.0) - 85.0).abs() < 1e-6);
        assert_eq!(zone_remaining(10.0, 0.0), 0.0);
        assert_eq!(zone_remaining(-5.0, 90.0), 90.0);
    }

    #[test]
    fn vignette_bounds() {
        assert_eq!(vignette_alpha(1.0, 0.0, 0.0), 0.0);
        assert_eq!(vignette_alpha(0.0, 0.0, 1.0), 0.0, "dead: no pulse");
        let flashed = vignette_alpha(1.0, 1.0, 0.0);
        assert!((flashed - 0.35).abs() < 1e-6);
        for t in [0.0f32, 0.7, 1.3, 2.9, 10.0] {
            let a = vignette_alpha(0.1, 0.0, t);
            assert!(a > 0.05 && a <= 0.5, "low-hp pulse t={t} a={a}");
        }
    }

    #[test]
    fn countdown_clamps() {
        assert_eq!(countdown_num(0.0, COUNTDOWN_S), 3);
        assert_eq!(countdown_num(0.5, COUNTDOWN_S), 3);
        assert_eq!(countdown_num(1.2, COUNTDOWN_S), 2);
        assert_eq!(countdown_num(2.9, COUNTDOWN_S), 1);
        assert_eq!(countdown_num(99.0, COUNTDOWN_S), 1);
    }

    #[test]
    fn status_and_alive() {
        assert_eq!(alive_count(4, true), 5);
        assert_eq!(alive_count(4, false), 4);
        assert_eq!(format_status(1, 0.0, 200.0, 1, 0, 0), "MATCH STARTING");
        assert_eq!(format_status(3, 0.0, 200.0, 1, 0, 0), "MATCH ENDED");
        assert_eq!(
            format_status(2, 83.0, 150.0, 7, 20, 20),
            "ZONE 1:23 | R150m | ALIVE 7/20"
        );
        assert_eq!(format_status(0, 0.0, 200.0, 0, 20, 3), "LOBBY 3/20 READY");
    }

    #[test]
    fn feed_caps_at_max() {
        let mut feed = VecDeque::new();
        for i in 0..(FEED_MAX + 3) {
            feed_push(&mut feed, format!("m{i}"));
        }
        assert_eq!(feed.len(), FEED_MAX);
        assert_eq!(feed.front().unwrap().0, format!("m{}", FEED_MAX + 2));
    }
}
