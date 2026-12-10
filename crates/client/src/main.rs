//! Client binary (skeleton). Rendering/gameplay/audio subagents own
//! `crates/client/src/{render,game,audio}.rs` modules wired from here.
//!
//! Milestone 0 test: app runs on Vulkan, prints adapter/backend intent,
//! overlay shows frame time.

use bevy::prelude::*;
use bevy::render::RenderPlugin;
use bevy::render::settings::{Backends, RenderCreation, WgpuSettings};
use bevy::render::view::window::screenshot::{Screenshot, save_to_disk};
use bevy::window::WindowResolution;
use bevy_seedling::prelude::*;

#[allow(dead_code)] // pub API consumed by game/render agents post-merge
mod audio;
mod game;
mod hud;
mod menu;
mod render;
#[derive(Resource, Default)]
struct PerfOverlay {
    frames: u32,
    acc: f32,
    fps: f32,
}

fn spawn_scene(mut commands: Commands) {
    // Lighting
    commands.spawn((
        DirectionalLight::default(),
        Transform::from_xyz(20.0, 40.0, 20.0).looking_at(Vec3::ZERO, Vec3::Y),
    ));
    // Camera (temporary static view; FPS camera owned by gameplay subagent)
    commands.spawn((
        Camera3d::default(),
        Transform::from_xyz(8.0, 6.0, 12.0).looking_at(Vec3::new(0.0, 1.0, 0.0), Vec3::Y),
    ));
}

fn spawn_overlay(mut commands: Commands) {
    commands.spawn((
        Text::new("starting…"),
        Node {
            position_type: PositionType::Absolute,
            left: Val::Px(12.0),
            top: Val::Px(12.0),
            ..default()
        },
        TextFont {
            font_size: FontSize::Px(16.0),
            ..default()
        },
        PerfOverlayText,
        Name::new("PerfOverlay"),
    ));
}

fn alloc_placeholder_mesh(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    // PLACEHOLDER_* cube — real voxel chunk meshing replaces this.
    commands.spawn((
        Mesh3d(meshes.add(Cuboid::new(1.0, 1.0, 1.0))),
        MeshMaterial3d(materials.add(Color::srgb(0.45, 0.65, 0.95))),
        Transform::from_xyz(0.0, 0.5, 0.0),
        Name::new("PLACEHOLDER_cube"),
    ));
}

fn update_overlay(
    time: Res<Time>,
    mut perf: ResMut<PerfOverlay>,
    mut texts: Query<&mut Text, With<PerfOverlayText>>,
) {
    perf.frames += 1;
    perf.acc += time.delta_secs();
    if perf.acc >= 0.5 {
        perf.fps = perf.frames as f32 / perf.acc;
        perf.frames = 0;
        perf.acc = 0.0;
        let frame_ms = if perf.fps > 0.0 {
            1000.0 / perf.fps
        } else {
            0.0
        };
        let label = format!(
            "{:.0} FPS  {:.2} ms/frame\nbackend: Vulkan|GL requested (wgpu picks adapter)",
            perf.fps, frame_ms
        );
        for mut text in texts.iter_mut() {
            **text = label.clone();
        }
    }
}

#[derive(Component)]
struct PerfOverlayText;

/// `BR_SCREENSHOT=<path.png>` capture driver (see `screenshot_tick`).
#[derive(Resource)]
struct ScreenshotRequest {
    path: String,
    frames: u32,
    menu_shot: bool,
    world_shot: bool,
    exit_sent: bool,
}

/// Frame-counted screenshot for headless render verification:
/// frame 150 captures the main menu to `<path>_menu.png` (or
/// `<path>.menu.png` fallback), frame 160 hides the menu
/// (screenshot mode only), frame 210 captures again to `<path>` so
/// that file shows world + viewmodel, and frame 240 exits. All
/// captures log `Screenshot saved to …`.
fn screenshot_tick(
    mut commands: Commands,
    mut shot: ResMut<ScreenshotRequest>,
    mut exit: MessageWriter<AppExit>,
    mut menu: Option<ResMut<menu::MenuState>>,
) {
    shot.frames += 1;
    if shot.frames % 50 == 0 {
        eprintln!("BR_SCREENSHOT frame {}", shot.frames);
    }
    if shot.frames == 150 && !shot.menu_shot {
        let menu_path = shot
            .path
            .strip_suffix(".png")
            .map(|p| format!("{p}_menu.png"))
            .unwrap_or_else(|| format!("{}.menu.png", shot.path));
        commands
            .spawn(Screenshot::primary_window())
            .observe(save_to_disk(menu_path));
        shot.menu_shot = true;
    }
    if shot.frames == 160 {
        if let Some(m) = menu.as_deref_mut() {
            m.screen = menu::MenuScreen::Hidden;
            m.ready_sent = true;
        }
    }
    if shot.frames == 210 && !shot.world_shot {
        commands
            .spawn(Screenshot::primary_window())
            .observe(save_to_disk(shot.path.clone()));
        shot.world_shot = true;
    }
    if shot.frames >= 240 && !shot.exit_sent {
        shot.exit_sent = true;
        exit.write(AppExit::Success);
    }
}

fn main() {
    eprintln!(
        "battle-royale client: Bevy 0.20.1, backends=VULKAN|GL, protocol v{}",
        shared::PROTOCOL_VERSION
    );
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins
            .set(WindowPlugin {
                primary_window: Some(Window {
                    title: "Battle Royale (voxel)".into(),
                    resolution: WindowResolution::new(1280, 720),
                    ..default()
                }),
                ..default()
            })
            .set(RenderPlugin {
                render_creation: RenderCreation::Automatic(Box::new(WgpuSettings {
                    backends: Some(Backends::VULKAN | Backends::GL),
                    power_preference: bevy::render::settings::PowerPreference::HighPerformance,
                    ..default()
                })),
                ..default()
            }),
    )
    .add_plugins(SeedlingPlugins)
    .init_resource::<PerfOverlay>()
    .add_systems(
        Startup,
        (spawn_scene, spawn_overlay, alloc_placeholder_mesh),
    )
    .add_systems(Update, update_overlay);
    // === SUBAGENT WIRING (append your install() line here) ===
    render::install(&mut app);
    game::install(&mut app);
    hud::install(&mut app);
    audio::install(&mut app);
    menu::install(&mut app);
    if let Ok(path) = std::env::var("BR_SCREENSHOT") {
        if !path.is_empty() {
            app.insert_resource(ScreenshotRequest {
                path,
                frames: 0,
                menu_shot: false,
                world_shot: false,
                exit_sent: false,
            })
            .add_systems(Update, screenshot_tick);
        }
    }
    app.run();
}
