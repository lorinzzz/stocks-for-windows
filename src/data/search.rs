//! WP2-C OWNED FILE (symbol search). Do NOT edit any other file.
//!
//! Contract (orchestrator-fixed):
//!   pub fn search_symbols(client: &reqwest::blocking::Client, query: &str)
//!       -> Result<Vec<SearchResult>, SearchError>;
//!
//! Note: the original header sketched an `async` signature over
//! `reqwest::Client`. The app has no async runtime (sync `main`, blocking
//! reqwest), so this module is blocking; the shape of the call is unchanged.
//! Clients stay separate from `yahoo::YahooClient` to avoid file collisions.
//!
//! Details:
//! - Endpoint: https://query1.finance.yahoo.com/v1/finance/search?q={urlencoded}&quotesCount=8&newsCount=0
//! - Response `quotes[]`: symbol, shortname, exchDisp (exchange display name),
//!   quoteType. Filter out results with empty symbol. Map into SearchResult.
//! - Empty/whitespace query -> Ok(vec![]) without a network call.
//! - SearchError via thiserror (local enum — `yahoo.rs` is not touched).
//! - #[cfg(test)] test with a checked-in fixture tests/fixtures/search_aapl.json
//!   (a real response fetched once from the live endpoint).

use super::types::SearchResult;
use serde_json::Value;
use thiserror::Error;

/// Browser-like User-Agent: the search endpoint rejects/limits the default
/// reqwest agent.
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
     AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const SEARCH_ENDPOINT: &str = "https://query1.finance.yahoo.com/v1/finance/search";

/// Maximum number of quotes requested/returned (mirrors the macOS overlay).
pub const MAX_RESULTS: usize = 8;

#[derive(Debug, Error)]
pub enum SearchError {
    #[error("search request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("could not parse search response: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("search endpoint returned HTTP {0}")]
    Status(reqwest::StatusCode),
}

/// Query the Yahoo search endpoint for symbols matching `query`.
///
/// An empty/whitespace query short-circuits to `Ok(vec![])` without touching
/// the network.
pub fn search_symbols(
    client: &reqwest::blocking::Client,
    query: &str,
) -> Result<Vec<SearchResult>, SearchError> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }

    let url = format!(
        "{SEARCH_ENDPOINT}?q={}&quotesCount={MAX_RESULTS}&newsCount=0",
        percent_encode(query)
    );

    let response = client
        .get(&url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/plain, */*",
        )
        .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .send()?;

    let status = response.status();
    if !status.is_success() {
        return Err(SearchError::Status(status));
    }

    let body = response.text()?;
    parse_search_body(&body)
}

/// Connect budget: a dead host must fail fast instead of parking a worker.
pub const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Whole-request budget, so a stalled body read cannot block a worker for
/// minutes. Yahoo normally answers well inside this.
pub const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Convenience client for callers that do not already own one.
///
/// Shared by search, stats, news thumbnails and the quote-stats worker; the
/// timeouts keep any one stalled connection from freezing its thread.
pub fn default_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .unwrap_or_default()
}

/// Parse a raw search response body into `SearchResult`s.
pub fn parse_search_body(body: &str) -> Result<Vec<SearchResult>, SearchError> {
    // Tolerate a UTF-8 BOM (files saved by some Windows editors/tools).
    let root: Value = serde_json::from_str(body.trim_start_matches('\u{feff}'))?;
    Ok(parse_search_value(&root))
}

fn parse_search_value(root: &Value) -> Vec<SearchResult> {
    let quotes = root
        .get("quotes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    quotes
        .iter()
        .filter_map(parse_quote)
        .take(MAX_RESULTS)
        .collect()
}

fn parse_quote(quote: &Value) -> Option<SearchResult> {
    let symbol = quote.get("symbol").and_then(Value::as_str)?.trim();
    if symbol.is_empty() {
        return None;
    }

    // `shortname` is what the macOS overlay shows; `longname` is the fallback.
    let name = text_field(quote, &["shortname", "longname", "shortName", "longName"]);
    let exchange = text_field(quote, &["exchDisp", "exchange"]);
    let quote_type = text_field(quote, &["quoteType", "typeDisp"]);

    Some(SearchResult {
        symbol: symbol.to_string(),
        name,
        exchange,
        quote_type,
    })
}

fn text_field(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Percent-encode everything outside the RFC 3986 unreserved set. Avoids
/// pulling in an extra crate for one call site.
fn percent_encode(input: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(input.len() + 8);
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/search_aapl.json"
    ));

    #[test]
    fn parses_recorded_aapl_fixture() {
        let results = parse_search_body(FIXTURE).expect("fixture must parse");

        assert!(!results.is_empty(), "fixture should yield results");
        assert!(
            results.len() <= MAX_RESULTS,
            "at most {MAX_RESULTS} results, got {}",
            results.len()
        );

        let first = &results[0];
        assert_eq!(first.symbol, "AAPL");
        assert_eq!(first.name, "Apple Inc.");
        assert_eq!(first.exchange, "NASDAQ");
        assert_eq!(first.quote_type, "EQUITY");

        // A later hit proves field mapping is not just the first element.
        let etf = results
            .iter()
            .find(|r| r.symbol == "AAPU")
            .expect("fixture contains AAPU");
        assert_eq!(etf.quote_type, "ETF");
        assert_eq!(etf.exchange, "NASDAQ");
        assert!(etf.name.contains("AAPL"));
    }

    #[test]
    fn empty_query_short_circuits_without_network() {
        let client = default_client();
        for query in ["", "   ", "\t\n"] {
            let results = search_symbols(&client, query).expect("empty query is Ok");
            assert!(results.is_empty(), "query {query:?} must return no results");
        }
    }

    #[test]
    fn skips_quotes_with_empty_symbol_and_missing_fields() {
        let body = r#"{
            "quotes": [
                {"symbol": "MSFT", "shortname": "Microsoft Corporation", "exchDisp": "NASDAQ", "quoteType": "EQUITY"},
                {"symbol": "", "shortname": "ghost"},
                {"shortname": "no symbol at all"},
                {"symbol": "   ", "shortname": "blank"},
                {"symbol": "SPY"}
            ]
        }"#;

        let results = parse_search_body(body).expect("body must parse");
        let symbols: Vec<&str> = results.iter().map(|r| r.symbol.as_str()).collect();
        assert_eq!(symbols, vec!["MSFT", "SPY"]);

        assert_eq!(results[0].name, "Microsoft Corporation");
        assert_eq!(results[0].exchange, "NASDAQ");
        assert_eq!(results[0].quote_type, "EQUITY");

        // Missing optional fields degrade to empty strings, never panic.
        assert_eq!(results[1].name, "");
        assert_eq!(results[1].exchange, "");
        assert_eq!(results[1].quote_type, "");
    }

    #[test]
    fn missing_quotes_array_yields_empty_results() {
        let results = parse_search_body(r#"{"explains":[],"count":0}"#).expect("body must parse");
        assert!(results.is_empty());
    }

    #[test]
    fn percent_encodes_query_parameters() {
        assert_eq!(percent_encode("AAPL"), "AAPL");
        assert_eq!(percent_encode("^GSPC"), "%5EGSPC");
        assert_eq!(percent_encode("a b"), "a%20b");
        assert_eq!(percent_encode("BRK/B"), "BRK%2FB");
        assert_eq!(percent_encode("café"), "caf%C3%A9");
    }
}
