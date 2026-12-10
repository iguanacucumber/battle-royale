//! Battle-royale zone: shrinks every 90 s, damage grows per stage.
//! Server-authoritative; client renders the wall it is told about.

use crate::config::Config;
use glam::Vec3;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ZoneState {
    pub center: Vec3,
    pub current_radius: f32,
    pub target_radius: f32,
    pub stage: u32,
    pub timer_s: f32,
    /// seconds spent shrinking this stage (for smooth interpolation client-side)
    pub shrink_progress: f32,
}

impl ZoneState {
    pub fn new(cfg: &Config, center: Vec3) -> Self {
        Self {
            center,
            current_radius: cfg.zone_start_radius,
            target_radius: cfg.zone_start_radius,
            stage: 0,
            timer_s: 0.0,
            shrink_progress: 0.0,
        }
    }
    /// Advance one tick. Radius shrinks linearly to the next target over
    /// half the interval, then waits (simple, readable v1 curve).
    pub fn update(&mut self, dt: f32, cfg: &Config) {
        self.timer_s += dt;
        let interval = cfg.zone_shrink_interval_s.max(0.01);
        if self.timer_s >= interval {
            self.timer_s -= interval;
            self.stage += 1;
            let frac = 0.75f32.powi(self.stage as i32);
            self.target_radius = (cfg.zone_start_radius * frac).max(cfg.zone_end_radius);
            self.shrink_progress = 0.0;
        }
        if self.current_radius > self.target_radius {
            let shrink_time = interval * 0.5;
            self.shrink_progress = (self.shrink_progress + dt / shrink_time).min(1.0);
            let from = self.prev_radius(cfg);
            self.current_radius = from + (self.target_radius - from) * self.shrink_progress;
        }
    }
    fn prev_radius(&self, cfg: &Config) -> f32 {
        let frac = 0.75f32.powi((self.stage.max(1) - 1) as i32);
        (cfg.zone_start_radius * frac).max(cfg.zone_end_radius)
    }
    pub fn damage_per_second(&self, cfg: &Config) -> f32 {
        cfg.zone_damage_per_stage * (1.0 + self.stage as f32)
    }
    pub fn is_outside(&self, pos: Vec3) -> bool {
        let d = Vec3::new(pos.x - self.center.x, 0.0, pos.z - self.center.z).length();
        d > self.current_radius
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zone_shrinks_after_interval() {
        let cfg = Config::default();
        let mut z = ZoneState::new(&cfg, Vec3::ZERO);
        for _ in 0..(91 * 60) {
            z.update(1.0 / 60.0, &cfg);
        }
        assert_eq!(z.stage, 1);
        assert!(z.current_radius < cfg.zone_start_radius);
        assert!(z.current_radius >= z.target_radius);
    }
}
