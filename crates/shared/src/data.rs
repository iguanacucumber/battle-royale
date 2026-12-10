//! Data-driven definitions: weapons table, skins, shop rotation, economy.
//! Adding a skin/weapon = adding one RON row, no code change (plan ECONOMY).
//!
//! Economy rule (plan): the server is authoritative for currency, inventory
//! and shop. Clients only *request* a purchase; [`Store::purchase`] validates
//! server-side (skin exists in the supplied catalog, not already owned,
//! balance >= price) and deducts atomically — a rejected purchase never
//! deducts tokens and never grants the skin.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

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

/// Definitive `data/weapons.ron` loader. The file is a bare RON list of
/// `WeaponDef`s; callers read the file (server at startup, tests here) and
/// pass its contents. Error type is RON's spanned error — never guessed at.
pub fn load_weapons_ron(s: &str) -> Result<Vec<WeaponDef>, ron::error::SpannedError> {
    ron::from_str(s)
}

/// `data/skins.ron` counterpart of [`load_weapons_ron`].
pub fn load_skins_ron(s: &str) -> Result<Vec<SkinDef>, ron::error::SpannedError> {
    ron::from_str(s)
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

/// Today's shop as cloned [`SkinDef`]s, in slot order (slot 0..6).
/// `day` is the Unix day number (`unix_secs / 86400`, computed by the
/// server clock) — the same value [`daily_shop`] expects, so the shop is
/// identical for every caller on a given day. Pure function of (day, skins).
pub fn shop_for_day(day: u64, skins: &[SkinDef]) -> Vec<SkinDef> {
    daily_shop(day, skins.len())
        .into_iter()
        .map(|i| skins[i].clone())
        .collect()
}

// ---------------------------------------------------------------------------
// Economy: match rewards
// ---------------------------------------------------------------------------

/// Tokens for merely completing (not abandoning) a match.
pub const MATCH_COMPLETION_TOKENS: u64 = 50;
/// Tokens per kill in a completed match.
pub const MATCH_KILL_TOKENS: u64 = 25;

/// Tokens earned for one match. Documented formula:
///
/// ```text
/// completed == false  -> 0                      (abandoning earns nothing,
///                                                so quit-farming is pointless)
/// completed == true   -> MATCH_COMPLETION_TOKENS (50)
///                      + MATCH_KILL_TOKENS (25) * kills
///                      + placement_bonus(placement)
/// placement_bonus: 1st = 200, 2nd-3rd = 100, 4th-5th = 50, 6th-10th = 25,
///                  anything else (incl. 0 = unknown) = 0
/// ```
///
/// `placement` is 1-indexed (1 = winner). Arithmetic saturates so absurd
/// kill counts cannot overflow into a small payout.
pub fn match_reward(kills: u32, placement: u32, completed: bool) -> u64 {
    if !completed {
        return 0;
    }
    let placement_bonus = match placement {
        1 => 200,
        2 | 3 => 100,
        4 | 5 => 50,
        6..=10 => 25,
        _ => 0,
    };
    MATCH_COMPLETION_TOKENS
        .saturating_add(MATCH_KILL_TOKENS.saturating_mul(u64::from(kills)))
        .saturating_add(placement_bonus)
}

// ---------------------------------------------------------------------------
// Economy: wallet / inventory / purchase store
// ---------------------------------------------------------------------------

/// Outcome of a successful purchase. `day_unix` echoes the audit day the
/// caller passed to [`Store::purchase`] (Unix day number; see [`Store`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurchaseOutcome {
    pub skin_id: String,
    pub price_tokens: u64,
    pub remaining_balance: u64,
    pub day_unix: u64,
}

/// Server-side wallet + inventory. Implemented by an in-memory store here
/// (tests/dev) and a SQLite store in the server crate (`store.rs`).
///
/// `day_unix` parameters are Unix *day numbers* (`unix_secs / 86400` on the
/// server clock), recorded for audit instead of any wall clock inside the
/// trait — implementations must stay deterministic w.r.t. their inputs.
///
/// Purchase contract — every impl must, atomically:
/// 1. reject a `skin_id` absent from `catalog` ("unknown skin"),
/// 2. reject a skin the player already owns ("already owned"),
/// 3. reject when `balance(player) < skin.price_tokens`
///    ("insufficient funds") *without deducting anything*,
/// 4. otherwise deduct exactly `price_tokens`, record ownership, append an
///    audit transaction, and return [`PurchaseOutcome`].
///
/// `catalog` is the server-trusted purchasable set for this call, passed
/// in (not held by the store) so `open(path)` persistence stores stay
/// catalog-free: [`purchase_skin`] passes the full catalog, while
/// [`buy_from_shop`] passes only today's shop — which is precisely what
/// restricts shop buys to today's slots. The price charged is always
/// `SkinDef::price_tokens` from this slice, never client input.
pub trait Store: Send {
    /// Token balance; unknown players have 0.
    fn balance(&self, player: &str) -> u64;
    /// Credit `amount` tokens server-side. `reason` is an audit tag
    /// (e.g. `"match_reward"`, `"daily_challenge"`); `day_unix` is the
    /// Unix day number for the audit log. Implementations may ignore the
    /// audit fields only if they keep no log at all (in-memory does).
    fn grant(
        &mut self,
        player: &str,
        amount: u64,
        reason: &str,
        day_unix: u64,
    ) -> Result<(), String>;
    /// Owned skin ids, sorted for determinism.
    fn owned(&self, player: &str) -> Vec<String>;
    /// Validate + deduct + grant ownership atomically (fixed token cost
    /// from `catalog`). See the trait-level contract above.
    fn purchase(
        &mut self,
        player: &str,
        skin_id: &str,
        day_unix: u64,
        catalog: &[SkinDef],
    ) -> Result<PurchaseOutcome, String>;
}

/// Buy any catalog skin by id (full-catalog validation). The server calls
/// this — never the client — after resolving the request against its own
/// `data/skins.ron` catalog.
pub fn purchase_skin<S: Store + ?Sized>(
    store: &mut S,
    player: &str,
    skin_id: &str,
    day_unix: u64,
    catalog: &[SkinDef],
) -> Result<PurchaseOutcome, String> {
    store.purchase(player, skin_id, day_unix, catalog)
}

/// Buy the skin in today's shop `slot` (0-based, < 6). Restricted to
/// today's slots by construction: the skin is resolved from
/// `shop_for_day(day, skins)` and the purchase validates against that
/// shop slice only, so an off-shop skin id can never be bought through
/// this path, and a stale slot from a previous day buys nothing today.
/// `day` is the Unix day number (rotation day and audit day coincide).
pub fn buy_from_shop<S: Store + ?Sized>(
    store: &mut S,
    player: &str,
    slot: usize,
    day: u64,
    skins: &[SkinDef],
) -> Result<PurchaseOutcome, String> {
    let shop = shop_for_day(day, skins);
    let skin = shop
        .get(slot)
        .ok_or_else(|| format!("shop slot {slot} out of range ({} slots)", shop.len()))?;
    store.purchase(player, &skin.id.clone(), day, &shop)
}

/// HashMap wallet/inventory. No persistence, no audit log — for tests and
/// dev; production uses the server crate's SQLite [`Store`] impl.
#[derive(Debug, Default)]
pub struct InMemoryStore {
    balances: HashMap<String, u64>,
    owned: HashMap<String, HashSet<String>>,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Store for InMemoryStore {
    fn balance(&self, player: &str) -> u64 {
        self.balances.get(player).copied().unwrap_or(0)
    }

    fn grant(
        &mut self,
        player: &str,
        amount: u64,
        _reason: &str,
        _day_unix: u64,
    ) -> Result<(), String> {
        let bal = self.balances.entry(player.to_string()).or_insert(0);
        *bal = bal.saturating_add(amount);
        Ok(())
    }

    fn owned(&self, player: &str) -> Vec<String> {
        let mut v: Vec<String> = self
            .owned
            .get(player)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        v.sort();
        v
    }

    fn purchase(
        &mut self,
        player: &str,
        skin_id: &str,
        day_unix: u64,
        catalog: &[SkinDef],
    ) -> Result<PurchaseOutcome, String> {
        let skin = catalog
            .iter()
            .find(|s| s.id == skin_id)
            .ok_or_else(|| format!("unknown skin: {skin_id}"))?;
        if self
            .owned
            .get(player)
            .is_some_and(|set| set.contains(skin_id))
        {
            return Err(format!("already owned: {skin_id}"));
        }
        let balance = self.balance(player);
        if balance < skin.price_tokens {
            return Err(format!(
                "insufficient funds: have {balance}, need {}",
                skin.price_tokens
            ));
        }
        let remaining = balance - skin.price_tokens;
        self.balances.insert(player.to_string(), remaining);
        self.owned
            .entry(player.to_string())
            .or_default()
            .insert(skin_id.to_string());
        Ok(PurchaseOutcome {
            skin_id: skin_id.to_string(),
            price_tokens: skin.price_tokens,
            remaining_balance: remaining,
            day_unix,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn test_skin(id: &str, price_tokens: u64) -> SkinDef {
        SkinDef {
            id: id.into(),
            name: id.into(),
            archetype: "test".into(),
            rarity: Rarity::Common,
            price_tokens,
            mesh_ref: "PLACEHOLDER_test".into(),
            palette_index: 0,
            atlas_index: 0,
            licensed: false,
            license_ref: String::new(),
        }
    }

    fn data_file(name: &str) -> String {
        let path: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../data")
            .join(name);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
    }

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

    #[test]
    fn weapons_ron_loads_real_file() {
        let weapons = load_weapons_ron(&data_file("weapons.ron")).expect("weapons.ron parses");
        assert!(
            weapons.len() >= 4,
            "expected >=4 weapons, got {}",
            weapons.len()
        );
        let mut ids = HashSet::new();
        for w in &weapons {
            assert!(!w.id.is_empty() && !w.name.is_empty(), "weapon id/name");
            assert!(ids.insert(w.id.clone()), "duplicate weapon id {}", w.id);
            assert!(w.damage > 0.0, "{} damage", w.id);
            assert!(w.range_m > 0.0, "{} range", w.id);
            assert!(w.pellets >= 1, "{} pellets", w.id);
            assert!(w.mag_size >= 1, "{} mag", w.id);
            assert!(w.fire_interval_s > 0.0, "{} interval", w.id);
        }
    }

    #[test]
    fn skins_ron_loads_real_file() {
        let skins = load_skins_ron(&data_file("skins.ron")).expect("skins.ron parses");
        assert!(skins.len() >= 6, "expected >=6 skins, got {}", skins.len());
        let mut ids = HashSet::new();
        for s in &skins {
            assert!(!s.id.is_empty() && !s.name.is_empty(), "skin id/name");
            assert!(ids.insert(s.id.clone()), "duplicate skin id {}", s.id);
            // Rarity is a closed enum (Common/Rare/Epic/Legendary): parsing
            // `data/skins.ron` already proves the value is a valid rarity;
            // match it exhaustively so a new tier must be handled here.
            match s.rarity {
                Rarity::Common | Rarity::Rare | Rarity::Epic | Rarity::Legendary => {}
            }
            // price_tokens is u64, so >= 0 by type; assert the row is sane
            // instead of the vacuous comparison.
            assert!(!s.mesh_ref.is_empty(), "{} mesh_ref", s.id);
            if s.licensed {
                assert!(!s.license_ref.is_empty(), "{} licensed w/o ref", s.id);
            }
        }
    }

    #[test]
    fn ron_loaders_reject_garbage() {
        assert!(load_weapons_ron("not ron [").is_err());
        assert!(load_skins_ron("not ron [").is_err());
        assert!(load_weapons_ron("").is_err());
    }

    #[test]
    fn shop_for_day_clones_todays_slots() {
        let catalog: Vec<SkinDef> = (0..10).map(|i| test_skin(&format!("s{i}"), 100)).collect();
        let shop = shop_for_day(42, &catalog);
        assert_eq!(shop.len(), 6);
        assert_eq!(shop, shop_for_day(42, &catalog));
        let ids: HashSet<&str> = shop.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids.len(), 6, "shop slots unique");
        for s in &shop {
            assert!(catalog.contains(s), "shop entries come from catalog");
        }
        assert!(shop_for_day(42, &[]).is_empty());
        assert_eq!(shop_for_day(42, &catalog[..3]).len(), 3);
    }

    #[test]
    fn match_reward_formula() {
        // Abandoned matches pay nothing, whatever happened in them.
        assert_eq!(match_reward(9, 1, false), 0);
        assert_eq!(match_reward(0, 20, false), 0);
        // Completion only: 50.
        assert_eq!(match_reward(0, 20, true), 50);
        // 50 + 3*25 kills + 200 win = 325.
        assert_eq!(match_reward(3, 1, true), 325);
        // 50 + 0 + 100 (2nd) = 150; 50 + 25 (1 kill) + 50 (4th) = 125.
        assert_eq!(match_reward(0, 2, true), 150);
        assert_eq!(match_reward(1, 4, true), 125);
        // 50 + 2*25 + 25 (7th) = 125; 11th+ and unknown placement: no bonus.
        assert_eq!(match_reward(2, 7, true), 125);
        assert_eq!(match_reward(2, 11, true), 100);
        assert_eq!(match_reward(2, 0, true), 100);
        // Absurd kill counts: saturating math, no wrap (25 * u32::MAX fits
        // comfortably in u64; check the exact total).
        assert_eq!(
            match_reward(u32::MAX, 1, true),
            50 + 25 * u64::from(u32::MAX) + 200
        );
    }

    #[test]
    fn grant_and_balance() {
        let mut store = InMemoryStore::new();
        assert_eq!(store.balance("nobody"), 0);
        store.grant("p1", 300, "match_reward", 19_800).unwrap();
        store.grant("p1", 25, "match_reward", 19_800).unwrap();
        assert_eq!(store.balance("p1"), 325);
        assert_eq!(store.balance("p2"), 0);
        assert!(store.owned("nobody").is_empty());
    }

    #[test]
    fn purchase_success_deducts_and_owns() {
        let catalog = vec![test_skin("a", 300), test_skin("b", 100)];
        let mut store = InMemoryStore::new();
        store.grant("p1", 500, "grant", 1).unwrap();
        let out = purchase_skin(&mut store, "p1", "b", 7, &catalog).unwrap();
        assert_eq!(out.skin_id, "b");
        assert_eq!(out.price_tokens, 100);
        assert_eq!(out.remaining_balance, 400);
        assert_eq!(out.day_unix, 7);
        assert_eq!(store.balance("p1"), 400);
        assert_eq!(store.owned("p1"), vec!["b".to_string()]);
    }

    #[test]
    fn purchase_exact_balance_and_free_skin() {
        let catalog = vec![test_skin("free", 0), test_skin("a", 300)];
        let mut store = InMemoryStore::new();
        // Free skin with zero balance succeeds.
        purchase_skin(&mut store, "p1", "free", 1, &catalog).unwrap();
        store.grant("p1", 300, "grant", 1).unwrap();
        purchase_skin(&mut store, "p1", "a", 1, &catalog).unwrap();
        assert_eq!(store.balance("p1"), 0);
    }

    #[test]
    fn double_purchase_rejected_without_double_deduct() {
        let catalog = vec![test_skin("a", 300)];
        let mut store = InMemoryStore::new();
        store.grant("p1", 1000, "grant", 1).unwrap();
        purchase_skin(&mut store, "p1", "a", 1, &catalog).unwrap();
        let err = purchase_skin(&mut store, "p1", "a", 2, &catalog).unwrap_err();
        assert!(err.contains("already owned"), "{err}");
        assert_eq!(store.balance("p1"), 700, "no second deduction");
        assert_eq!(store.owned("p1"), vec!["a".to_string()]);
    }

    #[test]
    fn insufficient_funds_rejected_without_deduct() {
        let catalog = vec![test_skin("a", 300)];
        let mut store = InMemoryStore::new();
        store.grant("p1", 299, "grant", 1).unwrap();
        let err = purchase_skin(&mut store, "p1", "a", 1, &catalog).unwrap_err();
        assert!(err.contains("insufficient funds"), "{err}");
        assert_eq!(store.balance("p1"), 299, "balance untouched");
        assert!(store.owned("p1").is_empty(), "not granted");
    }

    #[test]
    fn unknown_skin_rejected_without_deduct() {
        let catalog = vec![test_skin("a", 10)];
        let mut store = InMemoryStore::new();
        store.grant("p1", 1000, "grant", 1).unwrap();
        let err = purchase_skin(&mut store, "p1", "nope", 1, &catalog).unwrap_err();
        assert!(err.contains("unknown skin"), "{err}");
        assert_eq!(store.balance("p1"), 1000);
    }

    #[test]
    fn buy_from_shop_restricts_to_today() {
        let catalog: Vec<SkinDef> = (0..10).map(|i| test_skin(&format!("s{i}"), 100)).collect();
        let day = 1234;
        let shop = shop_for_day(day, &catalog);
        let off_shop = catalog.iter().find(|s| !shop.contains(s)).unwrap();
        let mut store = InMemoryStore::new();
        store.grant("p1", 10_000, "grant", day).unwrap();

        // Valid slot buys exactly that shop entry.
        let out = buy_from_shop(&mut store, "p1", 0, day, &catalog).unwrap();
        assert_eq!(out.skin_id, shop[0].id);
        assert_eq!(store.balance("p1"), 9_900);

        // Same slot again: already owned, no double-deduct.
        assert!(buy_from_shop(&mut store, "p1", 0, day, &catalog).is_err());
        assert_eq!(store.balance("p1"), 9_900);

        // Out-of-range slot rejected, balance untouched.
        let err = buy_from_shop(&mut store, "p1", 6, day, &catalog).unwrap_err();
        assert!(err.contains("out of range"), "{err}");
        assert_eq!(store.balance("p1"), 9_900);

        // An off-shop skin cannot be bought against today's shop slice
        // even though it exists in the full catalog (buy_from_shop passes
        // only the shop slice as the purchasable set).
        let err = store.purchase("p1", &off_shop.id, day, &shop).unwrap_err();
        assert!(err.contains("unknown skin"), "{err}");
        assert_eq!(store.balance("p1"), 9_900);
        // ...but the same skin *can* be bought via the full catalog path.
        purchase_skin(&mut store, "p1", &off_shop.id, day, &catalog).unwrap();
    }

    #[test]
    fn owned_is_sorted() {
        let catalog = vec![test_skin("zeta", 0), test_skin("alpha", 0)];
        let mut store = InMemoryStore::new();
        purchase_skin(&mut store, "p1", "zeta", 1, &catalog).unwrap();
        purchase_skin(&mut store, "p1", "alpha", 1, &catalog).unwrap();
        assert_eq!(
            store.owned("p1"),
            vec!["alpha".to_string(), "zeta".to_string()]
        );
    }
}
