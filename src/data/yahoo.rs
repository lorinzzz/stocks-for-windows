//! WP2-A OWNED FILE (Yahoo chart client). Replace the stub below with the real
//! implementation. Do NOT edit any other file.
//!
//! Contract (orchestrator-fixed):
//!   pub struct YahooClient { ... }                       // owns a reqwest::Client + a simple in-memory cache
//!   impl YahooClient {
//!       pub fn new() -> Self;
//!       pub async fn fetch_snapshots(&self, symbols: &[String]) -> Result<Vec<QuoteSnapshot>, DataError>;
//!       pub async fn fetch_series(&self, symbol: &str, range: ChartRange) -> Result<Series, DataError>;
//!   }
//!   pub enum DataError { ... }                           // implement in THIS file with thiserror
//!
//! Details:
//! - Endpoint: https://query1.finance.yahoo.com/v8/finance/chart/{SYMBOL}
//!   with ?range={range}&interval={interval}&includePrePost=true
//!   (params from ChartRange::yahoo_params). No API key, no crumb needed.
//! - fetch_snapshots: one request per symbol (this endpoint is per-symbol),
//!   sequential or lightly concurrent (max 4 in flight). Build a QuoteSnapshot
//!   from meta: symbol, shortName (chart meta lacks it — use the symbol as
//!   name placeholder and note it), currency, exchangeName,
//!   regularMarketPrice, chartPreviousClose (fallback previousClose),
//!   regularMarketPrice in post/pre session periods: for extended price use
//!   the LAST candle of the matching session's series, or meta fields when
//!   present; marketCap is NOT in the chart response — leave None.
//! - Session windows: meta.currentTradingPeriod.{pre,regular,post} each have
//!   timezoneExchangeStartTime/start/gmtoffset — convert to epoch-ms pairs for
//!   SessionWindows. Missing/absent -> None.
//! - Sparkline: the regular-session portion of the 1D candles (between
//!   regular window bounds when known). For fetch_snapshots always request
//!   the 1D series (range "1d", interval "5m", includePrePost=true) — the
//!   same response provides both the quote and the sparkline in ONE call.
//! - Parse tolerantly: missing fields -> None/defaults, never panic; a single
//!   symbol failure must not fail the whole batch (skip + log via the
//!   returned Vec only containing successes, plus a Vec<String> of failed
//!   symbols — adjust the signature to Result<(Vec<QuoteSnapshot>, Vec<String>), DataError>).
//! - Retry: on 429 or network error retry up to 3 times with exponential
//!   backoff (e.g. 1s/2s/4s) inside fetch functions.
//! - Cache: keep the last successful QuoteSnapshot per symbol in memory so a
//!   failed refresh can return stale data marked stale=true (accept an
//!   `&mut self` or interior mutability as you prefer).
//! - Include #[cfg(test)] tests using a checked-in recorded JSON fixture:
//!   tests/fixtures/chart_aapl.json (create it by saving a real response you
//!   fetch ONCE via PowerShell during development).
//! - Do not modify Cargo.toml (deps already present: reqwest/serde/serde_json/
//!   thiserror/chrono/dirs), types.rs, mod.rs, or any ui/*.slint.

use super::types::{ChartRange, QuoteSnapshot, Series};

/// Replace with the real client per the contract above.
pub struct YahooClient {
    _private: (),
}

impl YahooClient {
    pub fn new() -> Self {
        YahooClient { _private: () }
    }

    pub async fn fetch_snapshots(
        &self,
        _symbols: &[String],
    ) -> Result<(Vec<QuoteSnapshot>, Vec<String>), super::yahoo::DataError> {
        Err(super::yahoo::DataError::NotImplemented)
    }

    pub async fn fetch_series(
        &self,
        _symbol: &str,
        _range: ChartRange,
    ) -> Result<Series, super::yahoo::DataError> {
        Err(super::yahoo::DataError::NotImplemented)
    }
}

/// Replace with a thiserror enum covering HTTP, parse, and rate-limit cases.
#[derive(Debug)]
pub enum DataError {
    NotImplemented,
}
