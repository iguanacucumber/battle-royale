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

/// Fraction of `range_m` up to (and including) which damage is full.
pub const FALLOFF_FULL_FRACTION: f32 = 0.40;
/// Damage multiplier at exactly `range_m` (linearly interpolated from full
/// damage at [`FALLOFF_FULL_FRACTION`] of range down to this at range).
pub const FALLOFF_MIN_FRACTION: f32 = 0.50;

/// Damage of ONE pellet at distance `dist_m` (headshot multiplier applied).
///
/// `WeaponDef` is frozen (no falloff fields), so the curve is derived from
/// `range_m` only:
/// - `dist <= 0.40 * range_m`: full base damage,
/// - `0.40 * range < dist <= range`: linear falloff from 1.0x at 40% of
///   range to [`FALLOFF_MIN_FRACTION`] (0.5x) at full range,
/// - `dist > range_m`: 0 (out of range — the shot cannot connect).
///
/// Negative distances clamp to 0 (full damage). A non-positive `range_m`
/// is a broken weapon row and deals 0 rather than guessing. For total
/// shot damage across pellets, use [`shot_damage`].
pub fn damage_at(w: &WeaponDef, dist_m: f32, headshot: bool) -> f32 {
    if w.range_m <= 0.0 || w.range_m.is_nan() {
        return 0.0;
    }
    let dist = dist_m.max(0.0);
    if dist > w.range_m {
        return 0.0;
    }
    let mult = if dist <= FALLOFF_FULL_FRACTION * w.range_m {
        1.0
    } else {
        let t = (dist - FALLOFF_FULL_FRACTION * w.range_m)
            / ((1.0 - FALLOFF_FULL_FRACTION) * w.range_m);
        1.0 - t * (1.0 - FALLOFF_MIN_FRACTION)
    };
    w.damage * mult * if headshot { w.headshot_mult } else { 1.0 }
}

/// Total damage of a whole shot at `dist_m`: [`damage_at`] per pellet times
/// `pellets` (e.g. the Scattergun's 8 pellets). Zero-pellet rows deal 0.
pub fn shot_damage(w: &WeaponDef, dist_m: f32, headshot: bool) -> f32 {
    damage_at(w, dist_m, headshot) * w.pellets as f32
}

pub fn weapon_damage(w: &WeaponDef, headshot: bool, dist_m: f32) -> f32 {
    // Now distance-aware: delegates to the shared falloff curve above
    // (per-pellet; multiply by pellets via `shot_damage` for multi-pellet).
    damage_at(w, dist_m, headshot)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rifle() -> WeaponDef {
        // range 200: full to 80 m, 50% at 200 m.
        WeaponDef::default()
    }

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn shield_absorbs_first() {
        let (h, s, dead) = apply_damage(100.0, 50.0, 70.0);
        assert_eq!((h, s, dead), (80.0, 0.0, false));
        let (_, _, dead2) = apply_damage(10.0, 0.0, 25.0);
        assert!(dead2);
    }

    #[test]
    fn falloff_full_until_40_percent() {
        let w = rifle();
        assert!(approx(damage_at(&w, 0.0, false), 25.0));
        assert!(approx(damage_at(&w, 40.0, false), 25.0));
        assert!(approx(damage_at(&w, 80.0, false), 25.0), "at exactly 40%");
        // Negative distance clamps to point-blank.
        assert!(approx(damage_at(&w, -5.0, false), 25.0));
    }

    #[test]
    fn falloff_linear_to_half_at_range() {
        let w = rifle(); // range 200
                         // 140 m = 70%: t = (0.7-0.4)/0.6 = 0.5 -> mult 0.75 -> 18.75.
        assert!(approx(damage_at(&w, 140.0, false), 18.75), "mid-falloff");
        // At exactly range: 50%.
        assert!(approx(damage_at(&w, 200.0, false), 12.5), "at range");
        // Monotone non-increasing across the falloff band.
        let mut prev = f32::MAX;
        for d in [80.0, 110.0, 140.0, 170.0, 200.0] {
            let dmg = damage_at(&w, d, false);
            assert!(dmg <= prev, "monotone at {d}m: {dmg} <= {prev}");
            prev = dmg;
        }
    }

    #[test]
    fn falloff_zero_beyond_range() {
        let w = rifle();
        assert_eq!(damage_at(&w, 200.1, false), 0.0);
        assert_eq!(damage_at(&w, 10_000.0, false), 0.0);
        assert_eq!(shot_damage(&w, 10_000.0, true), 0.0);
    }

    #[test]
    fn headshot_scales_through_falloff() {
        let w = rifle(); // headshot x2.0
        assert!(approx(damage_at(&w, 0.0, true), 50.0));
        assert!(approx(damage_at(&w, 200.0, true), 25.0));
    }

    #[test]
    fn pellet_total_helper() {
        let mut sg = rifle();
        sg.damage = 9.0;
        sg.headshot_mult = 1.5;
        sg.range_m = 60.0;
        sg.pellets = 8;
        // Point blank: 9 * 8 = 72; headshot 108.
        assert!(approx(shot_damage(&sg, 0.0, false), 72.0));
        assert!(approx(shot_damage(&sg, 0.0, true), 108.0));
        // At range (60 m): per-pellet halved, total 36.
        assert!(approx(damage_at(&sg, 60.0, false), 4.5));
        assert!(approx(shot_damage(&sg, 60.0, false), 36.0));
        // Single-pellet weapons: total == per-pellet.
        let w = rifle();
        assert!(approx(
            shot_damage(&w, 140.0, false),
            damage_at(&w, 140.0, false)
        ));
        // Zero pellets: no damage.
        sg.pellets = 0;
        assert_eq!(shot_damage(&sg, 0.0, false), 0.0);
    }

    #[test]
    fn degenerate_range_deals_zero() {
        let mut w = rifle();
        w.range_m = 0.0;
        assert_eq!(damage_at(&w, 0.0, false), 0.0);
        w.range_m = -10.0;
        assert_eq!(damage_at(&w, 0.0, false), 0.0);
    }

    #[test]
    fn weapon_damage_delegates_to_falloff() {
        let w = rifle();
        assert!(approx(weapon_damage(&w, false, 0.0), 25.0));
        assert!(approx(weapon_damage(&w, false, 200.0), 12.5));
        assert_eq!(weapon_damage(&w, false, 201.0), 0.0);
    }
}
