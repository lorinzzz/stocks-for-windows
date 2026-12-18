//! WP2-C OWNED FILE (watchlist persistence). Replace the stub below. Do NOT
//! edit any other file.
//!
//! Contract (orchestrator-fixed):
//!   pub struct Watchlist { pub name: String, pub symbols: Vec<String> }
//!   pub struct WatchlistStore { ... }
//!   impl WatchlistStore {
//!       pub fn load() -> Self;                           // reads config file; falls back to defaults
//!       pub fn path() -> std::path::PathBuf;             // dirs::config_dir()/stocks/watchlists.json
//!       pub fn lists(&self) -> &[Watchlist];
//!       pub fn current(&self) -> &Watchlist;             // "My Symbols" default, index 0, undeletable
//!       pub fn add_symbol(&mut self, list_index: usize, symbol: &str) -> bool;   // also My Symbols per spec
//!       pub fn remove_symbol(&mut self, list_index: usize, symbol: &str) -> bool;
//!       pub fn move_symbol(&mut self, list_index: usize, from: usize, to: usize) -> bool;
//!       pub fn new_list(&mut self, name: &str) -> bool;
//!       pub fn save(&self) -> std::io::Result<()>;       // atomic write: temp file + rename
//!   }
//! - Default state when no file exists: one list named "My Symbols" with
//!   symbols ["AAPL", "MSFT", "NVDA", "TSLA", "^GSPC", "^IXIC"].
//! - "My Symbols" (index 0) is undeletable and auto-contains every symbol
//!   (per the design spec) — add_symbol to ANY list also adds to My Symbols.
//! - serde_json (in Cargo.toml) for serialization; dirs for the config path.
//! - #[cfg(test)] tests using a temp-dir override (e.g. an env var or a
//!   constructor taking a path).
//! Do not modify any other file.

/// Replace with the real implementation per the contract above.
pub struct WatchlistStore {
    _private: (),
}
