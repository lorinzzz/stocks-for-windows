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
