//! Combat resolution helpers. Server-authoritative; lag compensation in
//! `netcode::LagCompHistory`. Client predicts only cosmetic feedback.

use crate::data::WeaponDef;

/// One hitscan shot resolution on the server.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShotOutcome {
    pub hit_player: Option<u16>,
    pub damage: f32,
    pub headshot: bool,
    pub hit_point: glam::Vec3,
}

/// Apply damage: shield first, then health. Returns (dealt, killed).
pub fn apply_damage(health: f32, shield: f32, dmg: f32) -> (f32, f32, bool) {
    let mut s = shield.max(0.0);
    let mut h = health.max(0.0);
    let to_shield = s.min(dmg);
    s -= to_shield;
    h -= dmg - to_shield;
    h = h.max(0.0);
    (h, s, h <= 0.0)
}

pub fn weapon_damage(w: &WeaponDef, headshot: bool, _dist_m: f32) -> f32 {
    // ASSUMPTION: flat damage falloff curve lives in WeaponDef later;
    // v1 = base damage (headshot multiplier) per pellet.
    w.damage * if headshot { w.headshot_mult } else { 1.0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shield_absorbs_first() {
        let (h, s, dead) = apply_damage(100.0, 50.0, 70.0);
        assert_eq!((h, s, dead), (80.0, 0.0, false));
        let (_, _, dead2) = apply_damage(10.0, 0.0, 25.0);
        assert!(dead2);
    }
}
