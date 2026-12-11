//! All tunable numbers. Loaded from `data/config.ron`; `Config::default()`
//! carries the plan's starting values so tests/headless runs need no file.
//! No magic numbers in simulation code: every constant comes from here.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    // -- movement (plan MOVEMENT) --
    pub walk_speed: f32,
    pub sprint_speed: f32,
    pub jump_height: f32,
    pub gravity: f32,
    pub slide_duration: f32,
    pub slide_boost: f32,
    pub slide_jump_cap_mult: f32,
    pub air_control: f32,
    pub mantle_height: f32,
    pub mantle_duration: f32,
    pub step_height: f32,
    pub capsule_radius: f32,
    pub capsule_height: f32,
    // -- grapple (plan GRAPPLE GUN) --
    pub grapple_range: f32,
    pub grapple_cooldown: f32,
    pub grapple_max_pull_time: f32,
    pub grapple_pull_speed: f32,
    pub grapple_detach_dist: f32,
    // -- simulation / netcode --
    pub tick_rate: u32,
    pub snapshot_rate_hz: u32,
    pub input_send_rate_hz: u32,
    pub interp_delay_ms: f32,
    pub max_rewind_ms: f32,
    pub pending_cap: usize,
    // -- combat / health --
    pub max_health: f32,
    pub max_shield: f32,
    pub speed_hard_cap_mult: f32,
    // -- match --
    pub max_players: usize,
    pub zone_shrink_interval_s: f32,
    pub zone_start_radius: f32,
    pub zone_end_radius: f32,
    pub zone_damage_per_stage: f32,
    // -- economy --
    pub token_display_name: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            walk_speed: 4.5,
            sprint_speed: 7.0,
            jump_height: 1.2,
            gravity: 20.0,
            slide_duration: 1.0,
            slide_boost: 1.10,
            slide_jump_cap_mult: 1.25,
            air_control: 0.30,
            mantle_height: 2.0,
            mantle_duration: 0.3,
            step_height: 0.55,
            capsule_radius: 0.4,
            capsule_height: 1.8,
            grapple_range: 25.0,
            grapple_cooldown: 6.0,
            grapple_max_pull_time: 1.5,
            grapple_pull_speed: 20.0,
            grapple_detach_dist: 1.5,
            tick_rate: 60,
            snapshot_rate_hz: 20,
            input_send_rate_hz: 30,
            interp_delay_ms: 100.0,
            max_rewind_ms: 250.0,
            pending_cap: 120,
            max_health: 100.0,
            max_shield: 50.0,
            speed_hard_cap_mult: 1.25,
            max_players: 20,
            zone_shrink_interval_s: 90.0,
            zone_start_radius: 200.0,
            zone_end_radius: 5.0,
            zone_damage_per_stage: 5.0,
            // ASSUMPTION: plan leaves token name open ([TOKEN NAME]).
            // Verify: rename here + data/config.ron only.
            token_display_name: "VOX TOKEN".to_string(),
        }
    }
}

impl Config {
    pub fn jump_speed(&self) -> f32 {
        (2.0 * self.gravity * self.jump_height).sqrt()
    }
    pub fn tick_dt(&self) -> f32 {
        1.0 / self.tick_rate as f32
    }
    /// Load from a RON file. Missing fields fall back to
    /// [`Config::default()`] (the manual `Deserialize` impl seeds every
    /// field from defaults and overwrites present ones); malformed
    /// input returns Err.
    pub fn from_ron_str(s: &str) -> Result<Self, ron::error::SpannedError> {
        ron::from_str(s)
    }
    pub fn load(path: &std::path::Path) -> Result<Self, Box<dyn std::error::Error>> {
        let s = std::fs::read_to_string(path)?;
        Ok(Self::from_ron_str(&s)?)
    }
}

// Serde view of Config for data/config.ron. Kept in sync with the struct
// above by a round-trip test in data tests (subagent: economy/data).
impl Serialize for Config {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut m = ser.serialize_map(None)?;
        m.serialize_entry("walk_speed", &self.walk_speed)?;
        m.serialize_entry("sprint_speed", &self.sprint_speed)?;
        m.serialize_entry("jump_height", &self.jump_height)?;
        m.serialize_entry("gravity", &self.gravity)?;
        m.serialize_entry("slide_duration", &self.slide_duration)?;
        m.serialize_entry("slide_boost", &self.slide_boost)?;
        m.serialize_entry("slide_jump_cap_mult", &self.slide_jump_cap_mult)?;
        m.serialize_entry("air_control", &self.air_control)?;
        m.serialize_entry("mantle_height", &self.mantle_height)?;
        m.serialize_entry("mantle_duration", &self.mantle_duration)?;
        m.serialize_entry("step_height", &self.step_height)?;
        m.serialize_entry("capsule_radius", &self.capsule_radius)?;
        m.serialize_entry("capsule_height", &self.capsule_height)?;
        m.serialize_entry("grapple_range", &self.grapple_range)?;
        m.serialize_entry("grapple_cooldown", &self.grapple_cooldown)?;
        m.serialize_entry("grapple_max_pull_time", &self.grapple_max_pull_time)?;
        m.serialize_entry("grapple_pull_speed", &self.grapple_pull_speed)?;
        m.serialize_entry("grapple_detach_dist", &self.grapple_detach_dist)?;
        m.serialize_entry("tick_rate", &self.tick_rate)?;
        m.serialize_entry("snapshot_rate_hz", &self.snapshot_rate_hz)?;
        m.serialize_entry("input_send_rate_hz", &self.input_send_rate_hz)?;
        m.serialize_entry("interp_delay_ms", &self.interp_delay_ms)?;
        m.serialize_entry("max_rewind_ms", &self.max_rewind_ms)?;
        m.serialize_entry("pending_cap", &self.pending_cap)?;
        m.serialize_entry("max_health", &self.max_health)?;
        m.serialize_entry("max_shield", &self.max_shield)?;
        m.serialize_entry("speed_hard_cap_mult", &self.speed_hard_cap_mult)?;
        m.serialize_entry("max_players", &self.max_players)?;
        m.serialize_entry("zone_shrink_interval_s", &self.zone_shrink_interval_s)?;
        m.serialize_entry("zone_start_radius", &self.zone_start_radius)?;
        m.serialize_entry("zone_end_radius", &self.zone_end_radius)?;
        m.serialize_entry("zone_damage_per_stage", &self.zone_damage_per_stage)?;
        m.serialize_entry("token_display_name", &self.token_display_name)?;
        m.end()
    }
}

impl<'de> Deserialize<'de> for Config {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        use serde::de::{Error as _, MapAccess, Visitor};
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Config;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("Config map (data/config.ron)")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Config, A::Error> {
                let d = Config::default();
                let (mut walk_speed, mut sprint_speed, mut jump_height, mut gravity) =
                    (d.walk_speed, d.sprint_speed, d.jump_height, d.gravity);
                let (mut slide_duration, mut slide_boost, mut slide_jump_cap_mult, mut air_control) = (
                    d.slide_duration,
                    d.slide_boost,
                    d.slide_jump_cap_mult,
                    d.air_control,
                );
                let (
                    mut mantle_height,
                    mut mantle_duration,
                    mut step_height,
                    mut capsule_radius,
                    mut capsule_height,
                ) = (
                    d.mantle_height,
                    d.mantle_duration,
                    d.step_height,
                    d.capsule_radius,
                    d.capsule_height,
                );
                let (
                    mut grapple_range,
                    mut grapple_cooldown,
                    mut grapple_max_pull_time,
                    mut grapple_pull_speed,
                    mut grapple_detach_dist,
                ) = (
                    d.grapple_range,
                    d.grapple_cooldown,
                    d.grapple_max_pull_time,
                    d.grapple_pull_speed,
                    d.grapple_detach_dist,
                );
                let (
                    mut tick_rate,
                    mut snapshot_rate_hz,
                    mut input_send_rate_hz,
                    mut interp_delay_ms,
                    mut max_rewind_ms,
                    mut pending_cap,
                ) = (
                    d.tick_rate,
                    d.snapshot_rate_hz,
                    d.input_send_rate_hz,
                    d.interp_delay_ms,
                    d.max_rewind_ms,
                    d.pending_cap,
                );
                let (mut max_health, mut max_shield, mut speed_hard_cap_mult, mut max_players) = (
                    d.max_health,
                    d.max_shield,
                    d.speed_hard_cap_mult,
                    d.max_players,
                );
                let (
                    mut zone_shrink_interval_s,
                    mut zone_start_radius,
                    mut zone_end_radius,
                    mut zone_damage_per_stage,
                ) = (
                    d.zone_shrink_interval_s,
                    d.zone_start_radius,
                    d.zone_end_radius,
                    d.zone_damage_per_stage,
                );
                let mut token_display_name = d.token_display_name.clone();
                while let Some(key) = m.next_key::<String>()? {
                    match key.as_str() {
                        "walk_speed" => walk_speed = m.next_value()?,
                        "sprint_speed" => sprint_speed = m.next_value()?,
                        "jump_height" => jump_height = m.next_value()?,
                        "gravity" => gravity = m.next_value()?,
                        "slide_duration" => slide_duration = m.next_value()?,
                        "slide_boost" => slide_boost = m.next_value()?,
                        "slide_jump_cap_mult" => slide_jump_cap_mult = m.next_value()?,
                        "air_control" => air_control = m.next_value()?,
                        "mantle_height" => mantle_height = m.next_value()?,
                        "mantle_duration" => mantle_duration = m.next_value()?,
                        "step_height" => step_height = m.next_value()?,
                        "capsule_radius" => capsule_radius = m.next_value()?,
                        "capsule_height" => capsule_height = m.next_value()?,
                        "grapple_range" => grapple_range = m.next_value()?,
                        "grapple_cooldown" => grapple_cooldown = m.next_value()?,
                        "grapple_max_pull_time" => grapple_max_pull_time = m.next_value()?,
                        "grapple_pull_speed" => grapple_pull_speed = m.next_value()?,
                        "grapple_detach_dist" => grapple_detach_dist = m.next_value()?,
                        "tick_rate" => tick_rate = m.next_value()?,
                        "snapshot_rate_hz" => snapshot_rate_hz = m.next_value()?,
                        "input_send_rate_hz" => input_send_rate_hz = m.next_value()?,
                        "interp_delay_ms" => interp_delay_ms = m.next_value()?,
                        "max_rewind_ms" => max_rewind_ms = m.next_value()?,
                        "pending_cap" => pending_cap = m.next_value()?,
                        "max_health" => max_health = m.next_value()?,
                        "max_shield" => max_shield = m.next_value()?,
                        "speed_hard_cap_mult" => speed_hard_cap_mult = m.next_value()?,
                        "max_players" => max_players = m.next_value()?,
                        "zone_shrink_interval_s" => zone_shrink_interval_s = m.next_value()?,
                        "zone_start_radius" => zone_start_radius = m.next_value()?,
                        "zone_end_radius" => zone_end_radius = m.next_value()?,
                        "zone_damage_per_stage" => zone_damage_per_stage = m.next_value()?,
                        "token_display_name" => token_display_name = m.next_value()?,
                        other => return Err(A::Error::unknown_field(other, &[])),
                    }
                }
                Ok(Config {
                    walk_speed,
                    sprint_speed,
                    jump_height,
                    gravity,
                    slide_duration,
                    slide_boost,
                    slide_jump_cap_mult,
                    air_control,
                    mantle_height,
                    mantle_duration,
                    step_height,
                    capsule_radius,
                    capsule_height,
                    grapple_range,
                    grapple_cooldown,
                    grapple_max_pull_time,
                    grapple_pull_speed,
                    grapple_detach_dist,
                    tick_rate,
                    snapshot_rate_hz,
                    input_send_rate_hz,
                    interp_delay_ms,
                    max_rewind_ms,
                    pending_cap,
                    max_health,
                    max_shield,
                    speed_hard_cap_mult,
                    max_players,
                    zone_shrink_interval_s,
                    zone_start_radius,
                    zone_end_radius,
                    zone_damage_per_stage,
                    token_display_name,
                })
            }
        }
        de.deserialize_map(V)
    }
}

/// Rendering quality preset (plan PERFORMANCE TARGET table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QualityPreset {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PresetTable {
    pub render_scale: f32,
    pub shadow_map_size: u32,
    pub shadow_cascades: u32,
    pub shadow_distance_m: f32,
    /// Linear-fog endpoints (metres): no fog before `fog_start_m`, fully
    /// fogged at `fog_end_m` (always < `view_distance_m`, so the horizon
    /// blends to fog colour before the far plane instead of clipping).
    pub fog_start_m: f32,
    pub fog_end_m: f32,
    pub max_texture_size: u32,
    pub view_distance_m: f32,
    pub dynamic_lights: u32,
    pub vfx_density: f32,
    pub voice_limit: u32,
}

pub fn quality_preset(p: QualityPreset) -> PresetTable {
    match p {
        // Shadow rows follow the plan table exactly (Low 1x1024/40m,
        // Medium 2x1024/80m, High 3x2048/150m); fog spans ~0.34-0.86 of
        // view distance on every preset.
        QualityPreset::Low => PresetTable {
            render_scale: 0.70,
            shadow_map_size: 1024,
            shadow_cascades: 1,
            shadow_distance_m: 40.0,
            fog_start_m: 50.0,
            fog_end_m: 130.0,
            max_texture_size: 512,
            view_distance_m: 150.0,
            dynamic_lights: 2,
            vfx_density: 0.5,
            voice_limit: 32,
        },
        QualityPreset::Medium => PresetTable {
            render_scale: 0.85,
            shadow_map_size: 1024,
            shadow_cascades: 2,
            shadow_distance_m: 80.0,
            fog_start_m: 85.0,
            fog_end_m: 215.0,
            max_texture_size: 1024,
            view_distance_m: 250.0,
            dynamic_lights: 4,
            vfx_density: 0.75,
            voice_limit: 64,
        },
        QualityPreset::High => PresetTable {
            render_scale: 1.0,
            shadow_map_size: 2048,
            shadow_cascades: 3,
            shadow_distance_m: 150.0,
            fog_start_m: 140.0,
            fog_end_m: 340.0,
            max_texture_size: 2048,
            view_distance_m: 400.0,
            dynamic_lights: 8,
            vfx_density: 1.0,
            voice_limit: 64,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ron_round_trip() {
        let c = Config::default();
        let s = ron::to_string(&c).unwrap();
        let back: Config = ron::from_str(&s).unwrap();
        assert_eq!(c, back);
    }
    #[test]
    fn preset_shadows_and_fog_match_plan() {
        // plan PERFORMANCE TARGET table: shadows + view distance.
        let (low, med, high) = (
            quality_preset(QualityPreset::Low),
            quality_preset(QualityPreset::Medium),
            quality_preset(QualityPreset::High),
        );
        assert_eq!(
            (
                low.shadow_cascades,
                low.shadow_map_size,
                low.shadow_distance_m
            ),
            (1, 1024, 40.0)
        );
        assert_eq!(
            (
                med.shadow_cascades,
                med.shadow_map_size,
                med.shadow_distance_m
            ),
            (2, 1024, 80.0)
        );
        assert_eq!(
            (
                high.shadow_cascades,
                high.shadow_map_size,
                high.shadow_distance_m
            ),
            (3, 2048, 150.0)
        );
        for t in [low, med, high] {
            assert!(t.fog_start_m > 0.0 && t.fog_start_m < t.fog_end_m);
            assert!(t.fog_end_m < t.view_distance_m);
            assert!(t.shadow_distance_m < t.view_distance_m);
        }
    }
    #[test]
    fn preset_full_table_matches_plan_values() {
        // Every field of every preset row, exact: render scale,
        // textures, fog endpoints, view distance, lights, vfx
        // density and voice limits (shadow rows already pinned in
        // preset_shadows_and_fog_match_plan above).
        let fields = |t: PresetTable| {
            (
                t.render_scale,
                t.shadow_map_size,
                t.shadow_cascades,
                t.shadow_distance_m,
                t.fog_start_m,
                t.fog_end_m,
                t.max_texture_size,
                t.view_distance_m,
                t.dynamic_lights,
                t.vfx_density,
                t.voice_limit,
            )
        };
        assert_eq!(
            fields(quality_preset(QualityPreset::Low)),
            (0.70, 1024, 1, 40.0, 50.0, 130.0, 512, 150.0, 2, 0.5, 32)
        );
        assert_eq!(
            fields(quality_preset(QualityPreset::Medium)),
            (0.85, 1024, 2, 80.0, 85.0, 215.0, 1024, 250.0, 4, 0.75, 64)
        );
        assert_eq!(
            fields(quality_preset(QualityPreset::High)),
            (1.0, 2048, 3, 150.0, 140.0, 340.0, 2048, 400.0, 8, 1.0, 64)
        );
    }
    #[test]
    fn jump_speed_matches_height() {
        let c = Config::default();
        let v = c.jump_speed();
        assert!((v * v / (2.0 * c.gravity) - c.jump_height).abs() < 1e-4);
    }
    #[test]
    fn derived_values_follow_config_fields() {
        // tick_dt is 1/tick_rate and jump_speed is sqrt(2*g*h) for
        // arbitrary field values, not just the defaults.
        let mut c = Config::default();
        assert_eq!(c.tick_dt(), 1.0 / 60.0);
        c.tick_rate = 30;
        assert_eq!(c.tick_dt(), 1.0 / 30.0);
        c.gravity = 10.0;
        c.jump_height = 5.0;
        assert_eq!(c.jump_speed(), 10.0);
    }
    #[test]
    fn missing_ron_fields_fall_back_to_defaults() {
        // The manual Deserialize impl seeds every field from
        // Config::default() and overwrites present ones, so "{}"
        // parses to all-defaults and a partial struct overrides only
        // the fields it names; empty input is still a parse error.
        assert_eq!(Config::from_ron_str("{}").unwrap(), Config::default());
        let partial = Config::from_ron_str("{\"walk_speed\": 9.0}").unwrap();
        assert_eq!(partial.walk_speed, 9.0);
        assert_eq!(partial.gravity, Config::default().gravity);
        assert_eq!(partial.zone_start_radius, 200.0);
        assert!(Config::from_ron_str("").is_err());
    }
}
