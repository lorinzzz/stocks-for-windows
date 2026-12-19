//! Optional detail-pane statistics from Yahoo's v7 quote endpoint.

use reqwest::blocking::Client;
use reqwest::header::{COOKIE, SET_COOKIE, USER_AGENT};
use serde_json::Value;

// Match the browser user agent in the chart client.
const BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const COOKIE_URL: &str = "https://fc.yahoo.com";
const CRUMB_URL: &str = "https://query1.finance.yahoo.com/v1/test/getcrumb";
const QUOTE_URL: &str = "https://query1.finance.yahoo.com/v7/finance/quote";
// Beta is omitted from the default field set. Request both names for Open and EPS.
// Price/Change/Currency power the search-result rows (audit FW2 fix).
const QUOTE_FIELDS: &str = concat!(
    "open,regularMarketOpen,regularMarketDayHigh,regularMarketDayLow,regularMarketVolume,",
    "trailingPE,marketCap,averageDailyVolume3Month,fiftyTwoWeekHigh,fiftyTwoWeekLow,",
    "trailingAnnualDividendYield,beta,trailingEps,epsTrailingTwelveMonths,",
    "regularMarketPrice,regularMarketChange,currency"
);

#[derive(Debug, Clone, PartialEq)]
pub struct QuoteStats {
    pub symbol: String,
    pub open: Option<f64>,
    pub day_high: Option<f64>,
    pub day_low: Option<f64>,
    pub volume: Option<f64>,
    pub pe_ratio: Option<f64>,
    pub market_cap: Option<f64>,
    pub avg_vol_3m: Option<f64>,
    pub fifty_two_week_high: Option<f64>,
    pub fifty_two_week_low: Option<f64>,
    /// Already in percent units: 0.32 means 0.32%.
    pub yield_pct: Option<f64>,
    pub beta: Option<f64>,
    pub eps: Option<f64>,
    /// Last trade price + signed absolute change + quote currency — used
    /// by the search-result rows.
    pub price: Option<f64>,
    pub change_abs: Option<f64>,
    pub currency: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum QuoteError {
    #[error("Yahoo quote request failed: {0}")]
    Request(#[source] reqwest::Error),
    #[error("Yahoo did not set a quote authentication cookie")]
    MissingCookie,
    #[error("Yahoo returned an invalid quote crumb")]
    InvalidCrumb,
    #[error("invalid JSON in Yahoo quote response: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Yahoo quote API error: {0}")]
    Api(String),
    #[error("Yahoo quote response has no result array")]
    MissingResult,
}

impl From<reqwest::Error> for QuoteError {
    fn from(error: reqwest::Error) -> Self {
        // The quote request URL contains the authentication crumb.
        Self::Request(error.without_url())
    }
}

/// Fetch the available stats in one batched quote request after obtaining a cookie and crumb.
///
/// Missing symbols are omitted from the returned rows. Match results by `symbol`, since Yahoo
/// controls the response order.
pub fn fetch_quote_stats(
    client: &Client,
    symbols: &[String],
) -> Result<Vec<QuoteStats>, QuoteError> {
    let symbols = symbols
        .iter()
        .map(|symbol| symbol.trim())
        .filter(|symbol| !symbol.is_empty())
        .collect::<Vec<_>>()
        .join(",");
    if symbols.is_empty() {
        return Ok(Vec::new());
    }

    // fc.yahoo.com sets the cookie even when its response status is 404.
    let cookie_response = client
        .get(COOKIE_URL)
        .header(USER_AGENT, BROWSER_USER_AGENT)
        .send()?;
    let cookies = cookie_response
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .filter_map(|header| header.split(';').next())
        .map(str::trim)
        .filter(|pair| pair.contains('='))
        .collect::<Vec<_>>()
        .join("; ");
    if cookies.is_empty() {
        return Err(QuoteError::MissingCookie);
    }
    drop(cookie_response);

    let crumb_body = client
        .get(CRUMB_URL)
        .header(USER_AGENT, BROWSER_USER_AGENT)
        .header(COOKIE, &cookies)
        .send()?
        .error_for_status()?
        .text()?;
    let crumb = crumb_body.trim();
    if crumb.is_empty() || !crumb.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(QuoteError::InvalidCrumb);
    }

    let body = client
        .get(QUOTE_URL)
        .header(USER_AGENT, BROWSER_USER_AGENT)
        .header(COOKIE, cookies)
        .query(&[
            ("symbols", symbols.as_str()),
            ("fields", QUOTE_FIELDS),
            ("crumb", crumb),
        ])
        .send()?
        .error_for_status()?
        .bytes()?;
    parse_quote_stats(&serde_json::from_slice(&body)?)
}

fn parse_quote_stats(payload: &Value) -> Result<Vec<QuoteStats>, QuoteError> {
    let response = payload
        .get("quoteResponse")
        .ok_or(QuoteError::MissingResult)?;
    let result = response.get("result").and_then(Value::as_array);
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        if result.is_none_or(Vec::is_empty) {
            let description = error
                .get("description")
                .or_else(|| error.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(QuoteError::Api(description.to_owned()));
        }
    }
    let result = result.ok_or(QuoteError::MissingResult)?;
    Ok(result.iter().filter_map(parse_quote).collect())
}

fn parse_quote(result: &Value) -> Option<QuoteStats> {
    let symbol = result.get("symbol")?.as_str()?.trim();
    if symbol.is_empty() {
        return None;
    }
    let number = |key: &str| {
        let value = result.get(key)?;
        let value = value.get("raw").unwrap_or(value);
        let number = value
            .as_f64()
            .or_else(|| value.as_str()?.trim().parse::<f64>().ok())?;
        number.is_finite().then_some(number)
    };
    Some(QuoteStats {
        symbol: symbol.to_owned(),
        open: number("open").or_else(|| number("regularMarketOpen")),
        day_high: number("regularMarketDayHigh"),
        day_low: number("regularMarketDayLow"),
        volume: number("regularMarketVolume"),
        pe_ratio: number("trailingPE"),
        market_cap: number("marketCap"),
        avg_vol_3m: number("averageDailyVolume3Month"),
        fifty_two_week_high: number("fiftyTwoWeekHigh"),
        fifty_two_week_low: number("fiftyTwoWeekLow"),
        yield_pct: number("trailingAnnualDividendYield")
            .map(|ratio| ratio * 100.0)
            .filter(|pct| pct.is_finite()),
        beta: number("beta"),
        eps: number("trailingEps").or_else(|| number("epsTrailingTwelveMonths")),
        price: number("regularMarketPrice"),
        change_abs: number("regularMarketChange"),
        currency: result
            .get("currency")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_live_aapl_and_msft_fixture() {
        // Yahoo query1 v7 quote, captured 2026-12-18 20:29 UTC with QUOTE_FIELDS.
        let payload =
            serde_json::from_str(include_str!("../../tests/fixtures/quote_aapl_msft.json"))
                .unwrap();
        let stats = parse_quote_stats(&payload).unwrap();
        assert_eq!(stats.len(), 2);
        let aapl = stats.iter().find(|quote| quote.symbol == "AAPL").unwrap();
        assert_eq!(aapl.open, Some(331.94));
        assert_eq!(aapl.day_high, Some(338.6));
        assert_eq!(aapl.day_low, Some(326.33));
        assert_eq!(aapl.volume, Some(53_445_615.0));
        assert_eq!(aapl.pe_ratio, Some(37.558464));
        assert_eq!(aapl.market_cap, Some(4_901_341_495_296.0));
        assert_eq!(aapl.avg_vol_3m, Some(42_693_530.0));
        assert_eq!(aapl.fifty_two_week_high, Some(360.83));
        assert_eq!(aapl.fifty_two_week_low, Some(243.42));
        assert!((aapl.yield_pct.unwrap() - 0.32245305).abs() < 1e-9);
        assert_eq!(aapl.beta, Some(1.071));
        assert_eq!(aapl.eps, Some(8.98));
        assert!(stats.iter().any(|quote| quote.symbol == "MSFT"));
    }

    #[test]
    fn tolerates_missing_fields_and_skips_rows_without_symbols() {
        let payload = json!({"quoteResponse": {"result": [
            null,
            {"beta": 1.0},
            {"symbol": " "},
            {"symbol": 42},
            {
                "symbol": "PARTIAL",
                "open": {"raw": "12.50"},
                "regularMarketOpen": 99.0,
                "regularMarketDayHigh": "invalid",
                "regularMarketVolume": null,
                "beta": "NaN",
                "trailingEps": "2.5",
                "epsTrailingTwelveMonths": 9.0
            }
        ], "error": null}});
        let stats = parse_quote_stats(&payload).unwrap();
        assert_eq!(stats.len(), 1);
        let partial = &stats[0];
        assert_eq!(partial.symbol, "PARTIAL");
        assert_eq!(partial.open, Some(12.50));
        assert_eq!(partial.eps, Some(2.5));
        assert_eq!(partial.day_high, None);
        assert_eq!(partial.day_low, None);
        assert_eq!(partial.volume, None);
        assert_eq!(partial.market_cap, None);
        assert_eq!(partial.beta, None);
    }

    #[test]
    fn empty_symbols_skip_authentication_and_quote_requests() {
        // Port zero ensures an accidental request cannot succeed.
        let client = Client::builder()
            .proxy(reqwest::Proxy::all("http://127.0.0.1:0").unwrap())
            .build()
            .unwrap();
        assert!(fetch_quote_stats(&client, &[]).unwrap().is_empty());
        assert!(fetch_quote_stats(&client, &["  ".into()])
            .unwrap()
            .is_empty());
    }

    /// Live-network probe (run explicitly with `cargo test live -- --ignored`).
    /// Uses the SAME client the app passes in (search::default_client) and the
    /// FULL default symbol list, mirroring the bridge call exactly.
    #[test]
    #[ignore = "live network probe"]
    fn live_quote_smoke_app_path() {
        let client = crate::data::search::default_client();
        let symbols = [
            "AAPL", "MSFT", "NVDA", "TSLA", "^GSPC", "^IXIC", "MU", "SNDK",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>();
        let result = fetch_quote_stats(&client, &symbols);
        eprintln!("live_quote_smoke result: {result:?}");
        assert!(result.is_ok());
    }
}
