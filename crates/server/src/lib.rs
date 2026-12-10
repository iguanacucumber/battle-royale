//! Server library crate. The binary (`main.rs`, server agent's file) wires
//! these modules into the headless app; exposing them here lets
//! `cargo check -p server` compile-check them before that wiring lands.
//! Adding this `lib.rs` is conflict-free for the bin: `main.rs` is
//! untouched, and it can `use server::store::SqliteStore` later.

pub mod store;
