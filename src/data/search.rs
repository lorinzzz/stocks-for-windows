//! WP2-C OWNED FILE (symbol search). Replace the stub below. Do NOT edit any
//! other file.
//!
//! Contract (orchestrator-fixed):
//!   impl YahooClient {                                   // extend the WP2-A client? NO —
//!       // keep clients separate to avoid file collisions: implement here a
//!       // small function taking a reqwest::Client:
//!   }
//!   pub async fn search_symbols(client: &reqwest::Client, query: &str) -> Result<Vec<SearchResult>, SearchError>;
//!
//! Details:
//! - Endpoint: https://query1.finance.yahoo.com/v1/finance/search?q={urlencoded}&quotesCount=8&newsCount=0
//! - Response `quotes[]`: symbol, shortname, exchDisp (exchange display name),
//!   quoteType. Filter out results with empty symbol. Map into SearchResult.
//! - Empty/whitespace query -> Ok(vec![]) without a network call.
//! - SearchError via thiserror (reuse yahoo::DataError? define a local enum —
//!   avoid editing yahoo.rs).
//! - #[cfg(test)] test with a checked-in fixture tests/fixtures/search_aapl.json.
//! Do not modify any other file.

use super::types::SearchResult;

/// Replace with the real implementation per the contract above.
pub async fn search_symbols(
    _client: &reqwest::Client,
    _query: &str,
) -> Result<Vec<SearchResult>, super::yahoo::DataError> {
    Ok(vec![])
}
