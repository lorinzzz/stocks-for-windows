//! WP2-A OWNED FILE (Yahoo chart client). Do NOT edit any other file.
//!
//! Contract (orchestrator-fixed), as implemented here:
//!   pub struct YahooClient { ... }                       // owns a reqwest::blocking::Client + an in-memory cache
//!   impl YahooClient {
//!       pub fn new() -> Self;
//!       pub fn fetch_snapshots(&self, symbols: &[String]) -> Result<(Vec<QuoteSnapshot>, Vec<String>), DataError>;
//!       pub fn fetch_series(&self, symbol: &str, range: ChartRange) -> Result<Series, DataError>;
//!   }
//!   pub enum DataError { ... }                           // thiserror enum defined in THIS file
//!
//! The two fetch functions are SYNCHRONOUS, not `async`: the crate depends on reqwest's
//! `blocking` client and has no async runtime (no tokio). The original contract sketch wrote
//! `pub async fn`, but nothing could poll such a future in this binary, so they are plain
//! blocking functions. `fetch_snapshots` uses the tuple return
//! `Result<(Vec<QuoteSnapshot>, Vec<String>), DataError>` that the contract's Details section
//! asked for: `(snapshots, failed_symbols)`.
//!
//! Behavior:
//! - Endpoint: https://query1.finance.yahoo.com/v8/finance/chart/{SYMBOL}
//!   with ?range={range}&interval={interval}&includePrePost=true.
//!   query2.finance.yahoo.com is tried once as a last-ditch fallback if query1 fails with a
//!   retryable error (429 / 5xx / transport error) on every attempt.
//! - fetch_snapshots: ONE chart request per symbol with ChartRange::D1 ("1d", "5m",
//!   includePrePost=true). That single response provides both the quote and the sparkline.
//!   Symbols are fetched in groups of at most MAX_IN_FLIGHT (=4) scoped threads.
//! - Retry: 429, 5xx and transport errors are retried up to 3 times with 1s/2s/4s backoff.
//!   4xx (other than 429) and malformed payloads are not retried.
//! - Cache: the last good QuoteSnapshot per symbol (keyed by upper-cased symbol) lives in a
//!   Mutex-protected HashMap. If a symbol fails, its cached copy is returned with
//!   `stale = true` and the symbol is still listed in `failed_symbols`. If every symbol
//!   fails and the cache covers some of them, the result is
//!   `Ok((cached_stale_snapshots, failed_symbols))`; if nothing at all can be returned, the
//!   last error is returned as `Err`.
//! - Parse tolerantly: typed `#[derive(Deserialize)]` structs with Option fields are tried
//!   first; any field that is missing, null or wrongly typed falls back to a
//!   `serde_json::Value` reader. Missing fields become None/defaults, never a panic.
//! - Sparkline: the regular-session candles (between the regular window bounds when known;
//!   all candles when the windows are absent).
//! - Extended price: the close of the last candle inside the relevant extended session's
//!   window (falling back to meta.preMarketPrice / meta.postMarketPrice).
//!     * PostMarket -> last candle in the post window; `extended_prev_close` =
//!       Some(regular_price) (TODAY's regular close, the acceptance-rule base).
//!     * Closed (after the post close / overnight / weekend, with post-session candles or
//!       meta.postMarketPrice present in the fetched session) -> the last post-market price
//!       is KEPT, `extended_prev_close` = Some(regular_price). WP2-B's `secondary_line`
//!       relies on this to keep showing "After hours -0.60%" beneath the regular number
//!       until a new pre-market quote replaces it.
//!     * PreMarket -> last candle in the pre window; `extended_prev_close` =
//!       Some(regular_prev_close) (the prior regular close).
//!     * Regular -> both None (no after-hours line during regular trading).
//!   If no extended candle/meta price exists -> both None.
//!   Session classification is delegated to `session::classify_session` (WP2-B).
//! - Name: meta.shortName (fallback longName) when present; Yahoo's chart meta DOES carry
//!   shortName/longName today, so the symbol is only a placeholder when both are missing.
//!   currency defaults to "USD" if missing; exchange is exchangeName (fallback
//!   fullExchangeName, else ""). marketCap is not in the chart response -> always None.
//!
//! SESSION WINDOW CONVERSION (verified against tests/fixtures/chart_aapl.json):
//! Yahoo's `meta.currentTradingPeriod.{pre,regular,post}.{start,end}` are ALREADY true UTC
//! epoch seconds. The fixture's regular period is start=1797604200, end=1797627600 with
//! gmtoffset=-18000, which converts to 2026-12-18 14:30:00Z .. 21:00:00Z = 09:30..16:00 EST,
//! the correct US regular session; adding gmtoffset (-18000) would wrongly give
//! 08:30..15:00 EST. So windows are `(start * 1000, end * 1000)` UTC epoch-ms with NO
//! gmtoffset arithmetic (gmtoffset is only needed for local-time hover labels).
//!
//! DAY REALIGNMENT: after the close (and on weekends/holidays) Yahoo rolls
//! `currentTradingPeriod` to the NEXT session while `timestamp[]`/meta still describe the
//! session that just finished (the fixture was fetched 2026-12-18 07:53 UTC: its windows
//! are for Dec 18 while its 193 candles span Dec 17 09:00Z .. Dec 18 01:00Z). Using the raw
//! windows verbatim would never match a candle to its session. `align_windows_to_candles`
//! therefore shifts all three windows by an integer number of days (-7..=+1) to the offset
//! that captures the most candles; if no shift captures any candle (e.g. no candles at all)
//! the raw windows are kept. The realigned windows are what `QuoteSnapshot.windows` exposes
//! and what session classification and extended-price extraction use, so they always
//! describe the trading day the prices belong to. (A DST change can leave the shifted
//! windows off by one hour for a week at most; harmless for session classification.)

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, USER_AGENT};
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;

use super::session::classify_session;
use super::types::{Candle, ChartRange, MarketSession, QuoteSnapshot, Series, SessionWindows};

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Errors produced by the Yahoo client. Search (search.rs) may also use this enum.
#[derive(Debug, thiserror::Error)]
pub enum DataError {
    /// Transport-level failure (DNS, TLS, timeout, connection reset, ...).
    #[error("network error: {0}")]
    Network(String),
    /// HTTP 429 from Yahoo.
    #[error("rate limited by Yahoo (HTTP 429)")]
    RateLimited,
    /// Non-429 HTTP error status without a structured Yahoo error body.
    #[error("HTTP {status} from Yahoo: {message}")]
    Http { status: u16, message: String },
    /// Response body was not valid JSON.
    #[error("invalid JSON in Yahoo response: {0}")]
    Json(#[from] serde_json::Error),
    /// Response JSON did not have the expected chart shape.
    #[error("unexpected Yahoo response shape: {0}")]
    Parse(String),
    /// Yahoo reported `chart.error` (e.g. unknown / delisted symbol).
    #[error("Yahoo API error: {0}")]
    Api(String),
    /// The chart response parsed but carried no usable price for the symbol.
    #[error("no price data for symbol {0}")]
    NoData(String),
    /// Kept for source compatibility with the original stub; never produced.
    #[error("not implemented")]
    NotImplemented,
}

/// Yahoo v8 chart client (blocking HTTP + in-memory last-good snapshot cache).
pub struct YahooClient {
    http: Client,
    /// Last successful snapshot per symbol (key: trimmed, upper-cased symbol).
    cache: Mutex<HashMap<String, QuoteSnapshot>>,
}

impl Default for YahooClient {
    fn default() -> Self {
        Self::new()
    }
}

impl YahooClient {
    pub fn new() -> Self {
        let mut headers = HeaderMap::new();
        // Yahoo sometimes rejects bare library user-agents; send a browser-like one.
        headers.insert(USER_AGENT, HeaderValue::from_static(BROWSER_USER_AGENT));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/plain, */*"),
        );
        headers.insert(
            ACCEPT_LANGUAGE,
            HeaderValue::from_static("en-US,en;q=0.9"),
        );
        let http = Client::builder()
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .expect("failed to build the Yahoo HTTP client (TLS backend unavailable?)");
        YahooClient {
            http,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Fetch snapshots for `symbols`, one chart request per symbol (max 4 in flight).
    ///
    /// Returns `(snapshots, failed_symbols)`. Snapshots are in the same order as `symbols`;
    /// a symbol that failed but has a cached copy is returned with `stale = true` and is
    /// also listed in `failed_symbols`. Returns `Err` only when nothing at all can be
    /// returned (every symbol failed and none is cached).
    pub fn fetch_snapshots(
        &self,
        symbols: &[String],
    ) -> Result<(Vec<QuoteSnapshot>, Vec<String>), DataError> {
        if symbols.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let now_ms = now_epoch_ms();
        let mut results: Vec<(String, Result<QuoteSnapshot, DataError>)> =
            Vec::with_capacity(symbols.len());

        // At most MAX_IN_FLIGHT threads alive at once: each group of <=4 symbols is fetched
        // by one scoped thread per symbol and joined before the next group starts.
        for group in symbols.chunks(MAX_IN_FLIGHT) {
            let group_results: Vec<(String, Result<QuoteSnapshot, DataError>)> =
                std::thread::scope(|scope| {
                    let handles: Vec<_> = group
                        .iter()
                        .map(|sym| {
                            let sym_ref: &str = sym.as_str();
                            let handle = scope.spawn(move || self.fetch_snapshot_raw(sym_ref, now_ms));
                            (sym_ref, handle)
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|(sym, handle)| {
                            let res = handle.join().unwrap_or_else(|_| {
                                Err(DataError::Parse("snapshot fetch worker panicked".into()))
                            });
                            (sym.to_string(), res)
                        })
                        .collect()
                });
            results.extend(group_results);
        }

        merge_with_cache(&self.cache, results)
    }

    /// Fetch the price series for `symbol` at `range` (no caching).
    pub fn fetch_series(&self, symbol: &str, range: ChartRange) -> Result<Series, DataError> {
        let symbol = symbol.trim();
        if symbol.is_empty() {
            return Err(DataError::NoData(String::new()));
        }
        let (range_param, interval_param) = range.yahoo_params();
        let payload = self.fetch_chart_value(symbol, range_param, interval_param)?;
        let view = parse_chart_view(&payload)?;
        let resolved_symbol = if view.symbol.is_empty() {
            symbol.to_ascii_uppercase()
        } else {
            view.symbol
        };
        Ok(Series {
            symbol: resolved_symbol,
            range,
            candles: view.candles,
        })
    }

    // -- HTTP ---------------------------------------------------------------

    fn build_url(host: &str, symbol: &str, range: &str, interval: &str) -> Result<Url, DataError> {
        let mut url = Url::parse(&format!("https://{host}"))
            .map_err(|e| DataError::Parse(format!("cannot build request URL: {e}")))?;
        url.path_segments_mut()
            .map_err(|_| DataError::Parse("cannot build request path".into()))?
            .push("v8")
            .push("finance")
            .push("chart")
            .push(symbol);
        url.query_pairs_mut()
            .append_pair("range", range)
            .append_pair("interval", interval)
            .append_pair("includePrePost", "true");
        Ok(url)
    }

    fn backoff(attempt: usize) {
        // 1s, 2s, 4s for attempts 0, 1, 2.
        let ms = BACKOFF_BASE_MS.saturating_mul(1u64 << attempt.min(3) as u32);
        std::thread::sleep(Duration::from_millis(ms));
    }

    /// One HTTP attempt. Returns Ok(value), a retryable error, or a fatal error.
    fn attempt_once(&self, url: &Url) -> Attempt {
        let resp = match self.http.get(url.clone()).send() {
            Ok(r) => r,
            Err(e) => {
                let msg = if e.is_timeout() {
                    format!("timeout: {e}")
                } else {
                    e.to_string()
                };
                return Attempt::Retry(DataError::Network(msg));
            }
        };
        let status = resp.status();
        let body = match resp.text() {
            Ok(b) => b,
            Err(e) => return Attempt::Retry(DataError::Network(format!("reading body failed: {e}"))),
        };
        if status.is_success() {
            return match serde_json::from_str::<Value>(&body) {
                Ok(v) => Attempt::Ok(v),
                Err(e) => {
                    // A 200 with an HTML body is Yahoo's interstitial/block page, not real data.
                    if body.trim_start().starts_with('<') {
                        Attempt::Retry(DataError::Network(
                            "Yahoo returned a non-JSON HTML page (possible block page)".into(),
                        ))
                    } else {
                        Attempt::Fatal(DataError::Json(e))
                    }
                }
            };
        }
        let code = status.as_u16();
        let err = error_from_http(code, &body);
        if code == 429 || status.is_server_error() {
            Attempt::Retry(err)
        } else {
            Attempt::Fatal(err)
        }
    }

    /// GET the chart JSON for `symbol`, retrying on 429 / 5xx / transport errors.
    fn fetch_chart_value(
        &self,
        symbol: &str,
        range: &str,
        interval: &str,
    ) -> Result<Value, DataError> {
        let mut last_err: Option<DataError> = None;
        for (host_idx, host) in HOSTS.iter().enumerate() {
            let url = match Self::build_url(host, symbol, range, interval) {
                Ok(u) => u,
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            };
            // Primary host: 1 initial try + 3 retries. Backup host: a single last-ditch try.
            let max_attempts = if host_idx == 0 { 1 + MAX_RETRIES } else { 1 };
            for attempt in 0..max_attempts {
                match self.attempt_once(&url) {
                    Attempt::Ok(value) => return Ok(value),
                    Attempt::Fatal(err) => return Err(err),
                    Attempt::Retry(err) => {
                        last_err = Some(err);
                        if attempt + 1 < max_attempts {
                            Self::backoff(attempt);
                        }
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| DataError::Network("request failed".into())))
    }

    /// Fetch + parse one symbol's snapshot from a single 1D chart response.
    fn fetch_snapshot_raw(&self, symbol: &str, now_ms: i64) -> Result<QuoteSnapshot, DataError> {
        let trimmed = symbol.trim();
        if trimmed.is_empty() {
            return Err(DataError::NoData(String::new()));
        }
        let (range_param, interval_param) = ChartRange::D1.yahoo_params();
        let payload = self.fetch_chart_value(trimmed, range_param, interval_param)?;
        let view = parse_chart_view(&payload)?;
        build_snapshot(&view, trimmed, now_ms)
    }
}

// ---------------------------------------------------------------------------
// Constants & small helpers
// ---------------------------------------------------------------------------

const HOSTS: [&str; 2] = ["query1.finance.yahoo.com", "query2.finance.yahoo.com"];
const BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// Retries after the initial attempt (so up to 4 requests per host, primary host only).
const MAX_RETRIES: usize = 3;
/// 1s, then doubling per retry: 1s / 2s / 4s.
const BACKOFF_BASE_MS: u64 = 1000;
/// Hard cap on concurrent in-flight symbol requests.
const MAX_IN_FLIGHT: usize = 4;
const DAY_MS: i64 = 86_400_000;

enum Attempt {
    Ok(Value),
    Retry(DataError),
    Fatal(DataError),
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn cache_key(symbol: &str) -> String {
    symbol.trim().to_ascii_uppercase()
}

/// Yahoo sends epoch SECONDS in `timestamp` and `regularMarketTime`. Values below
/// 1e11 are treated as seconds (1e11 s is year 5138; 1e11 ms is 1973), larger ones as ms.
fn normalize_ts_ms(ts: i64) -> i64 {
    if ts.abs() < 100_000_000_000 {
        ts.saturating_mul(1000)
    } else {
        ts
    }
}

/// Build a DataError from a non-success HTTP status + body.
fn error_from_http(status: u16, body: &str) -> DataError {
    if status == 429 {
        return DataError::RateLimited;
    }
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(desc) = v
            .pointer("/chart/error/description")
            .and_then(|d| d.as_str())
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            return DataError::Api(format!("HTTP {status}: {desc}"));
        }
    }
    let snippet: String = body.trim().chars().take(160).collect();
    DataError::Http {
        status,
        message: snippet,
    }
}

/// Build a DataError from a `chart.error` object.
fn api_error(err: &Value) -> DataError {
    let code = match err.get("code") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    };
    let desc = err
        .get("description")
        .and_then(|d| d.as_str())
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .unwrap_or("unknown error");
    if code.is_empty() {
        DataError::Api(desc.to_string())
    } else {
        DataError::Api(format!("{desc} ({code})"))
    }
}

// ---------------------------------------------------------------------------
// Typed deserialization shapes (all optional; gaps filled from Value)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct RawChartResult {
    meta: Option<RawMeta>,
    timestamp: Option<Vec<Option<i64>>>,
    indicators: Option<RawIndicators>,
}

#[derive(Debug, Deserialize)]
struct RawMeta {
    symbol: Option<String>,
    #[serde(rename = "shortName")]
    short_name: Option<String>,
    #[serde(rename = "longName")]
    long_name: Option<String>,
    currency: Option<String>,
    #[serde(rename = "exchangeName")]
    exchange_name: Option<String>,
    #[serde(rename = "fullExchangeName")]
    full_exchange_name: Option<String>,
    #[serde(rename = "regularMarketPrice")]
    regular_market_price: Option<f64>,
    #[serde(rename = "chartPreviousClose")]
    chart_previous_close: Option<f64>,
    #[serde(rename = "previousClose")]
    previous_close: Option<f64>,
    #[serde(rename = "preMarketPrice")]
    pre_market_price: Option<f64>,
    #[serde(rename = "postMarketPrice")]
    post_market_price: Option<f64>,
    #[serde(rename = "regularMarketTime")]
    regular_market_time: Option<i64>,
    #[serde(rename = "instrumentType")]
    instrument_type: Option<String>,
    #[serde(rename = "currentTradingPeriod")]
    current_trading_period: Option<RawTradingPeriods>,
}

#[derive(Debug, Deserialize)]
struct RawTradingPeriods {
    pre: Option<RawPeriod>,
    regular: Option<RawPeriod>,
    post: Option<RawPeriod>,
}

#[derive(Debug, Deserialize)]
struct RawPeriod {
    start: Option<i64>,
    end: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct RawIndicators {
    quote: Option<Vec<Option<RawQuote>>>,
}

#[derive(Debug, Deserialize)]
struct RawQuote {
    close: Option<Vec<Option<f64>>>,
}

// ---------------------------------------------------------------------------
// Value fallback readers
// ---------------------------------------------------------------------------

fn v_get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.get(key).filter(|x| !x.is_null())
}

fn v_f64(v: Option<&Value>) -> Option<f64> {
    let x = v?;
    let f = x
        .as_f64()
        .or_else(|| x.as_str().and_then(|s| s.trim().parse::<f64>().ok()))?;
    f.is_finite().then_some(f)
}

fn v_i64(v: Option<&Value>) -> Option<i64> {
    let x = v?;
    x.as_i64()
        .or_else(|| {
            x.as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f as i64)
        })
        .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn v_str(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?.trim();
    (!s.is_empty()).then(|| s.to_string())
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Time-independent parse of one chart response.
#[derive(Debug, Clone, Default)]
struct ChartView {
    symbol: String,
    name: String,
    currency: String,
    exchange: String,
    /// Exchange UTC offset (meta.gmtoffset), seconds.
    gmtoffset_sec: i32,
    /// true when meta.instrumentType == "INDEX" — indices have no extended
    /// hours; skip post/pre extraction so rows never show an AH line.
    is_index: bool,
    regular_price: Option<f64>,
    /// chartPreviousClose, falling back to previousClose.
    prev_close: Option<f64>,
    pre_market_price: Option<f64>,
    post_market_price: Option<f64>,
    regular_market_time_s: Option<i64>,
    /// Session windows (UTC epoch-ms), realigned to the trading day the candles cover.
    windows: SessionWindows,
    /// Every usable close in the response, ascending by time.
    candles: Vec<Candle>,
}

/// `(start_ms, end_ms)` for one trading period. See the module comment: Yahoo's `start` and
/// `end` are already UTC epoch seconds (verified against the fixture), so gmtoffset is NOT
/// added here; the conversion is a plain seconds -> milliseconds scaling.
fn period_bounds_ms(typed: Option<&RawPeriod>, value: Option<&Value>) -> Option<(i64, i64)> {
    let start_s = typed
        .and_then(|p| p.start)
        .or_else(|| v_i64(value.and_then(|v| v_get(v, "start"))))?;
    let end_s = typed
        .and_then(|p| p.end)
        .or_else(|| v_i64(value.and_then(|v| v_get(v, "end"))))?;
    if start_s <= 0 || end_s <= start_s {
        return None;
    }
    Some((start_s.saturating_mul(1000), end_s.saturating_mul(1000)))
}

/// Convert `meta.currentTradingPeriod` into UTC epoch-ms `SessionWindows`.
fn windows_from(typed: Option<&RawTradingPeriods>, value: Option<&Value>) -> SessionWindows {
    let one = |key: &str, tp: Option<&RawPeriod>| {
        period_bounds_ms(tp, value.and_then(|v| v_get(v, key)))
    };
    SessionWindows {
        pre: one("pre", typed.and_then(|p| p.pre.as_ref())),
        regular: one("regular", typed.and_then(|p| p.regular.as_ref())),
        post: one("post", typed.and_then(|p| p.post.as_ref())),
    }
}

/// Realign `raw` windows to the trading day the candle series actually covers. See the
/// module comment ("DAY REALIGNMENT"). Returns `raw` unchanged when there are no candles,
/// no windows, or no day shift that captures any candle.
fn align_windows_to_candles(raw: SessionWindows, candles: &[Candle]) -> SessionWindows {
    if candles.is_empty() {
        return raw;
    }
    let all = [raw.pre, raw.regular, raw.post];
    let Some(day_start) = all.iter().flatten().map(|w| w.0).min() else {
        return raw;
    };
    let Some(day_end) = all.iter().flatten().map(|w| w.1).max() else {
        return raw;
    };
    if day_end <= day_start {
        return raw;
    }
    let mut best: Option<(i64, usize)> = None; // (day shift, candles captured)
    for k in -7i64..=1 {
        let shift = k.saturating_mul(DAY_MS);
        let lo = day_start.saturating_add(shift);
        let hi = day_end.saturating_add(shift);
        let score = candles
            .iter()
            .filter(|c| c.t_ms >= lo && c.t_ms < hi)
            .count();
        if score == 0 {
            continue;
        }
        let better = match best {
            None => true,
            Some((bk, bs)) => score > bs || (score == bs && k.abs() < bk.abs()),
        };
        if better {
            best = Some((k, score));
        }
    }
    match best {
        Some((k, _)) if k != 0 => {
            let shift = k * DAY_MS;
            let add = |w: Option<(i64, i64)>| {
                w.map(|(s, e)| (s.saturating_add(shift), e.saturating_add(shift)))
            };
            SessionWindows {
                pre: add(raw.pre),
                regular: add(raw.regular),
                post: add(raw.post),
            }
        }
        _ => raw,
    }
}

/// Parse a full chart JSON payload into a `ChartView`.
fn parse_chart_view(payload: &Value) -> Result<ChartView, DataError> {
    let chart = payload
        .get("chart")
        .filter(|c| c.is_object())
        .ok_or_else(|| DataError::Parse("response has no `chart` object".into()))?;

    let result_is_usable = chart
        .get("result")
        .and_then(|r| r.as_array())
        .and_then(|a| a.first())
        .map(|r| r.is_object())
        .unwrap_or(false);

    if let Some(err) = chart.get("error").filter(|e| !e.is_null()) {
        if !result_is_usable {
            return Err(api_error(err));
        }
    }

    let result = chart
        .get("result")
        .and_then(|r| r.as_array())
        .and_then(|a| a.first())
        .filter(|r| r.is_object())
        .ok_or_else(|| DataError::Parse("chart.result is empty".into()))?;

    // Typed attempt first; if the shape surprises serde we still parse field-by-field
    // from the raw Value below.
    let typed: Option<RawChartResult> = serde_json::from_value::<RawChartResult>(result.clone()).ok();
    let tmeta: Option<&RawMeta> = typed.as_ref().and_then(|t| t.meta.as_ref());
    let meta_v: Option<&Value> = result.get("meta").filter(|m| m.is_object());

    let pick_str = |typed_val: Option<&String>, key: &str| -> Option<String> {
        typed_val
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| v_str(meta_v.and_then(|m| v_get(m, key))))
    };
    let pick_f64 = |typed_val: Option<f64>, key: &str| -> Option<f64> {
        typed_val
            .filter(|f| f.is_finite())
            .or_else(|| v_f64(meta_v.and_then(|m| v_get(m, key))))
    };

    let symbol = pick_str(tmeta.and_then(|m| m.symbol.as_ref()), "symbol").unwrap_or_default();
    let short_name = pick_str(tmeta.and_then(|m| m.short_name.as_ref()), "shortName");
    let long_name = pick_str(tmeta.and_then(|m| m.long_name.as_ref()), "longName");
    let name = short_name.or(long_name).unwrap_or_default();
    let currency =
        pick_str(tmeta.and_then(|m| m.currency.as_ref()), "currency").unwrap_or_else(|| "USD".to_string());
    let exchange_name = pick_str(tmeta.and_then(|m| m.exchange_name.as_ref()), "exchangeName");
    let full_exchange_name =
        pick_str(tmeta.and_then(|m| m.full_exchange_name.as_ref()), "fullExchangeName");
    let exchange = exchange_name.or(full_exchange_name).unwrap_or_default();

    let regular_price = pick_f64(
        tmeta.and_then(|m| m.regular_market_price),
        "regularMarketPrice",
    );
    let chart_prev = pick_f64(
        tmeta.and_then(|m| m.chart_previous_close),
        "chartPreviousClose",
    );
    let previous_close = pick_f64(tmeta.and_then(|m| m.previous_close), "previousClose");
    let prev_close = chart_prev.or(previous_close);
    let pre_market_price = pick_f64(tmeta.and_then(|m| m.pre_market_price), "preMarketPrice");
    let post_market_price = pick_f64(tmeta.and_then(|m| m.post_market_price), "postMarketPrice");
    let regular_market_time_s = tmeta
        .and_then(|m| m.regular_market_time)
        .or_else(|| v_i64(meta_v.and_then(|m| v_get(m, "regularMarketTime"))));

    // Exchange UTC offset (seconds) — for local-time hover labels only.
    let gmtoffset_sec = v_i64(meta_v.and_then(|m| v_get(m, "gmtoffset")))
        .or_else(|| {
            v_i64(
                meta_v
                    .and_then(|m| v_get(m, "currentTradingPeriod"))
                    .and_then(|tp| v_get(tp, "regular"))
                    .and_then(|r| v_get(r, "gmtoffset")),
            )
        })
        .unwrap_or(0)
        .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let is_index = pick_str(tmeta.and_then(|m| m.instrument_type.as_ref()), "instrumentType")
        .map(|t| t.eq_ignore_ascii_case("INDEX"))
        .unwrap_or(false);

    // Session windows from meta.currentTradingPeriod.
    let typed_periods = tmeta.and_then(|m| m.current_trading_period.as_ref());
    let periods_v = meta_v.and_then(|m| v_get(m, "currentTradingPeriod"));
    let raw_windows = windows_from(typed_periods, periods_v);

    // Timestamps (epoch seconds) and closes.
    let timestamps: Vec<Option<i64>> = match typed.as_ref().and_then(|t| t.timestamp.as_ref()) {
        Some(ts) => ts.clone(),
        None => result
            .get("timestamp")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().map(|x| v_i64(Some(x))).collect())
            .unwrap_or_default(),
    };

    let closes: Vec<Option<f64>> = typed
        .as_ref()
        .and_then(|t| t.indicators.as_ref())
        .and_then(|i| i.quote.as_ref())
        .and_then(|q| q.first())
        .and_then(|q| q.as_ref())
        .and_then(|q| q.close.as_ref())
        .map(|c| {
            c.iter()
                .map(|x| x.filter(|f| f.is_finite()))
                .collect::<Vec<Option<f64>>>()
        })
        .or_else(|| {
            result
                .pointer("/indicators/quote/0/close")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().map(|x| v_f64(Some(x))).collect())
        })
        .unwrap_or_default();

    let mut candles: Vec<Candle> = Vec::new();
    for (i, ts) in timestamps.iter().enumerate() {
        let Some(t_s) = ts else { continue };
        let Some(Some(price)) = closes.get(i) else {
            continue;
        };
        if !price.is_finite() || *price <= 0.0 {
            continue;
        }
        candles.push(Candle {
            t_ms: normalize_ts_ms(*t_s),
            price: *price,
        });
    }
    candles.sort_by_key(|c| c.t_ms);

    let windows = align_windows_to_candles(raw_windows, &candles);

    Ok(ChartView {
        symbol,
        name,
        currency,
        exchange,
        gmtoffset_sec,
        is_index,
        regular_price,
        prev_close,
        pre_market_price,
        post_market_price,
        regular_market_time_s,
        windows,
        candles,
    })
}

// ---------------------------------------------------------------------------
// Snapshot / session building
// ---------------------------------------------------------------------------

/// Close of the last candle inside `window` (`[start, end)`), if any.
fn last_close_in(candles: &[Candle], window: Option<(i64, i64)>) -> Option<f64> {
    let (s, e) = window?;
    candles
        .iter()
        .rev()
        .find(|c| c.t_ms >= s && c.t_ms < e)
        .map(|c| c.price)
}

/// Turn a parsed chart view into a `QuoteSnapshot` as of `now_ms` (UTC epoch-ms).
fn build_snapshot(
    view: &ChartView,
    symbol_hint: &str,
    now_ms: i64,
) -> Result<QuoteSnapshot, DataError> {
    let symbol = if view.symbol.is_empty() {
        symbol_hint.trim().to_ascii_uppercase()
    } else {
        view.symbol.clone()
    };

    let regular_price = view
        .regular_price
        .or_else(|| last_close_in(&view.candles, view.windows.regular))
        .or_else(|| view.candles.last().map(|c| c.price))
        .filter(|p| p.is_finite() && *p > 0.0)
        .ok_or_else(|| DataError::NoData(symbol.clone()))?;

    let regular_prev_close = view
        .prev_close
        .filter(|p| p.is_finite() && *p > 0.0)
        .unwrap_or(regular_price);

    let session = classify_session(now_ms, &view.windows);

    // Extended-hours base follows the updated `QuoteSnapshot::extended_prev_close` docs:
    // post-market (and Closed with a post quote) uses TODAY's regular close
    // (`regular_price`); pre-market uses the PRIOR close (`regular_prev_close`).
    // While Closed after the post session, keep the last after-hours price so the UI can
    // still show "After hours ..." (see session::secondary_line). Regular hours show none.
    let post_price = last_close_in(&view.candles, view.windows.post)
        .or(view.post_market_price)
        .filter(|p| p.is_finite() && *p > 0.0);
    let pre_price = last_close_in(&view.candles, view.windows.pre)
        .or(view.pre_market_price)
        .filter(|p| p.is_finite() && *p > 0.0);
    let (extended_price, extended_prev_close) = if view.is_index {
        // Indices have no extended-hours trading; any post-window candles
        // just repeat the official close.
        (None, None)
    } else {
        match session {
            MarketSession::PostMarket | MarketSession::Closed => {
                (post_price, post_price.map(|_| regular_price))
            }
            MarketSession::PreMarket => (pre_price, pre_price.map(|_| regular_prev_close)),
            MarketSession::Regular => (None, None),
        }
    };

    let spark: Vec<Candle> = match view.windows.regular {
        Some((s, e)) => view
            .candles
            .iter()
            .copied()
            .filter(|c| c.t_ms >= s && c.t_ms < e)
            .collect(),
        None => view.candles.clone(),
    };

    let last_updated_ms = view
        .regular_market_time_s
        .map(normalize_ts_ms)
        .or_else(|| view.candles.last().map(|c| c.t_ms));

    let name = if view.name.is_empty() {
        symbol.clone()
    } else {
        view.name.clone()
    };

    Ok(QuoteSnapshot {
        symbol,
        name,
        currency: view.currency.clone(),
        exchange: view.exchange.clone(),
        regular_price,
        regular_prev_close,
        market_cap: None, // not present in the chart response
        extended_price,
        extended_prev_close,
        session,
        windows: view.windows,
        gmtoffset_sec: view.gmtoffset_sec,
        stale: false,
        last_updated_ms,
        spark,
    })
}

// ---------------------------------------------------------------------------
// Cache merge
// ---------------------------------------------------------------------------

/// Merge per-symbol fetch results with the in-memory cache.
///
/// - Success -> cache it, return fresh (`stale = false`).
/// - Failure with a cached copy -> return the cached copy with `stale = true`; symbol is
///   still reported in `failed_symbols`.
/// - Failure without a cached copy -> symbol is reported in `failed_symbols` only.
/// - If nothing can be returned at all -> `Err(last error)`.
fn merge_with_cache(
    cache: &Mutex<HashMap<String, QuoteSnapshot>>,
    results: Vec<(String, Result<QuoteSnapshot, DataError>)>,
) -> Result<(Vec<QuoteSnapshot>, Vec<String>), DataError> {
    let mut guard = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut snapshots: Vec<QuoteSnapshot> = Vec::with_capacity(results.len());
    let mut failed: Vec<String> = Vec::new();
    let mut last_err: Option<DataError> = None;

    for (symbol, result) in results {
        match result {
            Ok(mut snap) => {
                snap.stale = false;
                guard.insert(cache_key(&symbol), snap.clone());
                snapshots.push(snap);
            }
            Err(err) => {
                failed.push(symbol.clone());
                if let Some(mut cached) = guard.get(&cache_key(&symbol)).cloned() {
                    cached.stale = true;
                    snapshots.push(cached);
                }
                last_err = Some(err);
            }
        }
    }

    if snapshots.is_empty() && !failed.is_empty() {
        return Err(last_err.unwrap_or_else(|| DataError::NoData("no symbols fetched".into())));
    }
    Ok((snapshots, failed))
}

// ---------------------------------------------------------------------------
// Tests (use the recorded real response in tests/fixtures/chart_aapl.json)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Real response captured once from
    /// https://query1.finance.yahoo.com/v8/finance/chart/AAPL?range=1d&interval=5m&includePrePost=true
    /// on 2026-12-18 ~07:50 UTC. 193 candles for the 2026-12-17 session (Dec 17 09:00Z pre
    /// open .. Dec 18 01:00Z post close); meta windows already rolled to the Dec 18 session.
    const AAPL_FIXTURE: &str = include_str!("../../tests/fixtures/chart_aapl.json");

    fn aapl_payload() -> Value {
        serde_json::from_str(AAPL_FIXTURE).expect("fixture must be valid JSON")
    }

    fn aapl_view() -> ChartView {
        parse_chart_view(&aapl_payload()).expect("fixture must parse")
    }

    fn approx(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-6,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn fixture_meta_fields_parse() {
        let p = aapl_payload();
        let view = aapl_view();

        assert_eq!(view.symbol, "AAPL");
        assert_eq!(view.name, "Apple Inc.");
        assert_eq!(view.currency, "USD");
        assert_eq!(view.exchange, "NMS");
        assert_eq!(view.regular_price, Some(328.73));
        assert_eq!(view.prev_close, Some(326.57));
        assert_eq!(view.regular_market_time_s, Some(1_797_541_201));
        assert_eq!(view.pre_market_price, None);
        assert_eq!(view.post_market_price, None);

        assert_eq!(view.candles.len(), 193);
        assert_eq!(
            view.candles[0],
            Candle {
                t_ms: 1_797_498_000_000,
                price: 328.05
            }
        );
        assert_eq!(
            *view.candles.last().unwrap(),
            Candle {
                t_ms: 1_797_555_597_000,
                price: 329.6835
            }
        );

        // The typed deserialization path succeeds on the real fixture.
        let typed: RawChartResult =
            serde_json::from_value(p["chart"]["result"][0].clone()).expect("typed parse");
        assert_eq!(typed.meta.unwrap().symbol.as_deref(), Some("AAPL"));
    }

    #[test]
    fn fixture_meta_windows_are_utc_epoch_ms() {
        let p = aapl_payload();
        let periods = &p["chart"]["result"][0]["meta"]["currentTradingPeriod"];

        // Meta windows as reported: the Dec 18 session (already rolled to "next day").
        let raw = windows_from(None, Some(periods));
        assert_eq!(raw.pre, Some((1_797_584_400_000, 1_797_604_200_000)));
        assert_eq!(raw.regular, Some((1_797_604_200_000, 1_797_627_600_000)));
        assert_eq!(raw.post, Some((1_797_627_600_000, 1_797_642_000_000)));

        // regular.start = 1797604200 s = 14:30:00 UTC = 09:30 EST (gmtoffset -18000).
        // i.e. start/end are already true UTC epoch seconds; gmtoffset must NOT be added.
        assert_eq!(1_797_604_200i64 % 86_400, 52_200); // 52200 s = 14.5 h
        assert_eq!(1_797_627_600i64 % 86_400, 75_600); // 75600 s = 21.0 h

        // Typed path yields identical windows.
        let typed_meta: RawMeta =
            serde_json::from_value(p["chart"]["result"][0]["meta"].clone()).unwrap();
        assert_eq!(
            windows_from(typed_meta.current_trading_period.as_ref(), Some(periods)),
            raw
        );
    }

    #[test]
    fn fixture_windows_realign_to_candle_day() {
        let view = aapl_view();
        // The fixture's meta windows are for Dec 18, but the candles are the Dec 17
        // session, so windows are shifted back exactly one day (Dec 17 09:00Z pre open,
        // 14:30Z regular open, 21:00Z regular close, Dec 18 01:00Z post close).
        assert_eq!(view.windows.pre, Some((1_797_498_000_000, 1_797_517_800_000)));
        assert_eq!(
            view.windows.regular,
            Some((1_797_517_800_000, 1_797_541_200_000))
        );
        assert_eq!(view.windows.post, Some((1_797_541_200_000, 1_797_555_600_000)));
    }

    #[test]
    fn fixture_snapshot_during_post_market() {
        let view = aapl_view();
        // 2026-12-18 00:30:00 UTC = Dec 17 19:30 EST -> inside the post-market window.
        let now_ms = 1_797_553_800_000;
        let q = build_snapshot(&view, "aapl", now_ms).expect("snapshot");

        assert_eq!(q.symbol, "AAPL");
        assert_eq!(q.name, "Apple Inc.");
        assert_eq!(q.currency, "USD");
        assert_eq!(q.exchange, "NMS");
        assert_eq!(q.regular_price, 328.73);
        assert_eq!(q.regular_prev_close, 326.57);
        assert_eq!(q.session, MarketSession::PostMarket);
        assert_eq!(q.windows, view.windows);
        assert_eq!(q.last_updated_ms, Some(1_797_541_201_000));
        assert!(!q.stale);
        assert_eq!(q.market_cap, None);

        // Extended price = close of the LAST candle inside the post window
        // (window is [21:00:00Z, 01:00:00Z); last candle is stamped 00:59:57Z).
        assert_eq!(q.extended_price, Some(329.6835));
        assert_eq!(q.extended_prev_close, Some(328.73));

        // Primary number: regular-session change vs previous regular close.
        approx(q.regular_change_pct().unwrap(), 0.661420);
        // Secondary: after-hours move measured from the regular close.
        approx(q.extended_change_pct().unwrap(), 0.290056);

        // Sparkline: only the regular-session candles, [14:30Z, 21:00Z) -> 78 five-minute bars.
        assert_eq!(q.spark.len(), 78);
        assert_eq!(
            q.spark[0],
            Candle {
                t_ms: 1_797_517_800_000,
                price: 325.3949890136719
            }
        );
        assert_eq!(
            *q.spark.last().unwrap(),
            Candle {
                t_ms: 1_797_540_900_000,
                price: 328.70001220703125
            }
        );
        assert!(q
            .spark
            .iter()
            .all(|c| c.t_ms >= 1_797_517_800_000 && c.t_ms < 1_797_541_200_000));
        // Pre/post candles are excluded from the sparkline.
        assert!(q.spark.iter().all(|c| c.price != 327.149 && c.price != 329.6835));
    }

    #[test]
    fn fixture_snapshot_during_regular_session() {
        let view = aapl_view();
        // 2026-12-17 19:26:40 UTC = 14:26:40 EST -> inside the regular window.
        let now_ms = 1_797_530_000_000;
        let q = build_snapshot(&view, "AAPL", now_ms).unwrap();

        assert_eq!(q.session, MarketSession::Regular);
        // Not in extended hours -> extended fields stay empty even though pre candles exist.
        assert_eq!(q.extended_price, None);
        assert_eq!(q.extended_prev_close, None);
        assert_eq!(q.extended_change_pct(), None);
        assert_eq!(q.spark.len(), 78);
    }

    #[test]
    fn fixture_snapshot_overnight_keeps_last_after_hours_move() {
        let view = aapl_view();
        // 2026-12-18 07:53:00 UTC = Dec 18 02:53 EST: after the post close, before pre open.
        let now_ms = 1_797_580_380_000;
        let q = build_snapshot(&view, "AAPL", now_ms).unwrap();

        assert_eq!(q.session, MarketSession::Closed);
        // Closed but the last post-market quote stays available so WP2-B's secondary line
        // keeps showing "After hours +0.29%" overnight / on weekends.
        assert_eq!(q.extended_price, Some(329.6835));
        assert_eq!(q.extended_prev_close, Some(328.73)); // TODAY's regular close, not prev close
        assert_eq!(super::super::session::secondary_line(&q), "After hours +0.29%");
        // Regular values and sparkline remain intact.
        assert_eq!(q.regular_price, 328.73);
        assert_eq!(q.regular_prev_close, 326.57);
        assert_eq!(q.spark.len(), 78);
    }

    #[test]
    fn post_market_secondary_matches_acceptance_scenario() {
        // Acceptance scenario from WP2-B: regular close 102.4 vs prior close 100.0
        // (+2.40%); the last post-market candle is 101.784, so the secondary line must
        // show "After hours -0.60%" measured from 102.4 (NOT from 100.0).
        let base = 1_780_000_000i64;
        let payload = json!({
            "chart": {
                "result": [{
                    "meta": {
                        "symbol": "ACME",
                        "shortName": "Acme Corp.",
                        "regularMarketPrice": 102.4,
                        "chartPreviousClose": 100.0,
                        "regularMarketTime": base + 1100,
                        "currentTradingPeriod": {
                            "pre": { "start": base, "end": base + 1000 },
                            "regular": { "start": base + 1000, "end": base + 2000 },
                            "post": { "start": base + 2000, "end": base + 4000 }
                        }
                    },
                    "timestamp": [base + 1000, base + 1100, base + 2000, base + 2500],
                    "indicators": { "quote": [{ "close": [100.0, 102.4, 102.3, 101.784] }] }
                }],
                "error": null
            }
        });
        let view = parse_chart_view(&payload).unwrap();
        // now inside the post window [base+2000s, base+4000s)
        let q = build_snapshot(&view, "ACME", (base + 3000) * 1000).unwrap();

        assert_eq!(q.session, MarketSession::PostMarket);
        assert_eq!(q.regular_price, 102.4);
        assert_eq!(q.regular_prev_close, 100.0);
        assert_eq!(q.extended_price, Some(101.784));
        assert_eq!(q.extended_prev_close, Some(102.4));
        assert_ne!(q.extended_prev_close, Some(q.regular_prev_close));
        approx(q.regular_change_pct().unwrap(), 2.4);
        approx(q.extended_change_pct().unwrap(), -0.6015625);

        let secondary = super::super::session::secondary_line(&q);
        assert_eq!(secondary, "After hours -0.60%");
        let row = super::super::session::row_display(
            &q,
            super::super::session::ChangeMode::PercentageChange,
        );
        assert_eq!(row.change, "+2.40%");
        assert!(row.gain);
        assert_eq!(row.secondary, "After hours -0.60%");

        // Directly constructed field shape pins the contract independent of parsing.
        let direct = QuoteSnapshot {
            regular_price: 102.4,
            regular_prev_close: 100.0,
            extended_price: Some(101.784),
            extended_prev_close: Some(102.4),
            session: MarketSession::PostMarket,
            ..Default::default()
        };
        approx(direct.extended_change_pct().unwrap(), -0.6015625);
    }

    #[test]
    fn snapshot_during_pre_market_uses_last_pre_candle() {
        // Windows describe "today"; candles cover today's pre-market and regular session.
        let base = 1_780_000_000i64; // arbitrary epoch seconds
        let payload = json!({
            "chart": {
                "result": [{
                    "meta": {
                        "symbol": "TEST",
                        "regularMarketPrice": 10.6,
                        "chartPreviousClose": 10.0,
                        "regularMarketTime": base + 1100,
                        "currentTradingPeriod": {
                            "pre": { "start": base, "end": base + 1000, "gmtoffset": 0 },
                            "regular": { "start": base + 1000, "end": base + 2000, "gmtoffset": 0 },
                            "post": { "start": base + 2000, "end": base + 4000, "gmtoffset": 0 }
                        }
                    },
                    "timestamp": [base + 100, base + 200, base + 1000, base + 1100],
                    "indicators": { "quote": [{ "close": [10.0, 10.4, 10.2, 10.6] }] }
                }],
                "error": null
            }
        });
        let view = parse_chart_view(&payload).unwrap();
        // now = inside the pre-market window.
        let q = build_snapshot(&view, "TEST", (base + 250) * 1000).unwrap();

        assert_eq!(q.session, MarketSession::PreMarket);
        assert_eq!(q.name, "TEST"); // no shortName/longName -> symbol placeholder
        assert_eq!(q.currency, "USD"); // default when meta omits it
        assert_eq!(q.exchange, "");
        assert_eq!(q.regular_price, 10.6);
        assert_eq!(q.regular_prev_close, 10.0);
        assert_eq!(q.extended_price, Some(10.4)); // last pre-market candle close
        // Pre-market base is the PRIOR regular close, not today's (not-yet-existing) close.
        assert_eq!(q.extended_prev_close, Some(10.0));
        approx(
            q.extended_change_pct().unwrap(),
            (10.4 - 10.0) / 10.0 * 100.0,
        );
        assert_eq!(q.spark.len(), 2); // regular-session candles only
        assert_eq!(
            q.spark[0],
            Candle {
                t_ms: (base + 1000) * 1000,
                price: 10.2
            }
        );
        assert_eq!(q.last_updated_ms, Some((base + 1100) * 1000));
    }

    #[test]
    fn windows_realign_when_trading_period_rolled_to_next_day() {
        let base = 1_780_000_000i64;
        let day = 86_400i64;
        // Meta windows are for day D+1; candles belong to day D.
        let payload = json!({
            "chart": {
                "result": [{
                    "meta": {
                        "symbol": "ROLL",
                        "regularMarketPrice": 20.0,
                        "chartPreviousClose": 19.0,
                        "currentTradingPeriod": {
                            "pre": { "start": base + day, "end": base + day + 1000 },
                            "regular": { "start": base + day + 1000, "end": base + day + 2000 },
                            "post": { "start": base + day + 2000, "end": base + day + 4000 }
                        }
                    },
                    "timestamp": [base, base + 500, base + 1000, base + 1500, base + 2000, base + 2500],
                    "indicators": { "quote": [{ "close": [18.0, 18.5, 20.0, 19.5, 19.8, 19.75] }] }
                }],
                "error": null
            }
        });
        let view = parse_chart_view(&payload).unwrap();
        assert_eq!(view.windows.pre, Some((base * 1000, (base + 1000) * 1000)));
        assert_eq!(
            view.windows.regular,
            Some(((base + 1000) * 1000, (base + 2000) * 1000))
        );
        assert_eq!(
            view.windows.post,
            Some(((base + 2000) * 1000, (base + 4000) * 1000))
        );

        // Inside the realigned post window -> last post candle close becomes extended price.
        let q = build_snapshot(&view, "ROLL", (base + 2500) * 1000).unwrap();
        assert_eq!(q.session, MarketSession::PostMarket);
        assert_eq!(q.extended_price, Some(19.75));
        assert_eq!(q.extended_prev_close, Some(20.0));
        assert_eq!(
            q.spark,
            vec![
                Candle {
                    t_ms: (base + 1000) * 1000,
                    price: 20.0
                },
                Candle {
                    t_ms: (base + 1500) * 1000,
                    price: 19.5
                }
            ]
        );
    }

    #[test]
    fn tolerant_parse_missing_fields_uses_defaults() {
        let payload = json!({
            "chart": { "result": [{ "meta": { "symbol": "TEST", "regularMarketPrice": 12.5 } }], "error": null }
        });
        let view = parse_chart_view(&payload).expect("minimal payload parses");
        assert_eq!(view.windows.pre, None);
        assert_eq!(view.windows.regular, None);
        assert_eq!(view.windows.post, None);
        assert!(view.candles.is_empty());
        assert_eq!(view.name, "");
        assert_eq!(view.prev_close, None);
        assert_eq!(view.currency, "USD");
        assert_eq!(view.exchange, "");

        let q = build_snapshot(&view, "test", 1_700_000_000_000).expect("snapshot from minimal meta");
        assert_eq!(q.symbol, "TEST");
        assert_eq!(q.name, "TEST");
        assert_eq!(q.regular_price, 12.5);
        assert_eq!(q.regular_prev_close, 12.5); // missing prev close -> price itself (0% change)
        assert_eq!(q.extended_price, None);
        assert_eq!(q.extended_prev_close, None);
        assert_eq!(q.session, MarketSession::Closed);
        assert!(q.spark.is_empty());
        assert_eq!(q.last_updated_ms, None);
        assert_eq!(q.market_cap, None);
        assert!(!q.stale);
        // With no regular window the sparkline would fall back to all candles (none here).
        approx(q.regular_change_pct().unwrap(), 0.0);
    }

    #[test]
    fn meta_without_any_price_is_no_data() {
        let payload = json!({
            "chart": { "result": [{ "meta": { "symbol": "NOPRICE" }, "timestamp": [], "indicators": {} }], "error": null }
        });
        let view = parse_chart_view(&payload).expect("view parses");
        let err = build_snapshot(&view, "NOPRICE", 0).unwrap_err();
        assert!(matches!(&err, DataError::NoData(s) if s == "NOPRICE"), "got {err:?}");
    }

    #[test]
    fn tolerant_parse_wrong_types_fall_back_to_value_reader() {
        // Wrong-typed fields force the typed struct to fail; the Value reader recovers
        // numeric strings, skips junk timestamps/nulls and never panics.
        let payload = json!({
            "chart": {
                "result": [{
                    "meta": {
                        "symbol": "WEIRD",
                        "shortName": 42,
                        "regularMarketPrice": "12.5",
                        "chartPreviousClose": null,
                        "currentTradingPeriod": "unexpected"
                    },
                    "timestamp": ["bad", 1_700_000_000, 1_700_000_300, null],
                    "indicators": { "quote": [{ "close": [null, "10.5", 11.0, 12.0] }] }
                }],
                "error": null
            }
        });
        let view = parse_chart_view(&payload).expect("tolerant of wrong types");
        assert_eq!(view.symbol, "WEIRD");
        assert_eq!(view.name, ""); // shortName was not a string
        assert_eq!(view.regular_price, Some(12.5));
        assert_eq!(view.prev_close, None);
        assert_eq!(view.regular_market_time_s, None);
        assert!(view.windows.pre.is_none() && view.windows.regular.is_none() && view.windows.post.is_none());
        assert_eq!(
            view.candles,
            vec![
                Candle {
                    t_ms: 1_700_000_000_000,
                    price: 10.5
                },
                Candle {
                    t_ms: 1_700_000_300_000,
                    price: 11.0
                }
            ]
        );

        let q = build_snapshot(&view, "WEIRD", 1_700_000_200_000).unwrap();
        assert_eq!(q.regular_price, 12.5);
        assert_eq!(q.regular_prev_close, 12.5);
        assert_eq!(q.spark.len(), 2); // no regular window known -> all candles
        assert_eq!(q.session, MarketSession::Closed);
        assert_eq!(q.last_updated_ms, Some(1_700_000_300_000)); // last candle fallback
    }

    #[test]
    fn chart_error_is_reported_as_api_error() {
        let payload = json!({
            "chart": {
                "result": null,
                "error": { "code": "Not Found", "description": "No data found, symbol may be delisted" }
            }
        });
        let err = parse_chart_view(&payload).unwrap_err();
        match &err {
            DataError::Api(msg) => {
                assert!(msg.contains("delisted"), "message was {msg}");
                assert!(msg.contains("Not Found"), "message was {msg}");
            }
            other => panic!("expected Api error, got {other:?}"),
        }
        assert!(err.to_string().contains("delisted"));
    }

    #[test]
    fn malformed_payloads_are_errors_not_panics() {
        let cases = [
            json!({}),
            json!({ "chart": null }),
            json!({ "chart": {} }),
            json!({ "chart": { "result": [] } }),
            json!({ "chart": { "result": [null] } }),
            json!({ "chart": { "result": ["nope"] } }),
        ];
        for payload in cases {
            let err = parse_chart_view(&payload).unwrap_err();
            assert!(matches!(err, DataError::Parse(_)), "got {err:?} for {payload}");
        }
    }

    #[test]
    fn http_error_mapping() {
        assert!(matches!(
            error_from_http(429, "Too Many Requests"),
            DataError::RateLimited
        ));
        let api = error_from_http(
            404,
            r#"{"chart":{"result":null,"error":{"code":"Not Found","description":"No data found, symbol may be delisted"}}}"#,
        );
        assert!(
            matches!(&api, DataError::Api(m) if m.contains("delisted") && m.contains("404")),
            "got {api:?}"
        );
        let generic = error_from_http(500, "oops");
        assert!(
            matches!(&generic, DataError::Http { status: 500, .. }),
            "got {generic:?}"
        );
    }

    #[test]
    fn windows_are_none_when_trading_period_is_incomplete() {
        // Missing pre/post, malformed regular (end <= start) -> None for those, valid kept.
        let periods = json!({
            "pre": { "start": 100, "end": 50 },
            "regular": { "start": 1_800_000_000, "end": 1_800_003_600 },
            "post": { "start": 1_800_003_600 }
        });
        let w = windows_from(None, Some(&periods));
        assert_eq!(w.pre, None);
        assert_eq!(
            w.regular,
            Some((1_800_000_000_000, 1_800_003_600_000))
        );
        assert_eq!(w.post, None);
        assert_eq!(windows_from(None, None), SessionWindows::default());
    }

    #[test]
    fn cache_fallback_marks_stale_and_reports_failures() {
        let cache: Mutex<HashMap<String, QuoteSnapshot>> = Mutex::new(HashMap::new());

        // First batch: one success, one failure with no cached copy.
        let good = QuoteSnapshot {
            symbol: "AAA".into(),
            name: "AAA".into(),
            regular_price: 10.0,
            regular_prev_close: 9.0,
            ..Default::default()
        };
        let (snaps, failed) = merge_with_cache(
            &cache,
            vec![
                ("AAA".to_string(), Ok(good)),
                ("BBB".to_string(), Err(DataError::RateLimited)),
            ],
        )
        .unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].symbol, "AAA");
        assert!(!snaps[0].stale);
        assert_eq!(failed, vec!["BBB".to_string()]);

        // Second batch: everything fails. AAA comes back from cache marked stale (even
        // when requested with different case); BBB is only reported in failed_symbols.
        let (snaps, failed) = merge_with_cache(
            &cache,
            vec![
                ("aaa".to_string(), Err(DataError::Network("offline".into()))),
                ("BBB".to_string(), Err(DataError::RateLimited)),
            ],
        )
        .unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].symbol, "AAA");
        assert!(snaps[0].stale);
        assert_eq!(snaps[0].regular_price, 10.0);
        assert_eq!(failed, vec!["aaa".to_string(), "BBB".to_string()]);

        // Total failure with an empty cache -> Err carrying the last error.
        let empty: Mutex<HashMap<String, QuoteSnapshot>> = Mutex::new(HashMap::new());
        let err = merge_with_cache(
            &empty,
            vec![("ZZZ".to_string(), Err(DataError::RateLimited))],
        )
        .unwrap_err();
        assert!(matches!(err, DataError::RateLimited), "got {err:?}");
    }

    #[test]
    fn empty_symbol_list_is_a_noop() {
        let client = YahooClient::new();
        let (snaps, failed) = client.fetch_snapshots(&[]).unwrap();
        assert!(snaps.is_empty());
        assert!(failed.is_empty());
        // A blank symbol cannot yield a snapshot and nothing is cached -> Err (total failure).
        let err = client.fetch_snapshots(&["  ".to_string()]).unwrap_err();
        assert!(matches!(err, DataError::NoData(_)), "got {err:?}");
    }
}
