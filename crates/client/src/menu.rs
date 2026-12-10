//! Main menu, settings and credits screens (plan milestone 8 polish).
//!
//! Bevy 0.20 UI notes (verified against registry sources
//! `bevy_ui-0.20.1`, `bevy_ui_widgets-0.20.1` and the
//! `examples/ui/widgets/button.rs` example): the classic
//! `bevy_ui::Button`/`Interaction` pair is deprecated in 0.20 in favour of
//! the headless `bevy::ui_widgets::Button` widget, which tracks
//! `Pressed`/`Hovered` itself and fires an `Activate` event on a completed
//! click. This module uses that modern widget with per-button observers
//! (`On<Activate>`), plain `Node`/`Text`/`TextFont` styling like the HUD,
//! and no deprecated types. The client's `ui` feature already enables
//! `bevy_ui_widgets` + picking (see `crates/client/Cargo.toml` and
//! bevy 0.20.1's `ui` feature), and `DefaultPlugins` registers the
//! button/picking plugins.
//!
//! Flow: Play hides the menu (`screen = Hidden`, `play_pressed = true`);
//! `game.rs` then sends one reliable `Ready` (see `menu_ready_tick` there)
//! and the integrator's `LobbyUpdate` arm (PR patch snippet) fills in the
//! lobby counts shown by [`MenuState::lobby_status_line`]. While any menu
//! screen is up, this module forces the cursor visible/unlocked and
//! clears `CameraState::locked`, so the buttons are clickable; clicking
//! Play therefore does *not* lock the pointer itself — the next left
//! click re-locks via `game.rs::camera_input`, which is gated on
//! `screen == Hidden`.
//!
//! Wiring: `menu::install(&mut app);` in `main.rs` SUBAGENT WIRING region.

use bevy::picking::hover::Hovered;
use bevy::prelude::*;
use bevy::ui_widgets::{Activate, Button as UiButton};
use bevy::window::{CursorGrabMode, CursorOptions, PrimaryWindow};

/// Which menu screen is showing. `Hidden` = in game (no panel).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MenuScreen {
    #[default]
    Main,
    Settings,
    Credits,
    Hidden,
}

/// Menu + lobby state shared with `game.rs`.
///
/// Lobby fields are written by the integrator's `LobbyUpdate` patch arm
/// in `game.rs::net_recv` (see PR body): `lobby_ready_count` becomes
/// `ready.len()`, `lobby_total` the server `total`, and `lobby_state`
/// 0=lobby / 1=countdown / 2=live / 3=ended. Until that patch lands they
/// stay at their defaults and the status line shows the plain waiting
/// text.
#[derive(Resource, Debug, Clone)]
pub struct MenuState {
    pub screen: MenuScreen,
    pub play_pressed: bool,
    pub ready_sent: bool,
    pub lobby_ready_count: u32,
    pub lobby_total: u32,
    pub lobby_state: u8,
}

impl Default for MenuState {
    fn default() -> Self {
        Self {
            screen: MenuScreen::Main,
            play_pressed: false,
            ready_sent: false,
            lobby_ready_count: 0,
            lobby_total: 0,
            lobby_state: 0,
        }
    }
}

impl MenuState {
    /// One-line lobby status shown under the title / while waiting.
    pub fn lobby_status_line(&self) -> String {
        match self.lobby_state {
            1 => format!(
                "Match starting… ({}/{} ready) (F1 for net stats)",
                self.lobby_ready_count, self.lobby_total
            ),
            2 => "Match live (F1 for net stats)".to_string(),
            3 => "Match ended — press Play again (F1 for net stats)".to_string(),
            _ => {
                if self.lobby_total > 0 {
                    format!(
                        "Waiting for players… ({}/{} ready) (F1 for net stats)",
                        self.lobby_ready_count, self.lobby_total
                    )
                } else {
                    "Waiting for players… (F1 for net stats)".to_string()
                }
            }
        }
    }
}

#[derive(Component)]
struct MenuRoot;
#[derive(Component)]
struct MainPanel;
#[derive(Component)]
struct SettingsPanel;
#[derive(Component)]
struct CreditsPanel;
#[derive(Component)]
struct LobbyStatusText;
#[derive(Component)]
struct SettingsText;

pub fn install(app: &mut App) {
    app.init_resource::<MenuState>()
        .add_systems(Startup, spawn_menu)
        .add_systems(
            Update,
            (sync_menu_visibility, sync_menu_cursor, update_menu_texts).chain(),
        );
}

fn panel_node() -> Node {
    Node {
        flex_direction: FlexDirection::Column,
        align_items: AlignItems::Center,
        justify_content: JustifyContent::Center,
        row_gap: Val::Px(12.0),
        ..default()
    }
}

fn label(
    commands: &mut Commands,
    parent: Entity,
    text: &str,
    font_size: f32,
    color: Color,
) -> Entity {
    commands
        .spawn((
            Text::new(text.to_string()),
            TextFont {
                font_size: FontSize::Px(font_size),
                ..default()
            },
            TextColor(color),
            ChildOf(parent),
            Name::new(text.to_string()),
        ))
        .id()
}

/// One menu button: headless `ui_widgets::Button` + `Hovered` (picking
/// state the example bundle carries) styled with `Node`/`BackgroundColor`
/// and a centred `Text` child. Click handling is attached by the caller
/// as an `On<Activate>` observer.
fn menu_button(commands: &mut Commands, parent: Entity, text: &str) -> Entity {
    let btn = commands
        .spawn((
            UiButton,
            Hovered::default(),
            Node {
                width: Val::Px(260.0),
                height: Val::Px(44.0),
                justify_content: JustifyContent::Center,
                align_items: AlignItems::Center,
                border_radius: BorderRadius::all(Val::Px(6.0)),
                ..default()
            },
            BackgroundColor(Color::srgb(0.18, 0.22, 0.30)),
            ChildOf(parent),
            Name::new(format!("MenuButton_{text}")),
        ))
        .id();
    label(commands, btn, text, 20.0, Color::WHITE);
    btn
}

fn spawn_menu(mut commands: Commands) {
    let root = commands
        .spawn((
            Node {
                position_type: PositionType::Absolute,
                left: Val::Px(0.0),
                top: Val::Px(0.0),
                width: Val::Percent(100.0),
                height: Val::Percent(100.0),
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::Center,
                justify_content: JustifyContent::Center,
                row_gap: Val::Px(12.0),
                ..default()
            },
            BackgroundColor(Color::srgba(0.04, 0.05, 0.09, 0.88)),
            MenuRoot,
            Name::new("MenuRoot"),
        ))
        .id();

    // --- Main panel -------------------------------------------------------
    let main = commands
        .spawn((panel_node(), MainPanel, Name::new("MenuMainPanel")))
        .id();
    commands.entity(root).add_child(main);
    label(
        &mut commands,
        main,
        "BATTLE ROYALE",
        44.0,
        Color::srgb(0.95, 0.85, 0.40),
    );
    let lobby = label(
        &mut commands,
        main,
        "Waiting for players… (F1 for net stats)",
        15.0,
        Color::srgb(0.75, 0.85, 1.0),
    );
    commands.entity(lobby).insert(LobbyStatusText);

    let play = menu_button(&mut commands, main, "Play");
    commands
        .entity(play)
        .observe(|_: On<Activate>, mut menu: ResMut<MenuState>| {
            menu.screen = MenuScreen::Hidden;
            menu.play_pressed = true;
            // Arm the one-shot Ready send in game.rs for this Play press.
            menu.ready_sent = false;
        });
    let settings_btn = menu_button(&mut commands, main, "Settings");
    commands
        .entity(settings_btn)
        .observe(|_: On<Activate>, mut menu: ResMut<MenuState>| {
            menu.screen = MenuScreen::Settings;
        });
    let credits_btn = menu_button(&mut commands, main, "Credits");
    commands
        .entity(credits_btn)
        .observe(|_: On<Activate>, mut menu: ResMut<MenuState>| {
            menu.screen = MenuScreen::Credits;
        });

    // --- Settings panel ---------------------------------------------------
    // QualitySettings is a pub resource in render.rs, so these buttons
    // cycle the same fields the F2/F3 keys drive (render::handle_keys).
    let settings_panel = commands
        .spawn((panel_node(), SettingsPanel, Name::new("MenuSettingsPanel")))
        .id();
    commands.entity(root).add_child(settings_panel);
    label(
        &mut commands,
        settings_panel,
        "Settings",
        32.0,
        Color::WHITE,
    );
    let settings_text = label(
        &mut commands,
        settings_panel,
        "Quality: …",
        16.0,
        Color::srgb(0.85, 0.85, 0.85),
    );
    commands.entity(settings_text).insert(SettingsText);

    let quality_btn = menu_button(&mut commands, settings_panel, "Quality preset (F2)");
    commands.entity(quality_btn).observe(
        |_: On<Activate>, mut q: ResMut<crate::render::QualitySettings>| {
            q.preset = crate::render::next_preset(q.preset);
            q.aa_mode = crate::render::default_aa_for_preset(q.preset);
            q.render_scale = shared::quality_preset(q.preset).render_scale;
        },
    );
    let aa_btn = menu_button(&mut commands, settings_panel, "AA mode (F3)");
    commands.entity(aa_btn).observe(
        |_: On<Activate>, mut q: ResMut<crate::render::QualitySettings>| {
            q.aa_mode = q.aa_mode.next();
        },
    );
    let settings_back = menu_button(&mut commands, settings_panel, "Back");
    commands
        .entity(settings_back)
        .observe(|_: On<Activate>, mut menu: ResMut<MenuState>| {
            menu.screen = MenuScreen::Main;
        });

    // --- Credits panel ----------------------------------------------------
    // NOTE: task text said include_str!("../../assets/CREDITS.md"), but
    // from crates/client/src/ that resolves to crates/assets/ (missing);
    // the manifest-generated file lives at the workspace root, hence
    // "../../../assets/CREDITS.md".
    let credits_panel = commands
        .spawn((panel_node(), CreditsPanel, Name::new("MenuCreditsPanel")))
        .id();
    commands.entity(root).add_child(credits_panel);
    label(&mut commands, credits_panel, "Credits", 32.0, Color::WHITE);
    commands.spawn((
        Text::new(include_str!("../../../assets/CREDITS.md").to_string()),
        Node {
            width: Val::Px(620.0),
            ..default()
        },
        TextFont {
            font_size: FontSize::Px(13.0),
            ..default()
        },
        TextColor(Color::srgb(0.85, 0.85, 0.85)),
        ChildOf(credits_panel),
        Name::new("CreditsText"),
    ));
    let credits_back = menu_button(&mut commands, credits_panel, "Back");
    commands
        .entity(credits_back)
        .observe(|_: On<Activate>, mut menu: ResMut<MenuState>| {
            menu.screen = MenuScreen::Main;
        });
}

/// Show exactly one panel (or none, when `Hidden`) via `Display::None`
/// so hidden panels take no layout space and are not interactable.
fn sync_menu_visibility(
    menu: Res<MenuState>,
    mut nodes: Query<(
        &mut Node,
        Option<&MenuRoot>,
        Option<&MainPanel>,
        Option<&SettingsPanel>,
        Option<&CreditsPanel>,
    )>,
) {
    for (mut node, root, main, settings, credits) in nodes.iter_mut() {
        node.display = if root.is_some() {
            if menu.screen == MenuScreen::Hidden {
                Display::None
            } else {
                Display::Flex
            }
        } else if main.is_some() {
            if menu.screen == MenuScreen::Main {
                Display::Flex
            } else {
                Display::None
            }
        } else if settings.is_some() {
            if menu.screen == MenuScreen::Settings {
                Display::Flex
            } else {
                Display::None
            }
        } else if credits.is_some() {
            if menu.screen == MenuScreen::Credits {
                Display::Flex
            } else {
                Display::None
            }
        } else {
            continue;
        };
    }
}

/// While any menu screen is up, keep the cursor visible and the pointer
/// unlocked (and `CameraState::locked` clear, which also gates mouse
/// look / fire in game.rs) so buttons are clickable. When the menu hides
/// this system stops touching the cursor; `game.rs::camera_input` then
/// re-locks on the next left click (gated on `screen == Hidden` there).
fn sync_menu_cursor(
    menu: Res<MenuState>,
    mut cam: ResMut<crate::game::CameraState>,
    mut windows: Query<&mut CursorOptions, With<PrimaryWindow>>,
) {
    if menu.screen == MenuScreen::Hidden {
        return;
    }
    cam.locked = false;
    for mut cursor in windows.iter_mut() {
        cursor.grab_mode = CursorGrabMode::None;
        cursor.visible = true;
    }
}

fn update_menu_texts(
    menu: Res<MenuState>,
    quality: Option<Res<crate::render::QualitySettings>>,
    mut texts: Query<(&mut Text, Option<&LobbyStatusText>, Option<&SettingsText>)>,
) {
    let lobby_line = menu.lobby_status_line();
    let settings_line = match quality.as_deref() {
        Some(q) => format!(
            "Quality: {}  AA: {}  render scale: {:.2}\n(F2 preset / F3 AA / F4 CAS also work in game)",
            crate::render::preset_name(q.preset),
            q.aa_mode.name(),
            q.render_scale
        ),
        None => "Quality: F2 cycle preset, F3 cycle AA (F4 CAS, F5 wireframe, F6 fog)".to_string(),
    };
    for (mut text, lobby, settings) in texts.iter_mut() {
        if lobby.is_some() {
            **text = lobby_line.clone();
        } else if settings.is_some() {
            **text = settings_line.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_main_and_waiting() {
        let m = MenuState::default();
        assert_eq!(m.screen, MenuScreen::Main);
        assert!(!m.play_pressed && !m.ready_sent);
        assert_eq!(
            m.lobby_status_line(),
            "Waiting for players… (F1 for net stats)"
        );
    }

    #[test]
    fn lobby_status_tracks_counts_and_states() {
        let mut m = MenuState::default();
        m.lobby_ready_count = 3;
        m.lobby_total = 20;
        assert_eq!(
            m.lobby_status_line(),
            "Waiting for players… (3/20 ready) (F1 for net stats)"
        );
        m.lobby_state = 1;
        assert_eq!(
            m.lobby_status_line(),
            "Match starting… (3/20 ready) (F1 for net stats)"
        );
        m.lobby_state = 2;
        assert!(m.lobby_status_line().starts_with("Match live"));
        m.lobby_state = 3;
        assert!(m.lobby_status_line().starts_with("Match ended"));
    }
}
