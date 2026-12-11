//! HUD: health/shield bars, ammo, crosshair, grapple state, hitmarker,
//! death screen, F1 debug overlay, H help list. All text (Bevy 0.20 UI
//! `Text` + `TextFont`, as in the skeleton overlay in main.rs).
//!
//! Reads game state from `crate::game` resources; owns no simulation state
//! beyond its own FPS counter and toggle/refresh timers.

use bevy::prelude::*;
use shared::movement::GrapplePhase;

use crate::game::{KeyBindings, LocalPlayer, LocalWorld, NetClient};

#[derive(Resource)]
pub struct HudState {
    debug_visible: bool,
    help_visible: bool,
    refresh_timer: f32,
    frames: u32,
    acc: f32,
    fps: f32,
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
        }
    }
}

#[derive(Component)]
struct HealthText;
#[derive(Component)]
struct AmmoText;
#[derive(Component)]
struct CrosshairText;
#[derive(Component)]
struct HitmarkerText;
#[derive(Component)]
struct GrappleText;
#[derive(Component)]
struct DebugText;
#[derive(Component)]
struct DeathText;
#[derive(Component)]
struct HelpText;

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

fn spawn_hud(mut commands: Commands) {
    // Bottom-left: health/shield/armor bars (text block chars).
    let e = text_node(
        &mut commands,
        "health",
        abs(Val::Px(16.0), Val::Auto, Val::Auto, Val::Px(16.0)),
        16.0,
        Color::WHITE,
    );
    commands.entity(e).insert(HealthText);
    // Bottom-right: ammo.
    let e = text_node(
        &mut commands,
        "ammo",
        abs(Val::Auto, Val::Auto, Val::Px(16.0), Val::Px(16.0)),
        22.0,
        Color::WHITE,
    );
    commands.entity(e).insert(AmmoText);
    // Centre crosshair (absolute % offsets; text-anchor centring is
    // approximate in Bevy UI, hence 49.2%/48% rather than a flex centre).
    let e = text_node(
        &mut commands,
        "+",
        abs(Val::Percent(49.3), Val::Percent(47.0), Val::Auto, Val::Auto),
        20.0,
        Color::WHITE,
    );
    commands.entity(e).insert(CrosshairText);
    // Hitmarker X, slightly offset from the crosshair.
    let e = text_node(
        &mut commands,
        "X",
        abs(
            Val::Percent(49.55),
            Val::Percent(45.5),
            Val::Auto,
            Val::Auto,
        ),
        20.0,
        Color::srgb(1.0, 0.3, 0.2),
    );
    commands.entity(e).insert(HitmarkerText);
    commands.entity(e).insert(Visibility::Hidden);
    // Above ammo: grapple state/cooldown.
    let e = text_node(
        &mut commands,
        "grapple",
        abs(Val::Auto, Val::Auto, Val::Px(16.0), Val::Px(52.0)),
        15.0,
        Color::srgb(1.0, 0.8, 0.4),
    );
    commands.entity(e).insert(GrappleText);
    // Top-right: debug overlay (F1 toggles).
    let e = text_node(
        &mut commands,
        "debug",
        abs(Val::Auto, Val::Px(12.0), Val::Px(12.0), Val::Auto),
        13.0,
        Color::srgb(0.75, 0.95, 0.75),
    );
    commands.entity(e).insert(DebugText);
    // Centre death screen (hidden while alive).
    let e = text_node(
        &mut commands,
        "death",
        abs(Val::Percent(42.0), Val::Percent(40.0), Val::Auto, Val::Auto),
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

fn bar(value: f32, max: f32, width: usize) -> String {
    let frac = if max > 0.0 {
        (value / max).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let filled = (frac * width as f32).round() as usize;
    format!(
        "{}{} {:.0}",
        "█".repeat(filled.min(width)),
        "░".repeat(width.saturating_sub(filled)),
        value.max(0.0)
    )
}

#[allow(clippy::too_many_arguments)]
fn update_hud(
    time: Res<Time>,
    keys: Res<ButtonInput<KeyCode>>,
    bindings: Res<KeyBindings>,
    local: Res<LocalPlayer>,
    world: Res<LocalWorld>,
    net: Res<NetClient>,
    mut hud: ResMut<HudState>,
    // Single query: several &mut Text queries in one system conflict
    // (B0001); marker Options select which HUD element a row is. Rows
    // without any of our markers (skeleton perf overlay, crosshair) skip.
    mut texts: Query<(
        &mut Text,
        Option<&HealthText>,
        Option<&AmmoText>,
        Option<&HitmarkerText>,
        Option<&GrappleText>,
        Option<&DebugText>,
        Option<&DeathText>,
        Option<&HelpText>,
        Option<&mut Visibility>,
    )>,
) {
    // Toggles: F1 debug overlay, H help list (rebindable via KeyBindings).
    if keys.just_pressed(bindings.debug) {
        hud.debug_visible = !hud.debug_visible;
    }
    if keys.just_pressed(bindings.help) {
        hud.help_visible = !hud.help_visible;
    }

    // Own FPS counter (0.5 s window, like the skeleton perf overlay).
    hud.frames += 1;
    hud.acc += time.delta_secs();
    if hud.acc >= 0.5 {
        hud.fps = hud.frames as f32 / hud.acc;
        hud.frames = 0;
        hud.acc = 0.0;
    }

    // Hitmarker / death visibility update every frame (cheap).
    let show_hit = local.hitmarker_timer > 0.0;
    let death_line: Option<String> = if local.state.alive {
        None
    } else {
        Some(format!(
            "YOU DIED\ncause: {}",
            local.death_cause.as_deref().unwrap_or("unknown")
        ))
    };

    // Text content refresh at ~10 Hz (avoids per-frame alloc churn).
    hud.refresh_timer += time.delta_secs();
    let refresh = hud.refresh_timer >= 0.1;
    if refresh {
        hud.refresh_timer = 0.0;
    }

    let cfg = &world.cfg;
    let health_line: Option<String> = refresh.then(|| {
        format!(
            "HP {hp}\nSH {sh}\nAR {ar}",
            hp = bar(local.state.health, cfg.max_health, 12),
            sh = bar(local.state.shield, cfg.max_shield, 12),
            // Shared PlayerState has no armour field (shield is the damage
            // buffer); shown honestly as unavailable rather than invented.
            ar = "n/a (shared state has no armor field)"
        )
    });

    let ammo_line: Option<String> = refresh.then(|| {
        let base = if local.reloading > 0.0 {
            format!("RELOADING {:.1}s", local.reloading)
        } else {
            format!("{} / ∞", local.ammo)
        };
        let mut line = format!("{}  {}", local.weapon.name, base);
        if !local.interact_prompt.is_empty() {
            line.push('\n');
            line.push_str(&local.interact_prompt);
        }
        line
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
        "{:.0} FPS {:.2} ms\nping {:.0} ms  loss~{:.0}%\npending {}\nrecon {:.3} m  {:.1}/s corr\n{:.1} KB/s\nseq {} ack {} srv {}",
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

    // Apply to rows in one pass.
    for (mut text, health, ammo, hit, grapple, debug, death, help, vis) in texts.iter_mut() {
        if health.is_some() {
            if let Some(s) = &health_line {
                **text = s.clone();
            }
        } else if ammo.is_some() {
            if let Some(s) = &ammo_line {
                **text = s.clone();
            }
        } else if grapple.is_some() {
            if let Some(s) = &grapple_line {
                **text = s.clone();
            }
        } else if hit.is_some() {
            if let Some(mut v) = vis {
                *v = if show_hit {
                    Visibility::Visible
                } else {
                    Visibility::Hidden
                };
            }
        } else if debug.is_some() {
            if let Some(s) = &debug_line {
                **text = s.clone();
            }
            if let Some(mut v) = vis {
                *v = if hud.debug_visible {
                    Visibility::Visible
                } else {
                    Visibility::Hidden
                };
            }
        } else if death.is_some() {
            if let Some(s) = &death_line {
                **text = s.clone();
            }
            if let Some(mut v) = vis {
                *v = if death_line.is_some() {
                    Visibility::Visible
                } else {
                    Visibility::Hidden
                };
            }
        } else if help.is_some() {
            if let Some(s) = &help_line {
                **text = s.clone();
            }
            if let Some(mut v) = vis {
                *v = if hud.help_visible {
                    Visibility::Visible
                } else {
                    Visibility::Hidden
                };
            }
        }
    }
}
