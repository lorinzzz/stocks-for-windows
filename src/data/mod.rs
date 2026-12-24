//! Data layer. Submodule ownership is fixed by the orchestrator; see
//! `types.rs` for the shared contracts and the acceptance rule.

pub mod types;

/// WP2-A owns this file: Yahoo v8 chart HTTP client + response parsing.
pub mod yahoo;

/// WP2-B owns this file: session classification, change display formatting,
/// and the unit tests that encode the acceptance rule.
pub mod session;

/// WP2-C owns this file: symbol search client (Yahoo search endpoint).
pub mod search;

/// FW2-F owns this file: crumb/cookie-auth v7 quote endpoint -> QuoteStats.
pub mod quote;

/// Live per-symbol headlines from Yahoo's public RSS feed.
pub mod news;

/// Locally saved stories (Windows equivalent of Save-to-News).
pub mod saved;

/// Deterministic "Key moments" detection over series candles + corporate events.
pub mod moments;

/// Persisted search-query cache (survives restarts, TTL + size capped).
pub mod search_cache;
