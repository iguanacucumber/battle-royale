//! SQLite [`Store`] implementation (plan ECONOMY: server-side persistence
//! behind the shared trait — the store can be swapped, the trait cannot).
//!
//! Schema:
//! - `players(player TEXT PK, tokens INTEGER NOT NULL DEFAULT 0)`
//! - `owned(player TEXT, skin_id TEXT, PK(player, skin_id))`
//! - `transactions(id INTEGER PK AUTOINCREMENT, player TEXT, kind TEXT,
//!   amount INTEGER, skin_id TEXT NULL, reason TEXT, day_unix INTEGER)`
//!   — append-only audit: rows are only ever INSERTed (grant: `+amount`,
//!   purchase: `-price`), never updated or deleted.
//!
//! Wiring (server `main.rs`, owned by the server agent — one line after
//! constructing app state, then call e.g. `grant`/`purchase_skin`):
//! ```ignore
//! let store = SqliteStore::open("battle-royale.db")?;
//! ```
//! and keep the `SqliteStore` in the server's state resource. The bin does
//! not use this module yet; it is exposed via `lib.rs` (`pub mod store;`)
//! so `cargo check -p server` compiles it today.
//!
//! Atomicity: the store owns one connection behind `&mut self`, and every
//! mutating op runs in a single `IMMEDIATE` transaction, so the
//! exists / not-owned / sufficient-balance checks and the deduction commit
//! or roll back together. `day_unix` audit values come from the caller
//! (server clock, Unix day number) — no wall clock in the trait.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use shared::data::{PurchaseOutcome, SkinDef, Store};
use std::path::Path;

pub struct SqliteStore {
    conn: Connection,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS players (
    player TEXT PRIMARY KEY,
    tokens INTEGER NOT NULL DEFAULT 0 CHECK (tokens >= 0)
);
CREATE TABLE IF NOT EXISTS owned (
    player TEXT NOT NULL,
    skin_id TEXT NOT NULL,
    PRIMARY KEY (player, skin_id)
);
CREATE TABLE IF NOT EXISTS transactions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    player TEXT NOT NULL,
    kind TEXT NOT NULL,
    amount INTEGER NOT NULL,
    skin_id TEXT,
    reason TEXT NOT NULL,
    day_unix INTEGER NOT NULL
);
";

fn db_err(ctx: &str, e: rusqlite::Error) -> String {
    format!("{ctx}: {e}")
}

impl SqliteStore {
    /// Open (creating if needed) the SQLite file at `path` and install the
    /// schema. The catalog is deliberately not stored: callers pass the
    /// server-trusted `&[SkinDef]` to each purchase (see `shared::Store`).
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| db_err("open sqlite", e))?;
        Self::init(conn)
    }

    /// In-memory database (tests/dev); same schema and code paths.
    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| db_err("open sqlite :memory:", e))?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, String> {
        conn.execute_batch(SCHEMA)
            .map_err(|e| db_err("install schema", e))?;
        Ok(Self { conn })
    }

    /// Total audit rows (grants + purchases). Audit/tests only — the
    /// append-only log itself is never exposed mutably.
    pub fn transaction_count(&self) -> Result<i64, String> {
        self.conn
            .query_row("SELECT COUNT(*) FROM transactions", [], |r| r.get(0))
            .map_err(|e| db_err("count transactions", e))
    }
}

/// `INSERT OR IGNORE` the player row and return its current balance.
/// Must be called inside an open transaction.
fn ensure_player_tx(tx: &rusqlite::Transaction, player: &str) -> Result<i64, String> {
    tx.execute(
        "INSERT OR IGNORE INTO players(player, tokens) VALUES (?1, 0)",
        params![player],
    )
    .map_err(|e| db_err("ensure player", e))?;
    let tokens: i64 = tx
        .query_row(
            "SELECT tokens FROM players WHERE player = ?1",
            params![player],
            |r| r.get(0),
        )
        .map_err(|e| db_err("read balance", e))?;
    Ok(tokens)
}

fn to_i64(u: u64, what: &str) -> Result<i64, String> {
    i64::try_from(u).map_err(|_| format!("{what} out of range: {u}"))
}

impl Store for SqliteStore {
    fn balance(&self, player: &str) -> u64 {
        let tokens: Option<i64> = self
            .conn
            .query_row(
                "SELECT tokens FROM players WHERE player = ?1",
                params![player],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        u64::try_from(tokens.unwrap_or(0)).unwrap_or(0)
    }

    fn grant(
        &mut self,
        player: &str,
        amount: u64,
        reason: &str,
        day_unix: u64,
    ) -> Result<(), String> {
        let amount_i = to_i64(amount, "grant amount")?;
        let day_i = to_i64(day_unix, "day_unix")?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| db_err("begin grant", e))?;
        let balance = ensure_player_tx(&tx, player)?;
        let new_balance = balance
            .checked_add(amount_i)
            .ok_or_else(|| "balance overflow".to_string())?;
        tx.execute(
            "UPDATE players SET tokens = ?1 WHERE player = ?2",
            params![new_balance, player],
        )
        .map_err(|e| db_err("credit tokens", e))?;
        tx.execute(
            "INSERT INTO transactions(player, kind, amount, skin_id, reason, day_unix) \
             VALUES (?1, 'grant', ?2, NULL, ?3, ?4)",
            params![player, amount_i, reason, day_i],
        )
        .map_err(|e| db_err("audit grant", e))?;
        tx.commit().map_err(|e| db_err("commit grant", e))
    }

    fn owned(&self, player: &str) -> Vec<String> {
        let mut stmt = match self
            .conn
            .prepare("SELECT skin_id FROM owned WHERE player = ?1 ORDER BY skin_id")
        {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map(params![player], |r| r.get::<_, String>(0));
        match rows {
            Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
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
        let price = to_i64(skin.price_tokens, "price")?;
        let day_i = to_i64(day_unix, "day_unix")?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| db_err("begin purchase", e))?;
        let balance = ensure_player_tx(&tx, player)?;

        let already: Option<String> = tx
            .query_row(
                "SELECT skin_id FROM owned WHERE player = ?1 AND skin_id = ?2",
                params![player, skin_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| db_err("check owned", e))?;
        if already.is_some() {
            return Err(format!("already owned: {skin_id}"));
        }
        if balance < price {
            return Err(format!(
                "insufficient funds: have {balance}, need {}",
                skin.price_tokens
            ));
        }
        let remaining = balance - price;
        tx.execute(
            "UPDATE players SET tokens = ?1 WHERE player = ?2",
            params![remaining, player],
        )
        .map_err(|e| db_err("deduct tokens", e))?;
        tx.execute(
            "INSERT INTO owned(player, skin_id) VALUES (?1, ?2)",
            params![player, skin_id],
        )
        .map_err(|e| db_err("grant ownership", e))?;
        tx.execute(
            "INSERT INTO transactions(player, kind, amount, skin_id, reason, day_unix) \
             VALUES (?1, 'purchase', ?2, ?3, 'purchase', ?4)",
            params![player, -price, skin_id, day_i],
        )
        .map_err(|e| db_err("audit purchase", e))?;
        tx.commit().map_err(|e| db_err("commit purchase", e))?;

        Ok(PurchaseOutcome {
            skin_id: skin_id.to_string(),
            price_tokens: skin.price_tokens,
            remaining_balance: u64::try_from(remaining).unwrap_or(0),
            day_unix,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::data::{Rarity, purchase_skin};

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

    fn catalog() -> Vec<SkinDef> {
        vec![
            test_skin("a", 300),
            test_skin("b", 100),
            test_skin("free", 0),
        ]
    }

    fn temp_db_path(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "br-store-test-{tag}-{}-{nanos}.db",
            std::process::id()
        ))
    }

    #[test]
    fn grant_persistence_and_balance() {
        let path = temp_db_path("grant");
        {
            let mut store = SqliteStore::open(&path).unwrap();
            assert_eq!(store.balance("p1"), 0);
            store.grant("p1", 500, "match_reward", 19_800).unwrap();
            store.grant("p1", 25, "match_reward", 19_800).unwrap();
            assert_eq!(store.balance("p1"), 525);
            assert_eq!(store.transaction_count().unwrap(), 2);
        }
        // Reopen the same file: balance and audit rows persist.
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(store.balance("p1"), 525);
        assert_eq!(store.transaction_count().unwrap(), 2);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn purchase_persistence_across_reopen() {
        let path = temp_db_path("purchase");
        let cat = catalog();
        {
            let mut store = SqliteStore::open(&path).unwrap();
            store.grant("p1", 1000, "grant", 1).unwrap();
            let out = purchase_skin(&mut store, "p1", "a", 2, &cat).unwrap();
            assert_eq!(out.price_tokens, 300);
            assert_eq!(out.remaining_balance, 700);
            assert_eq!(out.day_unix, 2);
        }
        {
            let mut store = SqliteStore::open(&path).unwrap();
            assert_eq!(store.balance("p1"), 700, "deduction persisted");
            assert_eq!(
                store.owned("p1"),
                vec!["a".to_string()],
                "ownership persisted"
            );
            // grant + purchase audit rows.
            assert_eq!(store.transaction_count().unwrap(), 2);
            // Double-purchase after reopen is still rejected, no deduct.
            let err = purchase_skin(&mut store, "p1", "a", 3, &cat).unwrap_err();
            assert!(err.contains("already owned"), "{err}");
            assert_eq!(store.balance("p1"), 700);
            // Rejected purchase wrote no audit row (rolled back).
            assert_eq!(store.transaction_count().unwrap(), 2);
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn insufficient_funds_no_deduct_no_audit() {
        let cat = catalog();
        let mut store = SqliteStore::open_in_memory().unwrap();
        store.grant("p1", 299, "grant", 1).unwrap();
        let err = purchase_skin(&mut store, "p1", "a", 1, &cat).unwrap_err();
        assert!(err.contains("insufficient funds"), "{err}");
        assert_eq!(store.balance("p1"), 299);
        assert!(store.owned("p1").is_empty());
        assert_eq!(store.transaction_count().unwrap(), 1, "only the grant row");
    }

    #[test]
    fn unknown_skin_rejected() {
        let cat = catalog();
        let mut store = SqliteStore::open_in_memory().unwrap();
        store.grant("p1", 1000, "grant", 1).unwrap();
        let err = purchase_skin(&mut store, "p1", "nope", 1, &cat).unwrap_err();
        assert!(err.contains("unknown skin"), "{err}");
        assert_eq!(store.balance("p1"), 1000);
        assert_eq!(store.transaction_count().unwrap(), 1);
    }

    #[test]
    fn free_skin_and_exact_balance() {
        let cat = catalog();
        let mut store = SqliteStore::open_in_memory().unwrap();
        purchase_skin(&mut store, "p1", "free", 1, &cat).unwrap();
        store.grant("p1", 300, "grant", 1).unwrap();
        purchase_skin(&mut store, "p1", "a", 1, &cat).unwrap();
        assert_eq!(store.balance("p1"), 0);
        assert_eq!(store.owned("p1"), vec!["a".to_string(), "free".to_string()]);
    }

    #[test]
    fn players_are_isolated() {
        let cat = catalog();
        let mut store = SqliteStore::open_in_memory().unwrap();
        store.grant("p1", 1000, "grant", 1).unwrap();
        purchase_skin(&mut store, "p1", "a", 1, &cat).unwrap();
        assert_eq!(store.balance("p2"), 0);
        assert!(store.owned("p2").is_empty());
        // p2 owning "a" is independent of p1.
        store.grant("p2", 300, "grant", 1).unwrap();
        purchase_skin(&mut store, "p2", "a", 1, &cat).unwrap();
        assert_eq!(store.owned("p2"), vec!["a".to_string()]);
    }
}
