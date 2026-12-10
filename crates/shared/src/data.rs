//! Data-driven definitions: weapons table, skins, shop rotation.
//! Adding a skin/weapon = adding one RON row, no code change (plan ECONOMY).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rarity {
    Common,
    Rare,
    Epic,
    Legendary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeaponDef {
    pub id: String,
    pub name: String,
    pub damage: f32,
    pub headshot_mult: f32,
    pub fire_interval_s: f32,
    pub mag_size: u32,
    pub reload_s: f32,
    pub range_m: f32,
    pub pellets: u32,
    pub automatic: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkinDef {
    pub id: String,
    pub name: String,
    /// Original-archetype designs only (ninja/mecha/magical-girl/...).
    /// No copyrighted characters. `licensed` reserved for future collabs.
    pub archetype: String,
    pub rarity: Rarity,
    pub price_tokens: u64,
    /// Downloaded model ref (see assets/MANIFEST.csv). PLACEHOLDER_* until sourced.
    pub mesh_ref: String,
    pub palette_index: u8,
    pub atlas_index: u16,
    pub licensed: bool,
    pub license_ref: String,
}

impl Default for WeaponDef {
    fn default() -> Self {
        Self {
            id: "rifle".into(),
            name: "Rifle".into(),
            damage: 25.0,
            headshot_mult: 2.0,
            fire_interval_s: 0.12,
            mag_size: 30,
            reload_s: 1.6,
            range_m: 200.0,
            pellets: 1,
            automatic: true,
        }
    }
}

/// Deterministic daily shop: 6 slots from server-clock day number.
/// Pure function of (unix_day, catalog len) — server and tests agree.
pub fn daily_shop(day: u64, catalog_len: usize) -> Vec<usize> {
    if catalog_len == 0 {
        return Vec::new();
    }
    let mut seed = day
        .wrapping_mul(0x9E3779B97F4A7C15)
        .wrapping_add(0x12345678);
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut picks: Vec<usize> = Vec::new();
    let slots = 6usize.min(catalog_len);
    while picks.len() < slots {
        let i = (next() % catalog_len as u64) as usize;
        if !picks.contains(&i) {
            picks.push(i);
        }
    }
    picks
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shop_deterministic_and_six_unique() {
        assert_eq!(daily_shop(123, 20), daily_shop(123, 20));
        let s = daily_shop(123, 20);
        assert_eq!(s.len(), 6);
        let mut dedup = s.clone();
        dedup.sort();
        dedup.dedup();
        assert_eq!(dedup.len(), 6);
        assert_ne!(daily_shop(124, 20), s); // usually; deterministic for this seed pair
    }
}
