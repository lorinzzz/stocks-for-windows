//! WP2-A OWNED FILE (Yahoo chart client). Do NOT edit any other file.
//!
//! Contract (orchestrator-fixed), as implemented here:
//!   pub struct YahooClient { ... }                       // owns a reqwest::blocking::Client + an in-memory cache
//!   impl YahooClient {
//!       pub fn new() -> Self;
//!       pub fn fetch_snapshots(&self, symbols: &[String]) -> Result<(Vec<QuoteSnapshot>, Vec<String>), DataError>;
//!       pub fn fetch_series_with_offset(&self, symbol: &str, range: ChartRange) -> Result<(Series, Option<i32>), DataError>;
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
//! - fetch_snapshots: ONE chart request per symbol with ChartRange::D1 ("5d", "5m",
//!   includePrePost=true) — a 5-day window, because Yahoo's "1d" range rolls over to the
//!   new trading day once pre-market opens (leaving only a few minutes of pre-market
//!   candles). That single response provides both the quote and the sparkline; the caller
//!   slices it back to the anchor session (see "D1 ANCHOR" below).
//!   Symbols are fetched in groups of at most MAX_IN_FLIGHT (=4) scoped threads.
//! - Retry: 429, 5xx and transport errors are retried up to 3 times with 1s/2s/4s backoff.
//!   4xx (other than 429) and malformed payloads are not retried.
//! - Cache: the last good QuoteSnapshot per symbol (keyed by upper-cased symbol) lives in a
//!   Mutex-protected map (64 entries unless the protected set needs more); callers
//!   protect the active watchlist plus selection via `YahooClient::set_protected_symbols`.
//!   If a symbol fails, its cached copy is returned with
//!   `stale = true` and the symbol is still listed in `failed_symbols`. If every symbol
//!   fails and the cache covers some of them, the result is
//!   `Ok((cached_stale_snapshots, failed_symbols))`; if nothing at all can be returned, the
//!   last error is returned as `Err`.
//! - Parse tolerantly: typed `#[derive(Deserialize)]` structs with Option fields are tried
//!   first; any field that is missing, null or wrongly typed falls back to a
//!   `serde_json::Value` reader. Missing fields become None/defaults, never a panic.
//! - Prev close: `regular_prev_close` = meta.previousClose first (the prior regular-session
//!   close), falling back to meta.chartPreviousClose. With the 5d/5m D1 payload
//!   chartPreviousClose is the close BEFORE the whole 5-day range (verified live:
//!   previousClose=326.57 vs chartPreviousClose=338.65), so it must only be a fallback.
//! - Sparkline: the regular-session candles of the ANCHOR session only (`[anchor_start,
//!   anchor_end)` from `anchor_regular_window`), i.e. the most recent completed-or-current
//!   regular session. Pre/post candles and earlier days in the 5d payload are excluded.
//!   If no anchor can be computed, the previous fallback applies (regular window bounds
//!   when known, else every candle).
//! - Extended price: the close of the last candle inside the relevant extended session's
//!   window (falling back to meta.preMarketPrice / meta.postMarketPrice).
//!     * PostMarket -> last candle in the post window; `extended_prev_close` =
//!       Some(regular_price) (TODAY's regular close, the acceptance-rule base).
//!     * Closed (after the post close / overnight / weekend, with post-session candles or
//!       meta.postMarketPrice present in the fetched session) -> the last post-market price
//!       is KEPT, `extended_prev_close` = Some(regular_price). WP2-B's `secondary_line`
//!       relies on this to keep showing "After hours −0.60%" beneath the regular number
//!       until a new pre-market quote replaces it.
//!     * PreMarket -> last candle in the pre window; `extended_prev_close` =
//!       Some(regular_price) — the MOST RECENT regular close (e.g. Friday
//!       pre-market moves are measured from Thursday's close).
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
//! DAY REALIGNMENT: Yahoo's `currentTradingPeriod` describes the exchange's current/next
//! session, which can be a different day than the prices/candles returned (the checked-in
//! fixture was fetched 2026-12-18 02:53 EST before Friday's pre-market opened: its 193
//! candles are Thursday's 09:00Z..01:00Z session while its windows are Friday's; on a
//! weekend they point at Monday). `align_windows_to_candles` therefore shifts all three
//! windows by a whole number of days (-7..=+1) until the LATEST candle falls inside the
//! shifted `[pre.start, post.end]` span (smallest |shift| wins); if no shift captures the
//! latest candle (no candles at all, or no windows) the raw windows are kept. This anchors
//! the windows to the session the latest prices belong to, which matters now that the D1
//! payload spans 5 days: a "most candles captured" rule would pick a full earlier day over
//! the partial current session. The realigned windows are what `QuoteSnapshot.windows`
//! exposes and what session classification and extended-price extraction use.
//!
//! D1 ANCHOR (5d/5m payload slicing): `anchor_session(view, now_ms)` gives the regular
//! session the 1D view belongs to. It first uses the payload's `meta.tradingPeriods`
//! regular sessions (the actual exchange sessions covered by the 5-day range, so market
//! holidays are absent and early closes carry their shortened end) and picks the latest
//! session that has already opened by `now_ms`. If the payload has no usable trading
//! periods it falls back to `anchor_regular_window(now_ms, gmtoffset_sec)`, a wall-clock
//! weekday 09:30–16:00 exchange-local heuristic:
//!   * now inside a weekday regular session -> that in-progress window;
//!   * otherwise the most recent COMPLETED weekday regular session strictly before now
//!     (walking back over Sat/Sun; at most 7 days).
//! The 1D series first slices the 5d candles to `[anchor_start, last candle]`
//! (falling back to every candle when the anchor is unavailable or captures nothing),
//! then applies the regular-session filter used by all intraday ranges.
//! `build_snapshot` builds `spark` ONLY from
//! `[anchor_start, anchor_end)` — the most recent completed-or-current regular session — so
//! the sparkline never shows pre-market noise or older days. Session-local time uses
//! `meta.gmtoffset` (UTC + gmtoffset_sec); DST transitions inside the 5-day look-back are
//! ignored (offset taken as constant — acceptable: at worst a boundary is an hour off for a
//! few days around a DST switch, and Yahoo's 5-minute bars still align in practice).
//! Without `meta.tradingPeriods`, a holiday weekday the weekday heuristic does not know
//! about has no candles in its window: the spark is empty and the D1 series falls back to
//! every candle (every regular session in the 5-day payload).
//!
//! RANGE SERIES ACCURACY (1W..ALL):
//! - Intraday series (D1/W1/M1) keep candles inside the reported actual sessions
//!   `[start, end)`, which drops pre/post ticks AND Yahoo's zero-volume phantom bar at the
//!   old close on early-close days, and handles DST, overnight futures, and 24-hour
//!   crypto/FX. The fixed current-session time-of-day band is only the fallback when
//!   `tradingPeriods` is absent or matches no candles.
//! - ALL uses an explicit full-history weekly request (`period1=-2208988800&period2=now&
//!   interval=1wk`); `range=max` is coarsened to 3-month bars starting in the mid-1980s.
//! - Weekly/monthly range queries can append the latest day bar after an aggregate bucket
//!   that already includes it (or a new live partial day). `fold_trailing_partial` merges
//!   a trailing bar in the same week/month into the previous bucket (latest close, widened
//!   high/low, deduplicated or added volume).
//! - Every candle keeps the payload's true `high`/`low` (falling back to close in stats),
//!   and `Series::chart_previous_close` exposes `meta.chartPreviousClose` as the multi-day
//!   period-change baseline.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::Datelike;
use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, USER_AGENT};
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;

use super::session::classify_session;
use super::types::{Candle, ChartRange, MarketSession, QuoteSnapshot, Series, SessionWindows};

/// Earliest epoch second Yahoo accepts for a full-history request (`1900-01-01Z`).
/// `period1=0` is clamped to 1970 and loses earlier index/fund history; a negative
/// value reaches the real start of the series (e.g. ^GSPC from 1927).
const ALL_HISTORY_PERIOD1_S: i64 = -2_208_988_800;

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
}

/// Upper bound on the last-good snapshot cache, matching the UI snapshot cache.
const LAST_GOOD_CACHE_CAP: usize = 64;

/// Bounded, recency-ordered last-good snapshot cache.
///
/// Entries are evicted oldest-first once `cap` is exceeded, except symbols in
/// `protected` (the active watchlist plus the current selection), which are
/// never dropped. A watchlist larger than `cap` is therefore kept whole; new
/// unprotected preview/search entries are evicted when no room is left.
struct LastGoodCache {
    entries: HashMap<String, QuoteSnapshot>,
    /// Cache keys, oldest first. Re-inserting a symbol moves it to the back.
    order: VecDeque<String>,
    /// Cache keys that must survive eviction.
    protected: HashSet<String>,
    cap: usize,
}

impl Default for LastGoodCache {
    fn default() -> Self {
        Self::with_cap(LAST_GOOD_CACHE_CAP)
    }
}

impl LastGoodCache {
    fn with_cap(cap: usize) -> Self {
        LastGoodCache {
            entries: HashMap::new(),
            order: VecDeque::new(),
            protected: HashSet::new(),
            cap,
        }
    }

    fn insert(&mut self, key: String, snapshot: QuoteSnapshot) {
        self.order.retain(|cached| cached != &key);
        self.order.push_back(key.clone());
        self.entries.insert(key, snapshot);
        self.prune();
    }

    fn get(&self, key: &str) -> Option<&QuoteSnapshot> {
        self.entries.get(key)
    }

    fn set_protected(&mut self, symbols: &[String]) {
        self.protected = symbols
            .iter()
            .map(|symbol| cache_key(symbol))
            .filter(|key| !key.is_empty())
            .collect();
        self.prune();
    }

    fn prune(&mut self) {
        while self.entries.len() > self.cap {
            let Some(index) = self
                .order
                .iter()
                .position(|key| !self.protected.contains(key))
            else {
                break;
            };
            if let Some(key) = self.order.remove(index) {
                self.entries.remove(&key);
            }
        }
    }
}

/// Yahoo v8 chart client (blocking HTTP + in-memory last-good snapshot cache).
pub struct YahooClient {
    http: Client,
    /// Last successful snapshot per symbol (key: trimmed, upper-cased symbol),
    /// bounded to `LAST_GOOD_CACHE_CAP` unprotected entries.
    cache: Mutex<LastGoodCache>,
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
            cache: Mutex::new(LastGoodCache::default()),
        }
    }

    /// Mark symbols whose last-good snapshots must be kept for stale fallback
    /// (the active watchlist plus the current selection). Replaces the
    /// previous set and immediately evicts excess unprotected entries.
    ///
    /// The cache is always bounded even if this is never called; protecting
    /// the active watchlist keeps its stale snapshots available when a later
    /// refresh fails after preview/search traffic.
    pub fn set_protected_symbols(&self, symbols: &[String]) {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_protected(symbols);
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

    /// Fetch the price series and the exchange UTC offset reported by the same
    /// chart response (`meta.gmtoffset`). The offset is `None` when the
    /// response did not include one, letting the caller fall back to a quote.
    pub fn fetch_series_with_offset(
        &self,
        symbol: &str,
        range: ChartRange,
    ) -> Result<(Series, Option<i32>), DataError> {
        let symbol = symbol.trim();
        if symbol.is_empty() {
            return Err(DataError::NoData(String::new()));
        }
        let now_ms = now_epoch_ms();
        // Charts show the regular session only; the quote snapshot below
        // still requests pre/post for the extended-hours line.
        let payload = if range == ChartRange::All {
            // `range=max` is coarsened to 3-month bars and drops IPO/early-index
            // history. An explicit period with weekly bars returns the full
            // series (AAPL back to 1980, ^GSPC back to 1927).
            let period = (ALL_HISTORY_PERIOD1_S, now_ms / 1000);
            self.fetch_chart_value(symbol, None, "1wk", Some(period), false)?
        } else {
            let (range_param, interval_param) = range.yahoo_params();
            self.fetch_chart_value(symbol, Some(range_param), interval_param, None, false)?
        };
        parse_series_payload(&payload, symbol, range, now_ms)
    }

    // -- HTTP ---------------------------------------------------------------

    fn build_url(
        host: &str,
        symbol: &str,
        range: Option<&str>,
        interval: &str,
        period: Option<(i64, i64)>,
        include_pre_post: bool,
    ) -> Result<Url, DataError> {
        let mut url = Url::parse(&format!("https://{host}"))
            .map_err(|e| DataError::Parse(format!("cannot build request URL: {e}")))?;
        url.path_segments_mut()
            .map_err(|_| DataError::Parse("cannot build request path".into()))?
            .push("v8")
            .push("finance")
            .push("chart")
            .push(symbol);
        {
            let mut query = url.query_pairs_mut();
            if let Some((period1, period2)) = period {
                query.append_pair("period1", &period1.to_string());
                query.append_pair("period2", &period2.to_string());
            } else if let Some(range) = range {
                query.append_pair("range", range);
            }
            query
                .append_pair("interval", interval)
                .append_pair("includePrePost", if include_pre_post { "true" } else { "false" });
        }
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
        range: Option<&str>,
        interval: &str,
        period: Option<(i64, i64)>,
        include_pre_post: bool,
    ) -> Result<Value, DataError> {
        let mut last_err: Option<DataError> = None;
        for (host_idx, host) in HOSTS.iter().enumerate() {
            let url = match Self::build_url(host, symbol, range, interval, period, include_pre_post) {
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
        // The snapshot needs pre/post prices for the extended-hours line.
        let payload =
            self.fetch_chart_value(trimmed, Some(range_param), interval_param, None, true)?;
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
    /// Whether the chart response actually reported `gmtoffset` (vs. the
    /// default 0), so callers can fall back to a cached quote when absent.
    gmtoffset_reported: bool,
    /// true when meta.instrumentType == "INDEX" — indices have no extended
    /// hours; skip post/pre extraction so rows never show an AH line.
    is_index: bool,
    regular_price: Option<f64>,
    /// chartPreviousClose, falling back to previousClose.
    prev_close: Option<f64>,
    /// The chart payload's own `chartPreviousClose` (close before the requested
    /// range), used as the multi-day period-change baseline.
    chart_prev_close: Option<f64>,
    pre_market_price: Option<f64>,
    post_market_price: Option<f64>,
    regular_market_time_s: Option<i64>,
    /// Session windows (UTC epoch-ms), realigned to the trading day the candles cover.
    windows: SessionWindows,
    /// Actual exchange regular sessions (UTC epoch-ms) from `meta.tradingPeriods`,
    /// ascending by start. Empty when the payload omits them or has an unknown shape.
    regular_sessions: Vec<(i64, i64)>,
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

/// Regular-session windows (UTC epoch-ms) reported in `meta.tradingPeriods`, ascending.
///
/// Yahoo sends two shapes for the same data: with `includePrePost=true` (snapshots)
/// `tradingPeriods` is an object `{pre, regular, post}` whose entries are arrays of
/// one-or-more `{start,end}` period objects (epoch seconds); with
/// `includePrePost=false` (detail series) it is the regular-period array itself.
/// Each listed entry is an actual exchange session, so holidays are absent and early
/// closes have their shortened end. Unknown shapes yield an empty list.
fn regular_sessions_from(meta_v: Option<&Value>) -> Vec<(i64, i64)> {
    let Some(periods) = meta_v.and_then(|m| v_get(m, "tradingPeriods")) else {
        return Vec::new();
    };
    let regular = if periods.is_object() {
        v_get(periods, "regular")
    } else {
        Some(periods)
    };
    let Some(entries) = regular.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut sessions: Vec<(i64, i64)> = Vec::new();
    for entry in entries {
        let list: &[Value] = match entry.as_array() {
            Some(list) => list.as_slice(),
            None => std::slice::from_ref(entry),
        };
        for period in list {
            let Some(start_s) = v_i64(period.get("start")) else { continue };
            let Some(end_s) = v_i64(period.get("end")) else { continue };
            if start_s <= 0 || end_s <= start_s {
                continue;
            }
            let window = (normalize_ts_ms(start_s), normalize_ts_ms(end_s));
            if window.1 > window.0 {
                sessions.push(window);
            }
        }
    }
    sessions.sort_by_key(|&(start, _)| start);
    sessions.dedup();
    sessions
}

/// Shift every window of `windows` by `shift_ms` (saturating).
fn shift_windows(windows: SessionWindows, shift_ms: i64) -> SessionWindows {
    let add = |w: Option<(i64, i64)>| {
        w.map(|(s, e)| (s.saturating_add(shift_ms), e.saturating_add(shift_ms)))
    };
    SessionWindows {
        pre: add(windows.pre),
        regular: add(windows.regular),
        post: add(windows.post),
    }
}

/// Realign `raw` windows to the trading day of the LATEST candle. See the module comment
/// ("DAY REALIGNMENT"). Returns `raw` unchanged when there are no candles, no windows, or
/// no whole-day shift (-7..=+1) that captures the latest candle inside `[pre.start,
/// post.end]`; among capturing shifts the smallest |shift| wins.
fn align_windows_to_candles(raw: SessionWindows, candles: &[Candle]) -> SessionWindows {
    let Some(last) = candles.last() else {
        return raw;
    };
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
    let mut best: Option<i64> = None;
    for k in -7i64..=1 {
        let shift = k.saturating_mul(DAY_MS);
        let lo = day_start.saturating_add(shift);
        let hi = day_end.saturating_add(shift);
        // `<= hi`: a candle stamped exactly at the post close still belongs to that day.
        if last.t_ms >= lo && last.t_ms <= hi {
            let better = match best {
                None => true,
                Some(bk) => k.abs() < bk.abs(),
            };
            if better {
                best = Some(k);
            }
        }
    }
    match best {
        Some(k) if k != 0 => shift_windows(raw, k * DAY_MS),
        _ => raw,
    }
}

/// Yahoo's exchange codes are terse ("NMS"); show the familiar market name
/// like Apple Stocks does. Unknown codes pass through unchanged.
fn display_exchange(raw: &str) -> String {
    let code = raw.trim();
    match code.to_ascii_uppercase().as_str() {
        "NMS" | "NGM" | "NCM" | "NASDAQ" | "NASDAQGS" | "NASDAQGM" | "NASDAQCM" => {
            "NASDAQ".to_string()
        }
        "NYQ" | "NYS" | "NYSE" => "NYSE".to_string(),
        "PCX" | "NYSEARCA" => "NYSE Arca".to_string(),
        "ASE" | "NYSEAMERICAN" => "NYSE American".to_string(),
        "BTS" | "BATS" => "BATS".to_string(),
        _ => code.to_string(),
    }
}

/// Yahoo's daily/weekly/monthly responses can leave the newest bar's `close`
/// null (while high/low/volume, or at least its timestamp, are present) even
/// though `meta.regularMarketPrice` already carries the session's price.
/// Aggregated payloads can also have a null-close bucket bar followed by a
/// non-null trailing partial bar, both inside the current week/month. Use the
/// meta price only when the bar and `regularMarketTime` fall in the same
/// calendar bucket for the payload's `dataGranularity`, so a stale earlier bar
/// never gets the current quote spliced onto it. Intraday ranges and bars with
/// a non-null close are left untouched.
fn trailing_meta_close(
    bar_t_s: i64,
    meta_t_s: i64,
    meta_price: f64,
    data_granularity: &str,
    offset_sec: i32,
) -> Option<f64> {
    if !meta_price.is_finite() || meta_price <= 0.0 {
        return None;
    }
    let offset_ms = (offset_sec as i64).checked_mul(1000)?;
    let local_day = |t_s: i64| {
        normalize_ts_ms(t_s)
            .checked_add(offset_ms)
            .map(|ms| ms.div_euclid(DAY_MS))
    };
    let bar_day = local_day(bar_t_s)?;
    let meta_day = local_day(meta_t_s)?;
    let same_bucket = match data_granularity {
        "1d" => bar_day == meta_day,
        "1wk" => monday_of(bar_day) == monday_of(meta_day),
        "1mo" => match (year_month_of(bar_day), year_month_of(meta_day)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        },
        _ => false,
    };
    same_bucket.then_some(meta_price)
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
    // from the raw Value below. Deserialize straight from the borrowed `Value` so
    // parsing never deep-copies the chart JSON.
    let typed: Option<RawChartResult> = RawChartResult::deserialize(result).ok();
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
    // Yahoo's shortName is sometimes cut mid-word ("Fidelity International
    // Index Fu"). When it is a prefix of longName, use the full one and let
    // the Text elements elide properly.
    let name = match (short_name, long_name) {
        (Some(short), Some(long))
            if long.starts_with(short.trim_end_matches([',', ' '])) =>
        {
            long
        }
        (Some(short), _) => short,
        (None, Some(long)) => long,
        (None, None) => String::new(),
    };
    let currency =
        pick_str(tmeta.and_then(|m| m.currency.as_ref()), "currency").unwrap_or_else(|| "USD".to_string());
    let exchange_name = pick_str(tmeta.and_then(|m| m.exchange_name.as_ref()), "exchangeName");
    let full_exchange_name =
        pick_str(tmeta.and_then(|m| m.full_exchange_name.as_ref()), "fullExchangeName");
    let exchange = display_exchange(&exchange_name.or(full_exchange_name).unwrap_or_default());

    let regular_price = pick_f64(
        tmeta.and_then(|m| m.regular_market_price),
        "regularMarketPrice",
    );
    // Prior regular-session close. `previousClose` first: with the 5d/5m D1 payload
    // `chartPreviousClose` is the close before the whole 5-day range (5 sessions ago), not
    // the previous regular close; the 1d range reported both identically.
    let chart_prev = pick_f64(
        tmeta.and_then(|m| m.chart_previous_close),
        "chartPreviousClose",
    );
    let previous_close = pick_f64(tmeta.and_then(|m| m.previous_close), "previousClose");
    let prev_close = previous_close.or(chart_prev);
    let chart_prev_close = chart_prev;
    let pre_market_price = pick_f64(tmeta.and_then(|m| m.pre_market_price), "preMarketPrice");
    let post_market_price = pick_f64(tmeta.and_then(|m| m.post_market_price), "postMarketPrice");
    let regular_market_time_s = tmeta
        .and_then(|m| m.regular_market_time)
        .or_else(|| v_i64(meta_v.and_then(|m| v_get(m, "regularMarketTime"))));

    // Exchange UTC offset (seconds) — for local-time hover labels only.
    let gmtoffset_raw = v_i64(meta_v.and_then(|m| v_get(m, "gmtoffset"))).or_else(|| {
        v_i64(
            meta_v
                .and_then(|m| v_get(m, "currentTradingPeriod"))
                .and_then(|tp| v_get(tp, "regular"))
                .and_then(|r| v_get(r, "gmtoffset")),
        )
    });
    let gmtoffset_reported = gmtoffset_raw.is_some();
    let gmtoffset_sec = gmtoffset_raw
        .unwrap_or(0)
        .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let is_index = pick_str(tmeta.and_then(|m| m.instrument_type.as_ref()), "instrumentType")
        .map(|t| t.eq_ignore_ascii_case("INDEX"))
        .unwrap_or(false);

    // Session windows from meta.currentTradingPeriod.
    let typed_periods = tmeta.and_then(|m| m.current_trading_period.as_ref());
    let periods_v = meta_v.and_then(|m| v_get(m, "currentTradingPeriod"));
    let raw_windows = windows_from(typed_periods, periods_v);

    // Parallel arrays of timestamps (epoch seconds), closes, and optional volumes.
    // Read them by reference from the payload: no timestamp/close/volume copies.
    let timestamps = result
        .get("timestamp")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let closes = result
        .pointer("/indicators/quote/0/close")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let volumes = result
        .pointer("/indicators/quote/0/volume")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let highs = result
        .pointer("/indicators/quote/0/high")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let lows = result
        .pointer("/indicators/quote/0/low")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let data_granularity = v_str(meta_v.and_then(|m| v_get(m, "dataGranularity"))).unwrap_or_default();

    let mut candles: Vec<Candle> = Vec::with_capacity(timestamps.len());
    for (i, ts) in timestamps.iter().enumerate() {
        let Some(t_s) = v_i64(Some(ts)) else { continue };
        let mut price = v_f64(closes.get(i)).filter(|p| p.is_finite() && *p > 0.0);
        if price.is_none() {
            if let (Some(meta_t), Some(meta_price)) = (regular_market_time_s, regular_price) {
                price = trailing_meta_close(
                    t_s,
                    meta_t,
                    meta_price,
                    &data_granularity,
                    gmtoffset_sec,
                );
            }
        }
        let Some(price) = price else {
            continue;
        };
        let volume = v_f64(volumes.get(i));
        let high = v_f64(highs.get(i)).filter(|v| v.is_finite() && *v > 0.0);
        let low = v_f64(lows.get(i)).filter(|v| v.is_finite() && *v > 0.0);
        candles.push(Candle {
            t_ms: normalize_ts_ms(t_s),
            price,
            volume,
            high,
            low,
        });
    }
    candles.sort_by_key(|c| c.t_ms);

    let windows = align_windows_to_candles(raw_windows, &candles);
    let regular_sessions = regular_sessions_from(meta_v);

    Ok(ChartView {
        symbol,
        name,
        currency,
        exchange,
        gmtoffset_sec,
        gmtoffset_reported,
        is_index,
        regular_price,
        prev_close,
        chart_prev_close,
        pre_market_price,
        post_market_price,
        regular_market_time_s,
        windows,
        regular_sessions,
        candles,
    })
}

/// Build a `Series` from a chart payload, also returning the reported
/// exchange UTC offset when the response included `meta.gmtoffset`.
fn parse_series_payload(
    payload: &Value,
    symbol: &str,
    range: ChartRange,
    now_ms: i64,
) -> Result<(Series, Option<i32>), DataError> {
    let view = parse_chart_view(payload)?;
    let resolved_symbol = if view.symbol.is_empty() {
        symbol.to_ascii_uppercase()
    } else {
        view.symbol.clone()
    };
    let candles = if range == ChartRange::D1 {
        // D1 arrives as a 5d/5m window (see ChartRange::yahoo_params); slice it back to
        // the anchor regular session's open through the latest candle.
        d1_series_candles(&view, now_ms)
    } else {
        view.candles.clone()
    };
    // Intraday payloads can include pre/post-market ticks and early-close
    // phantom bars. Filter against the reported actual sessions first; the
    // time-of-day band is only the fallback when tradingPeriods is absent.
    let mut candles = if matches!(range, ChartRange::D1 | ChartRange::W1 | ChartRange::M1) {
        regular_session_candles(
            candles,
            &view.regular_sessions,
            view.windows.regular,
            view.gmtoffset_sec,
            view.gmtoffset_reported,
        )
    } else {
        candles
    };
    // Yahoo range queries can append the latest session as an extra bar after
    // the current week/month bucket. Fold that partial bar into its bucket so
    // aggregated views end on the latest price without a duplicate bar.
    match range {
        ChartRange::Y2 | ChartRange::Y5 | ChartRange::All => {
            fold_trailing_partial(&mut candles, AggPeriod::Week, view.gmtoffset_sec);
        }
        ChartRange::Y10 => {
            fold_trailing_partial(&mut candles, AggPeriod::Month, view.gmtoffset_sec);
        }
        _ => {}
    }
    let offset = view.gmtoffset_reported.then_some(view.gmtoffset_sec);
    Ok((
        Series {
            symbol: resolved_symbol,
            range,
            candles,
            chart_previous_close: view.chart_prev_close,
        },
        offset,
    ))
}

// ---------------------------------------------------------------------------
// Snapshot / session building
// ---------------------------------------------------------------------------

/// Local-time start (09:30) and end (16:00) of the regular session, ms since local midnight.
const REGULAR_START_LOCAL_MS: i64 = 9 * 3_600_000 + 1_800_000;
const REGULAR_END_LOCAL_MS: i64 = 16 * 3_600_000;

/// The regular-session window `(start_ms, end_ms)` (UTC epoch-ms) that the 1D series and
/// the sparkline are anchored to, given `now_ms` and the exchange's UTC offset in seconds
/// (`meta.gmtoffset`; exchange local time = UTC + gmtoffset_sec).
///
/// - If `now` falls INSIDE a weekday 09:30–16:00 regular session (exchange local time),
///   returns that in-progress window.
/// - Otherwise returns the most recent COMPLETED weekday 09:30–16:00 regular session
///   strictly before `now`: walks back day by day, skipping Sat/Sun, up to 7 days.
///   (So Friday pre-market anchors to Thursday's completed session, mid-session Friday to
///   Friday, and Saturday/Sunday/Monday pre-open to Friday.)
/// - `None` when the arithmetic overflows ("nothing sane").
///
/// Approximation: `gmtoffset_sec` is held constant over the walk-back, so a DST transition
/// inside the 5-day look-back window is ignored (a boundary may be an hour off for a few
/// days around a DST switch; Yahoo's 5-minute bars still align in practice).
fn anchor_regular_window(now_ms: i64, gmtoffset_sec: i32) -> Option<(i64, i64)> {
    let offset_ms = (gmtoffset_sec as i64).checked_mul(1000)?;
    let local_now_ms = now_ms.checked_add(offset_ms)?;
    let local_day = local_now_ms.div_euclid(DAY_MS);
    let local_tod_ms = local_now_ms.rem_euclid(DAY_MS);
    // 1970-01-01 was a Thursday. Sunday = 0 .. Saturday = 6.
    let weekday = |day: i64| (day.rem_euclid(7) + 4).rem_euclid(7);
    let is_weekday = |day: i64| (1..=5).contains(&weekday(day));
    let to_utc_ms = |day: i64, tod_ms: i64| -> Option<i64> {
        day.checked_mul(DAY_MS)?
            .checked_add(tod_ms)?
            .checked_sub(offset_ms)
    };

    // 1. In progress: `now` inside today's (weekday) regular session.
    if is_weekday(local_day)
        && (REGULAR_START_LOCAL_MS..REGULAR_END_LOCAL_MS).contains(&local_tod_ms)
    {
        let start = to_utc_ms(local_day, REGULAR_START_LOCAL_MS)?;
        let end = to_utc_ms(local_day, REGULAR_END_LOCAL_MS)?;
        return Some((start, end));
    }

    // 2. Most recent completed weekday regular session strictly before now.
    for back in 0..=7i64 {
        let day = local_day.checked_sub(back)?;
        if !is_weekday(day) {
            continue;
        }
        let start = to_utc_ms(day, REGULAR_START_LOCAL_MS)?;
        let end = to_utc_ms(day, REGULAR_END_LOCAL_MS)?;
        if end <= now_ms {
            return Some((start, end));
        }
    }
    None
}

/// Regular-session anchor for the 1D view: the latest actual exchange session in
/// `meta.tradingPeriods` that has already opened by `now_ms` (skipping market holidays and
/// honoring early closes). Without usable trading periods, fall back to the wall-clock
/// weekday heuristic `anchor_regular_window`.
fn anchor_session(view: &ChartView, now_ms: i64) -> Option<(i64, i64)> {
    view.regular_sessions
        .iter()
        .copied()
        .filter(|&(start, end)| start <= now_ms && start < end)
        .max_by_key(|&(start, _)| start)
        .or_else(|| anchor_regular_window(now_ms, view.gmtoffset_sec))
}

/// D1 chart series from the 5d/5m payload: candles from the anchor session's open
/// through the latest candle (`[anchor_start, last candle]`). That includes the anchor
/// session's regular hours, its post-market and any later pre-market candles (e.g.
/// pre-market Friday: Thursday's regular open -> Thursday post -> Friday pre so far).
/// Falls back to every candle when no anchor can be computed, or when the slice would be
/// empty (e.g. a stale payload missing trading periods whose heuristic anchor holds none).
fn d1_series_candles(view: &ChartView, now_ms: i64) -> Vec<Candle> {
    if let Some((start, _end)) = anchor_session(view, now_ms) {
        let sliced: Vec<Candle> = view
            .candles
            .iter()
            .copied()
            .filter(|c| c.t_ms >= start)
            .collect();
        if !sliced.is_empty() {
            return sliced;
        }
    }
    view.candles.clone()
}

/// Drop pre/post-market ticks and early-close phantom bars from an intraday series.
///
/// Preferred path: keep candles inside any actual regular session reported in
/// `meta.tradingPeriods` (`[start, end)`). Those windows are exact UTC bounds,
/// so early closes, holidays, DST switches, overnight futures sessions and
/// 24-hour crypto/FX markets all filter correctly.
///
/// Fallback when no usable sessions are present: use the exchange's current
/// regular-session window to learn the local open and close times, then keep
/// candles inside that time-of-day band. A 24-hour market, an overnight
/// session, an unknown offset, or no window leaves the candles untouched.
fn regular_session_candles(
    candles: Vec<Candle>,
    sessions: &[(i64, i64)],
    regular: Option<(i64, i64)>,
    offset_sec: i32,
    offset_reported: bool,
) -> Vec<Candle> {
    if !sessions.is_empty() {
        let filtered: Vec<Candle> = candles
            .iter()
            .copied()
            .filter(|candle| sessions.iter().any(|&(s, e)| candle.t_ms >= s && candle.t_ms < e))
            .collect();
        if !filtered.is_empty() {
            return filtered;
        }
    }
    let Some((start, end)) = regular else {
        return candles;
    };
    if !offset_reported || end <= start || end - start >= 20 * 3600 * 1000 {
        return candles;
    }
    let offset = offset_sec as i64;
    let start_sec = (start / 1000 + offset).rem_euclid(86_400);
    let end_sec = (end / 1000 + offset).rem_euclid(86_400);
    if start_sec >= end_sec {
        // Overnight session: weekday boundaries are ambiguous; keep as-is.
        return candles;
    }
    // No weekday check: exchanges that trade Sunday-Thursday (Tadawul, TASE)
    // use the same time-of-day band, and Mon-Fri markets have no weekend
    // candles to keep anyway.
    let kept: Vec<Candle> = candles
        .iter()
        .copied()
        .filter(|candle| {
            let day_sec = (candle.t_ms / 1000 + offset).rem_euclid(86_400);
            (start_sec..end_sec).contains(&day_sec)
        })
        .collect();
    if kept.is_empty() {
        candles
    } else {
        kept
    }
}

/// Calendar granularity of an aggregated chart series.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AggPeriod {
    Week,
    Month,
}

/// Local calendar day containing `t_ms`, rounded to the nearest local midnight
/// so a bucket stamped at local midnight still lands on its day even when the
/// exchange's current `gmtoffset` differs by an hour from the bucket's date
/// (DST on the other side of the transition).
fn local_day_rounded(t_ms: i64, offset_ms: i64) -> i64 {
    let local = t_ms.saturating_add(offset_ms);
    let day = local.div_euclid(DAY_MS);
    let rem = local.rem_euclid(DAY_MS);
    if rem >= DAY_MS / 2 {
        day.saturating_add(1)
    } else {
        day
    }
}

/// Monday index for a local calendar day (1970-01-01 was a Thursday).
fn monday_of(local_day: i64) -> i64 {
    local_day.saturating_sub((local_day + 3).rem_euclid(7))
}

/// `(year, month)` for a local calendar day.
fn year_month_of(local_day: i64) -> Option<(i32, u32)> {
    // 1970-01-01 is CE day 719163 in chrono's proleptic Gregorian calendar.
    let ce_day = i32::try_from(local_day.checked_add(719_163)?).ok()?;
    let date = chrono::NaiveDate::from_num_days_from_ce_opt(ce_day)?;
    Some((date.year(), date.month()))
}

/// Whether `last_t` belongs to the same aggregation bucket as the previous
/// bucket stamped at `prev_t`.
fn same_aggregate_period(prev_t: i64, last_t: i64, period: AggPeriod, offset_ms: i64) -> bool {
    let last_local_day = local_day_rounded(last_t, offset_ms);
    let prev_day = local_day_rounded(prev_t, offset_ms);
    match period {
        AggPeriod::Week => {
            if monday_of(prev_day) == monday_of(last_local_day) {
                return true;
            }
            // Weekly buckets are normally Monday-stamped, but explicit-period
            // requests can anchor them on another weekday; a trailing day bar
            // inside the same bucket is still much closer than the next week.
            let gap = last_t.saturating_sub(prev_t);
            gap > 0 && gap.saturating_mul(2) < 13 * DAY_MS
        }
        AggPeriod::Month => match (year_month_of(prev_day), year_month_of(last_local_day)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        },
    }
}

/// Fold a trailing partial bar that shares the previous bar's week/month bucket
/// into that bucket. Keeps the bucket's timestamp, advances its close to the
/// latest price, widens high/low, and combines volume (summing only when the
/// tail is new information; a duplicate of an already-included day keeps the
/// larger volume so it is not double counted).
fn fold_trailing_partial(candles: &mut Vec<Candle>, period: AggPeriod, offset_sec: i32) {
    let offset_ms = (offset_sec as i64).saturating_mul(1000);
    while candles.len() >= 2 {
        let last = candles[candles.len() - 1];
        let prev = candles[candles.len() - 2];
        if !same_aggregate_period(prev.t_ms, last.t_ms, period, offset_ms) {
            break;
        }
        let prev_high = prev.high.unwrap_or(prev.price).max(prev.price);
        let prev_low = prev.low.unwrap_or(prev.price).min(prev.price);
        let last_high = last.high.unwrap_or(last.price).max(last.price);
        let last_low = last.low.unwrap_or(last.price).min(last.price);
        let same_close = (last.price - prev.price).abs() <= prev.price.abs() * 1e-4;
        let contained = last_high <= prev_high + prev_high.abs() * 1e-4
            && last_low >= prev_low - prev_low.abs() * 1e-4;
        let volume = match (prev.volume, last.volume) {
            (Some(a), Some(b)) => Some(if same_close && contained { a.max(b) } else { a + b }),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let merged = Candle {
            t_ms: prev.t_ms,
            price: last.price,
            volume,
            high: Some(prev_high.max(last_high)),
            low: Some(prev_low.min(last_low)),
        };
        candles.pop();
        if let Some(slot) = candles.last_mut() {
            *slot = merged;
        }
    }
}

/// Sparkline candles: ONLY the regular session of the anchor regular session
/// (`[anchor_start, anchor_end)`), i.e. the most recent completed-or-current regular
/// session. Pre/post candles and earlier days in the 5d payload are excluded. If no anchor
/// can be computed, the previous fallback applies: the realigned `windows.regular` bounds
/// when known, else every candle. (An anchor that captures no candles yields an empty
/// spark, not the fallback.)
fn spark_candles(view: &ChartView, now_ms: i64) -> Vec<Candle> {
    match anchor_session(view, now_ms).or(view.windows.regular) {
        Some((start, end)) => view
            .candles
            .iter()
            .copied()
            .filter(|c| c.t_ms >= start && c.t_ms < end)
            .collect(),
        None => view.candles.clone(),
    }
}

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
    // (`regular_price`); pre-market uses the MOST RECENT regular close, which
    // during pre-market is also `regular_price` (the anchor day's close) —
    // e.g. Friday pre-market moves are measured from Thursday's close.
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
            MarketSession::PreMarket => (pre_price, pre_price.map(|_| regular_price)),
            MarketSession::Regular => (None, None),
        }
    };

    // Sparkline: the regular session of the anchor session only (see spark_candles).
    let spark: Vec<Candle> = spark_candles(view, now_ms);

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
    cache: &Mutex<LastGoodCache>,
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
    /// (Live D1 fetches now request 5d/5m — see ChartRange::yahoo_params — but this capture
    /// still exercises every parser path; the 5-day shape is covered by synthesized payloads.)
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

    // ---- synthetic 5-day payloads ----------------------------------------
    // Week of Mon 2026-12-14 .. Fri 2026-12-18 in EST (gmtoffset -18000, i.e. no DST).
    // `MON_0000_ET_S` = 2026-12-14 00:00:00 EST = 05:00:00 UTC, derived from the real
    // fixture (Thu 2026-12-17 09:00Z pre-open = 1_797_498_000 s = Mon + 3d + 4h ET).
    const DAY_S: i64 = 86_400;
    const MON_0000_ET_S: i64 = 1_797_224_400;
    const ET_OFFSET_S: i32 = -18_000;
    const PRE_OPEN_S: i64 = 4 * 3_600; // 04:00 ET pre-market open
    const REG_OPEN_S: i64 = 9 * 3_600 + 1_800; // 09:30 ET regular open
    const REG_CLOSE_S: i64 = 16 * 3_600; // 16:00 ET regular close
    const POST_CLOSE_S: i64 = 20 * 3_600; // 20:00 ET post-market close

    /// ET weekday `day` (0 = Mon Dec 14 .. 4 = Fri Dec 18, negative = prior week), epoch s.
    fn et_s(day: i64, tod_s: i64) -> i64 {
        MON_0000_ET_S + day * DAY_S + tod_s
    }

    fn et_ms(day: i64, tod_s: i64) -> i64 {
        et_s(day, tod_s) * 1000
    }

    /// Deterministic synthetic price: distinct per (day, time of day).
    fn cmp_price(day: i64, tod_s: i64) -> f64 {
        100.0 + day as f64 + tod_s as f64 / DAY_S as f64
    }

    /// UTC epoch-ms windows of ET day `day`, matching Yahoo's 04:00–20:00 ET span.
    fn et_windows(day: i64) -> SessionWindows {
        SessionWindows {
            pre: Some((et_ms(day, PRE_OPEN_S), et_ms(day, REG_OPEN_S))),
            regular: Some((et_ms(day, REG_OPEN_S), et_ms(day, REG_CLOSE_S))),
            post: Some((et_ms(day, REG_CLOSE_S), et_ms(day, POST_CLOSE_S))),
        }
    }

    /// Synthesize a `range=5d&interval=5m&includePrePost=true` payload for Mon–Fri of the
    /// week: 5-minute candles 04:00..19:55 ET each weekday, kept while `t_ms <= candle_end_ms`.
    /// `meta_windows_day` is the ET weekday index whose windows Yahoo puts in
    /// `meta.currentTradingPeriod` (0..=4, or 7 for next Monday). `previous_close` and
    /// `chart_previous_close` are emitted separately (real 5d data: 326.57 vs 338.65).
    fn five_day_payload(
        candle_end_ms: i64,
        meta_windows_day: i64,
        previous_close: f64,
        chart_previous_close: f64,
    ) -> Value {
        let mut ts: Vec<i64> = Vec::new();
        let mut close: Vec<f64> = Vec::new();
        for day in 0..=4i64 {
            let mut tod = PRE_OPEN_S;
            while tod < POST_CLOSE_S {
                if et_ms(day, tod) <= candle_end_ms {
                    ts.push(et_s(day, tod));
                    close.push(cmp_price(day, tod));
                }
                tod += 300;
            }
        }
        let w = et_windows(meta_windows_day);
        let period = |win: Option<(i64, i64)>| {
            let (s, e) = win.unwrap();
            json!({ "start": s / 1000, "end": e / 1000, "gmtoffset": ET_OFFSET_S })
        };
        json!({
            "chart": {
                "result": [{
                    "meta": {
                        "currency": "USD",
                        "symbol": "FIVE",
                        "shortName": "Five Day Corp.",
                        "instrumentType": "EQUITY",
                        "exchangeName": "NMS",
                        "gmtoffset": ET_OFFSET_S,
                        "regularMarketPrice": 328.73,
                        "previousClose": previous_close,
                        "chartPreviousClose": chart_previous_close,
                        "regularMarketTime": et_s(3, REG_CLOSE_S),
                        "currentTradingPeriod": {
                            "pre": period(w.pre),
                            "regular": period(w.regular),
                            "post": period(w.post)
                        }
                    },
                    "timestamp": ts,
                    "indicators": { "quote": [{ "close": close }] }
                }],
                "error": null
            }
        })
    }

    #[test]
    fn fixture_meta_fields_parse() {
        let p = aapl_payload();
        let view = aapl_view();

        assert_eq!(view.symbol, "AAPL");
        assert_eq!(view.name, "Apple Inc.");
        assert_eq!(view.currency, "USD");
        assert_eq!(view.exchange, "NASDAQ");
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
                price: 328.05,
                volume: Some(0.0),
                high: Some(328.72),
                low: Some(328.05),
            }
        );
        assert_eq!(
            *view.candles.last().unwrap(),
            Candle {
                t_ms: 1_797_555_597_000,
                price: 329.6835,
                volume: Some(0.0),
                high: Some(329.6835),
                low: Some(329.6835),
            }
        );

        // The typed deserialization path succeeds directly from the borrowed Value.
        let typed = RawChartResult::deserialize(&p["chart"]["result"][0]).expect("typed parse");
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
        let typed_meta = RawMeta::deserialize(&p["chart"]["result"][0]["meta"]).unwrap();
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
        assert_eq!(q.exchange, "NASDAQ");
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

        // Sparkline: regular-session candles only (anchor = Dec 17 regular session,
        // [14:30Z, 21:00Z) -> 78 five-minute bars). Pre/post candles are excluded.
        assert_eq!(q.spark.len(), 78);
        assert_eq!(
            q.spark[0],
            Candle {
                t_ms: 1_797_517_800_000,
                price: 325.3949890136719,
                volume: Some(2_446_500.0),
                high: Some(326.95001220703125),
                low: Some(325.06500244140625),
            }
        );
        assert_eq!(
            *q.spark.last().unwrap(),
            Candle {
                t_ms: 1_797_540_900_000,
                price: 328.70001220703125,
                volume: Some(3_776_548.0),
                high: Some(328.7699890136719),
                low: Some(327.4700012207031),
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
        // show "After hours −0.60%" measured from 102.4 (NOT from 100.0).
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
        assert_eq!(secondary, "After hours −0.60%");
        let row = super::super::session::row_display(
            &q,
            super::super::session::ChangeMode::PercentageChange,
        );
        assert_eq!(row.change, "+2.40%");
        assert!(row.gain);
        assert_eq!(row.secondary, "After hours −0.60%");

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
        // Thursday 2026-12-17 (ET day 3) 04:50 ET, pre-market: the last completed regular
        // session is Wednesday's (candles 09:35/09:40), and Thursday's pre-market candles
        // are 04:30/04:35. Meta windows describe Thursday (today).
        let w = et_windows(3);
        let payload = json!({
            "chart": {
                "result": [{
                    "meta": {
                        "symbol": "TEST",
                        "gmtoffset": ET_OFFSET_S,
                        "regularMarketPrice": 10.6,
                        "chartPreviousClose": 10.0,
                        "regularMarketTime": et_s(2, 9 * 3_600 + 40 * 60),
                        "currentTradingPeriod": {
                            "pre": { "start": w.pre.unwrap().0 / 1000, "end": w.pre.unwrap().1 / 1000, "gmtoffset": ET_OFFSET_S },
                            "regular": { "start": w.regular.unwrap().0 / 1000, "end": w.regular.unwrap().1 / 1000, "gmtoffset": ET_OFFSET_S },
                            "post": { "start": w.post.unwrap().0 / 1000, "end": w.post.unwrap().1 / 1000, "gmtoffset": ET_OFFSET_S }
                        }
                    },
                    "timestamp": [
                        et_s(2, 9 * 3_600 + 35 * 60),
                        et_s(2, 9 * 3_600 + 40 * 60),
                        et_s(3, 4 * 3_600 + 30 * 60),
                        et_s(3, 4 * 3_600 + 35 * 60)
                    ],
                    "indicators": { "quote": [{ "close": [10.2, 10.6, 10.1, 10.4] }] }
                }],
                "error": null
            }
        });
        let view = parse_chart_view(&payload).unwrap();
        let now_ms = et_ms(3, 4 * 3_600 + 50 * 60); // 04:50 ET, inside Thursday's pre window
        let q = build_snapshot(&view, "TEST", now_ms).unwrap();

        assert_eq!(q.session, MarketSession::PreMarket);
        assert_eq!(q.windows, et_windows(3));
        assert_eq!(q.name, "TEST"); // no shortName/longName -> symbol placeholder
        assert_eq!(q.currency, "USD"); // default when meta omits it
        assert_eq!(q.exchange, "");
        assert_eq!(q.regular_price, 10.6);
        assert_eq!(q.regular_prev_close, 10.0);
        assert_eq!(q.extended_price, Some(10.4)); // last pre-market candle close
        // Pre-market base is the MOST RECENT regular close (Wednesday's 10.6,
        // i.e. `regular_price`), not the pre-session's own previousClose.
        assert_eq!(q.extended_prev_close, Some(10.6));
        approx(
            q.extended_change_pct().unwrap(),
            (10.4 - 10.6) / 10.6 * 100.0,
        );
        // Sparkline: the anchor is Wednesday's completed regular session (pre-market has
        // no regular candles yet) — Thursday's pre-market candles are excluded.
        assert_eq!(
            q.spark,
            vec![
                Candle {
                    t_ms: et_ms(2, 9 * 3_600 + 35 * 60),
                    price: 10.2,
                    volume: None,
                    high: None,
                    low: None,
                },
                Candle {
                    t_ms: et_ms(2, 9 * 3_600 + 40 * 60),
                    price: 10.6,
                    volume: None,
                    high: None,
                    low: None,
                }
            ]
        );
        assert_eq!(
            q.last_updated_ms,
            Some(et_ms(2, 9 * 3_600 + 40 * 60))
        );
    }

    #[test]
    fn windows_realign_when_trading_period_rolled_to_next_day() {
        // Meta windows are Friday's (day 4, Yahoo rolled forward to the next session), but
        // the candles are Thursday's (day 3): pre 04:30/04:35, regular 09:35/09:40, post 16:05/16:10.
        let w = et_windows(4);
        let payload = json!({
            "chart": {
                "result": [{
                    "meta": {
                        "symbol": "ROLL",
                        "gmtoffset": ET_OFFSET_S,
                        "regularMarketPrice": 20.0,
                        "chartPreviousClose": 19.0,
                        "currentTradingPeriod": {
                            "pre": { "start": w.pre.unwrap().0 / 1000, "end": w.pre.unwrap().1 / 1000, "gmtoffset": ET_OFFSET_S },
                            "regular": { "start": w.regular.unwrap().0 / 1000, "end": w.regular.unwrap().1 / 1000, "gmtoffset": ET_OFFSET_S },
                            "post": { "start": w.post.unwrap().0 / 1000, "end": w.post.unwrap().1 / 1000, "gmtoffset": ET_OFFSET_S }
                        }
                    },
                    "timestamp": [
                        et_s(3, 4 * 3_600 + 30 * 60),
                        et_s(3, 4 * 3_600 + 35 * 60),
                        et_s(3, 9 * 3_600 + 35 * 60),
                        et_s(3, 9 * 3_600 + 40 * 60),
                        et_s(3, 16 * 3_600 + 5 * 60),
                        et_s(3, 16 * 3_600 + 10 * 60)
                    ],
                    "indicators": { "quote": [{ "close": [18.0, 18.5, 20.0, 19.5, 19.8, 19.75] }] }
                }],
                "error": null
            }
        });
        let view = parse_chart_view(&payload).unwrap();
        // Windows realigned back to Thursday (the latest candle's day).
        assert_eq!(view.windows, et_windows(3));

        // Inside the realigned post window -> last post candle close becomes extended price.
        let now_ms = et_ms(3, 16 * 3_600 + 15 * 60); // 16:15 ET Thursday
        let q = build_snapshot(&view, "ROLL", now_ms).unwrap();
        assert_eq!(q.session, MarketSession::PostMarket);
        assert_eq!(q.windows, et_windows(3));
        assert_eq!(q.regular_price, 20.0);
        assert_eq!(q.regular_prev_close, 19.0);
        assert_eq!(q.extended_price, Some(19.75));
        assert_eq!(q.extended_prev_close, Some(20.0));
        // Anchor = Thursday's in-progress/completed regular session -> regular candles only.
        assert_eq!(
            q.spark,
            vec![
                Candle {
                    t_ms: et_ms(3, 9 * 3_600 + 35 * 60),
                    price: 20.0,
                    volume: None,
                    high: None,
                    low: None,
                },
                Candle {
                    t_ms: et_ms(3, 9 * 3_600 + 40 * 60),
                    price: 19.5,
                    volume: None,
                    high: None,
                    low: None,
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
        // Timestamps: Thu 2026-12-17 15:00:00Z and 15:05:00Z (inside a weekday 09:30–16:00 UTC
        // regular window with no gmtoffset in meta -> offset 0), so both are in the anchor.
        let t0 = 1_797_519_600i64;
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
                    "timestamp": ["bad", t0, t0 + 300, null],
                    "indicators": { "quote": [{
                        "close": [null, "10.5", 11.0, 12.0],
                        "volume": [99, "200", null]
                    }] }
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
                    t_ms: t0 * 1000,
                    price: 10.5,
                    volume: Some(200.0),
                    high: None,
                    low: None,
                },
                Candle {
                    t_ms: (t0 + 300) * 1000,
                    price: 11.0,
                    volume: None,
                    high: None,
                    low: None,
                }
            ]
        );

        // now = 15:03:20Z, inside the Thursday regular window -> anchor = that session.
        let q = build_snapshot(&view, "WEIRD", (t0 + 200) * 1000).unwrap();
        assert_eq!(q.regular_price, 12.5);
        assert_eq!(q.regular_prev_close, 12.5);
        assert_eq!(q.spark.len(), 2); // both candles fall in the anchor regular session
        assert_eq!(q.session, MarketSession::Closed);
        assert_eq!(q.last_updated_ms, Some((t0 + 300) * 1000)); // last candle fallback
    }

    #[test]
    fn candle_arrays_read_by_reference_with_per_element_value_fallback() {
        // Valid typed meta plus mixed numeric/string/null candle entries: the borrowed
        // typed meta path succeeds and the arrays are read straight from the Value.
        let t0 = 1_797_519_600i64;
        let payload = json!({
            "chart": {
                "result": [{
                    "meta": {
                        "symbol": "MIXED",
                        "shortName": "Mixed Co",
                        "regularMarketPrice": 12.5,
                        "previousClose": 12.0
                    },
                    "timestamp": [t0, t0 + 300, null, "bad", t0 + 600],
                    "indicators": { "quote": [{
                        "close": ["10.5", 11.0, 12.0, 13.0, 0.0],
                        "volume": ["200", 300, null, 400, 500]
                    }] }
                }],
                "error": null
            }
        });
        let view = parse_chart_view(&payload).expect("mixed candle arrays parse");
        assert_eq!(view.symbol, "MIXED");
        assert_eq!(view.name, "Mixed Co");
        assert_eq!(view.regular_price, Some(12.5));
        assert_eq!(view.prev_close, Some(12.0));
        assert_eq!(
            view.candles,
            vec![
                Candle {
                    t_ms: t0 * 1000,
                    price: 10.5,
                    volume: Some(200.0),
                    high: None,
                    low: None,
                },
                Candle {
                    t_ms: (t0 + 300) * 1000,
                    price: 11.0,
                    volume: Some(300.0),
                    high: None,
                    low: None,
                },
            ]
        );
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
        let cache: Mutex<LastGoodCache> = Mutex::new(LastGoodCache::default());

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
        let empty: Mutex<LastGoodCache> = Mutex::new(LastGoodCache::default());
        let err = merge_with_cache(
            &empty,
            vec![("ZZZ".to_string(), Err(DataError::RateLimited))],
        )
        .unwrap_err();
        assert!(matches!(err, DataError::RateLimited), "got {err:?}");
    }

    fn test_quote(symbol: &str, price: f64) -> QuoteSnapshot {
        QuoteSnapshot {
            symbol: symbol.to_string(),
            name: symbol.to_string(),
            regular_price: price,
            regular_prev_close: price - 1.0,
            ..Default::default()
        }
    }

    #[test]
    fn last_good_cache_is_bounded_and_evicts_oldest_unprotected() {
        let cache: Mutex<LastGoodCache> = Mutex::new(LastGoodCache::with_cap(2));
        let (snaps, failed) = merge_with_cache(
            &cache,
            vec![
                ("AAA".to_string(), Ok(test_quote("AAA", 10.0))),
                ("BBB".to_string(), Ok(test_quote("BBB", 20.0))),
                ("CCC".to_string(), Ok(test_quote("CCC", 30.0))),
            ],
        )
        .unwrap();
        assert_eq!(snaps.len(), 3); // the current batch is always returned in full
        assert!(failed.is_empty());
        let guard = cache.lock().unwrap();
        assert_eq!(guard.entries.len(), 2);
        assert!(!guard.entries.contains_key("AAA"));
        assert!(guard.entries.contains_key("BBB"));
        assert!(guard.entries.contains_key("CCC"));
        assert_eq!(guard.order.iter().map(String::as_str).collect::<Vec<_>>(), vec!["BBB", "CCC"]);
    }

    #[test]
    fn protected_watchlist_survives_cache_churn_and_keeps_stale_fallback() {
        let cache: Mutex<LastGoodCache> = Mutex::new(LastGoodCache::with_cap(2));
        // A watchlist larger than the cap stays whole while protected.
        cache
            .lock()
            .unwrap()
            .set_protected(&["AAPL".to_string(), "MSFT".to_string(), "NVDA".to_string()]);
        merge_with_cache(
            &cache,
            vec![
                ("AAPL".to_string(), Ok(test_quote("AAPL", 10.0))),
                ("MSFT".to_string(), Ok(test_quote("MSFT", 20.0))),
                ("NVDA".to_string(), Ok(test_quote("NVDA", 30.0))),
            ],
        )
        .unwrap();
        assert_eq!(cache.lock().unwrap().entries.len(), 3);

        // Preview/search churn can never evict a protected watchlist snapshot.
        for i in 0..10 {
            let symbol = format!("P{i}");
            merge_with_cache(
                &cache,
                vec![(symbol.clone(), Ok(test_quote(&symbol, 1.0)))],
            )
            .unwrap();
        }
        {
            let guard = cache.lock().unwrap();
            assert_eq!(guard.entries.len(), 3);
            for symbol in ["AAPL", "MSFT", "NVDA"] {
                assert!(guard.entries.contains_key(symbol), "{symbol} was evicted");
            }
        }

        // A later all-failed refresh still returns stale quotes for the watchlist.
        let (snaps, failed) = merge_with_cache(
            &cache,
            vec![
                ("aapl".to_string(), Err(DataError::RateLimited)),
                ("MSFT".to_string(), Err(DataError::Network("offline".into()))),
                ("NVDA".to_string(), Err(DataError::RateLimited)),
            ],
        )
        .unwrap();
        assert_eq!(failed, vec!["aapl", "MSFT", "NVDA"]);
        assert_eq!(snaps.len(), 3);
        assert!(snaps.iter().all(|s| s.stale));

        // Shrinking the protected set prunes immediately; the oldest unprotected
        // entry goes first while the protected entry stays.
        cache.lock().unwrap().set_protected(&[" msft ".to_string()]);
        let guard = cache.lock().unwrap();
        assert_eq!(guard.entries.len(), 2);
        assert!(guard.entries.contains_key("MSFT"));
        assert!(guard.entries.contains_key("NVDA"));
        assert!(!guard.entries.contains_key("AAPL"));
    }

    #[test]
    fn client_protected_symbols_bound_cache_across_preview_fetches() {
        let client = YahooClient::new();
        merge_with_cache(
            &client.cache,
            vec![
                ("aapl".to_string(), Ok(test_quote("AAPL", 10.0))),
                ("MSFT".to_string(), Ok(test_quote("MSFT", 20.0))),
                ("NVDA".to_string(), Ok(test_quote("NVDA", 30.0))),
            ],
        )
        .unwrap();
        client.set_protected_symbols(&[" aapl ".to_string(), "nvda".to_string(), "".to_string()]);
        {
            let guard = client.cache.lock().unwrap();
            assert!(guard.protected.contains("AAPL"));
            assert!(guard.protected.contains("NVDA"));
            assert!(!guard.protected.contains("MSFT"));
            assert!(!guard.protected.contains(""));
        }

        for i in 0..LAST_GOOD_CACHE_CAP + 5 {
            let symbol = format!("P{i}");
            merge_with_cache(
                &client.cache,
                vec![(symbol.clone(), Ok(test_quote(&symbol, 1.0)))],
            )
            .unwrap();
        }
        {
            let guard = client.cache.lock().unwrap();
            assert_eq!(guard.entries.len(), LAST_GOOD_CACHE_CAP);
            assert!(guard.entries.contains_key("AAPL"));
            assert!(guard.entries.contains_key("NVDA"));
            assert!(!guard.entries.contains_key("MSFT"));
        }

        let (snaps, failed) = merge_with_cache(
            &client.cache,
            vec![
                ("AAPL".to_string(), Err(DataError::RateLimited)),
                ("MSFT".to_string(), Err(DataError::RateLimited)),
                ("NVDA".to_string(), Err(DataError::RateLimited)),
            ],
        )
        .unwrap();
        assert_eq!(failed.len(), 3);
        let stale: Vec<&str> = snaps.iter().map(|s| s.symbol.as_str()).collect();
        assert_eq!(stale, vec!["AAPL", "NVDA"]);
        assert!(snaps.iter().all(|s| s.stale));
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

    /// Real `range=5d&interval=5m&includePrePost=true` capture from query1 (2026-12-18
    /// 09:38Z = Friday 04:38 ET, pre-market): 731 candles Mon Dec 14 pre-open through the
    /// live Friday 09:38:08Z tick. meta.previousClose=326.57, chartPreviousClose=338.65.
    const AAPL_5D_FIXTURE: &str = include_str!("../../tests/fixtures/chart_aapl_5d.json");

    /// Real `range=5d&interval=5m&includePrePost=false` capture from query1 (2026-12-28
    /// 06:54Z = Sunday 22:54 PT / Monday 01:54 ET, before Monday's pre-market): 355
    /// regular-session candles Fri Dec 18 .. Thu Dec 24 (Dec 24 early close at 13:00 ET,
    /// 43 bars). `meta.tradingPeriods` is the array shape listing those 5 actual sessions;
    /// `meta.currentTradingPeriod` already points at Monday Dec 28.
    const AAPL_5D_POST_HOLIDAY_FIXTURE: &str =
        include_str!("../../tests/fixtures/chart_aapl_5d_post_holiday.json");

    /// Real `range=5d&interval=15m&includePrePost=false` capture from query1
    /// (2026-12-28 premarket): 119 bars Dec 18 + Dec 21..24; Dec 24 early close
    /// has 15 bars ending with the zero-volume 13:00 ET phantom bar.
    const AAPL_5D_15M_FIXTURE: &str = include_str!("../../tests/fixtures/chart_aapl_5d_15m.json");

    /// Real `range=1mo&interval=30m&includePrePost=false` capture (2026-12-28
    /// premarket): 263 bars Nov 25..Dec 24; Nov 27 and Dec 24 early closes each
    /// have 8 raw bars ending with the 13:00 ET phantom bar.
    const AAPL_1MO_30M_FIXTURE: &str = include_str!("../../tests/fixtures/chart_aapl_1mo_30m.json");

    #[test]
    fn real_five_day_fixture_premarket_anchor_and_spark() {
        let payload: Value = serde_json::from_str(AAPL_5D_FIXTURE).expect("5d fixture JSON");
        let view = parse_chart_view(&payload).expect("5d fixture parses");
        assert_eq!(view.gmtoffset_sec, ET_OFFSET_S);
        assert_eq!(view.regular_price, Some(328.73));
        // previousClose (326.57) wins over chartPreviousClose (338.65, close before the 5d range).
        assert_eq!(view.prev_close, Some(326.57));
        assert_eq!(view.candles.len(), 731);
        // Latest candle is Friday's live pre-market tick inside Friday's raw windows -> no shift.
        assert_eq!(view.windows, et_windows(4));

        // Friday 04:40 ET: the anchor is Thursday's completed regular session.
        let now_ms = et_ms(4, 4 * 3_600 + 40 * 60);
        let thu_reg = et_windows(3).regular.unwrap();
        assert_eq!(anchor_regular_window(now_ms, view.gmtoffset_sec), Some(thu_reg));

        // Spark = Thursday 09:30..16:00 ET regular session only (78 five-minute bars).
        let q = build_snapshot(&view, "aapl", now_ms).unwrap();
        assert_eq!(q.symbol, "AAPL");
        assert_eq!(q.name, "Apple Inc.");
        assert_eq!(q.session, MarketSession::PreMarket);
        assert_eq!(q.regular_price, 328.73);
        assert_eq!(q.regular_prev_close, 326.57);
        approx(q.regular_change_pct().unwrap(), 0.661420);
        assert_eq!(q.spark.len(), 78);
        assert_eq!(q.spark.first().unwrap().t_ms, thu_reg.0);
        assert_eq!(q.spark.last().unwrap().t_ms, thu_reg.1 - 300_000);
        assert!(q
            .spark
            .iter()
            .all(|c| c.t_ms >= thu_reg.0 && c.t_ms < thu_reg.1));
        approx(q.spark.first().unwrap().price, 325.3949890136719);
        approx(q.spark.last().unwrap().price, 328.70001220703125);
        assert_eq!(q.spark.first().unwrap().volume, Some(2_446_500.0));
        assert_eq!(q.spark.last().unwrap().volume, Some(3_776_548.0));
        // Pre-market price = last Friday pre-market candle (the live 04:38:08 ET tick).
        approx(q.extended_price.unwrap(), 330.17);
        // Pre-market base = Thursday's close (the most recent regular close).
        assert_eq!(q.extended_prev_close, Some(328.73));

        // D1 series: Thursday 09:30 ET open -> latest candle: 78 regular + 48 post + 9 Fri pre.
        let series = d1_series_candles(&view, now_ms);
        assert_eq!(series.len(), 78 + 48 + 9);
        assert_eq!(series.first().unwrap().t_ms, thu_reg.0);
        assert_eq!(series.last().unwrap().t_ms, 1_797_586_688_000);
        approx(series.last().unwrap().price, 330.17);
        assert_eq!(series.last().unwrap().volume, Some(0.0));
        assert!(series.iter().all(|c| c.t_ms >= thu_reg.0));
    }

    // ---- anchor_regular_window + 5d/5m D1 slicing -------------------------

    #[test]
    fn anchor_regular_window_cases() {
        let d = |day: i64, h: i64, m: i64| et_ms(day, h * 3_600 + m * 60);
        let thu = et_windows(3).regular.unwrap(); // Thu 2026-12-17 09:30–16:00 ET
        let fri = et_windows(4).regular.unwrap(); // Fri 2026-12-18 09:30–16:00 ET
        let wed = et_windows(2).regular.unwrap();
        let prev_fri = et_windows(-3).regular.unwrap();

        // Regular session in progress -> today's window.
        assert_eq!(anchor_regular_window(d(3, 11, 0), ET_OFFSET_S), Some(thu));
        // Exactly at the open: in progress.
        assert_eq!(
            anchor_regular_window(et_ms(3, REG_OPEN_S), ET_OFFSET_S),
            Some(thu)
        );
        // Exactly at the close: completed, same day's window.
        assert_eq!(
            anchor_regular_window(et_ms(3, REG_CLOSE_S), ET_OFFSET_S),
            Some(thu)
        );
        // Thursday pre-market 04:30 ET -> Wednesday's completed session.
        assert_eq!(anchor_regular_window(d(3, 4, 30), ET_OFFSET_S), Some(wed));
        // Thursday post-market 17:00 ET -> Thursday's session (already completed).
        assert_eq!(anchor_regular_window(d(3, 17, 0), ET_OFFSET_S), Some(thu));
        // Friday pre-market 04:30 ET -> Thursday's completed session.
        assert_eq!(anchor_regular_window(d(4, 4, 30), ET_OFFSET_S), Some(thu));
        // Friday 11:00 ET mid-session -> Friday's in-progress window.
        assert_eq!(anchor_regular_window(d(4, 11, 0), ET_OFFSET_S), Some(fri));
        // Monday 08:00 ET (pre-open) -> previous Friday's completed session.
        assert_eq!(anchor_regular_window(d(0, 8, 0), ET_OFFSET_S), Some(prev_fri));
        // Saturday 12:00 ET and Sunday 23:00 ET -> Friday's completed session.
        assert_eq!(anchor_regular_window(d(5, 12, 0), ET_OFFSET_S), Some(fri));
        assert_eq!(anchor_regular_window(d(6, 23, 0), ET_OFFSET_S), Some(fri));

        // Positive offset (UTC+9, e.g. Tokyo): Fri 10:00 JST = Fri 01:00 UTC.
        // Window = Fri 09:30..16:00 JST = Fri 00:30..07:00 UTC.
        assert_eq!(
            anchor_regular_window(1_797_555_600_000, 32_400),
            Some((1_797_553_800_000, 1_797_577_200_000))
        );

        // Overflow -> None ("nothing sane").
        assert_eq!(anchor_regular_window(i64::MAX, i32::MAX), None);

        // No anchor -> spark keeps the old fallback (windows.regular bounds).
        let view = ChartView {
            gmtoffset_sec: i32::MAX,
            windows: et_windows(3),
            candles: vec![Candle {
                t_ms: et_ms(3, REG_OPEN_S + 300),
                price: 1.0,
                volume: None,
                high: None,
                low: None,
            }],
            ..Default::default()
        };
        let spark = spark_candles(&view, i64::MAX);
        assert_eq!(spark.len(), 1);
        assert_eq!(d1_series_candles(&view, i64::MAX).len(), 1);
    }

    #[test]
    fn d1_premarket_friday_anchors_series_to_thursday_open_and_spark_to_thursday_regular() {
        // (a) Friday 2026-12-18 04:30 ET (09:30 UTC): pre-market just opened after
        // Thursday's close. The 5d payload spans Mon pre-market .. Friday 04:30 ET; meta
        // windows are Friday's (current session).
        let now_ms = et_ms(4, 4 * 3_600 + 1_800);
        let payload = five_day_payload(now_ms, 4, 326.57, 338.65);
        let view = parse_chart_view(&payload).unwrap();
        assert_eq!(view.gmtoffset_sec, ET_OFFSET_S);
        assert_eq!(view.windows, et_windows(4));
        assert_eq!(view.candles.first().unwrap().t_ms, et_ms(0, PRE_OPEN_S));

        let thu_reg = et_windows(3).regular.unwrap();
        let thu_post = et_windows(3).post.unwrap();
        let fri_pre = et_windows(4).pre.unwrap();

        // D1 series: starts at Thursday's 09:30 ET open; includes Thursday regular + post
        // and Friday's pre-market candles up to the latest tick.
        let series = d1_series_candles(&view, now_ms);
        assert_eq!(series.first().unwrap().t_ms, thu_reg.0);
        approx(series.first().unwrap().price, cmp_price(3, REG_OPEN_S));
        assert_eq!(series.last().unwrap().t_ms, now_ms);
        approx(
            series.last().unwrap().price,
            cmp_price(4, 4 * 3_600 + 1_800),
        );
        assert!(series.iter().all(|c| c.t_ms >= thu_reg.0));
        // 78 regular + 48 post candles on Thursday + 7 Friday pre candles (04:00..04:30).
        assert_eq!(
            series
                .iter()
                .filter(|c| c.t_ms >= thu_post.0 && c.t_ms < thu_post.1)
                .count(),
            48
        );
        assert_eq!(
            series
                .iter()
                .filter(|c| c.t_ms >= fri_pre.0 && c.t_ms < fri_pre.1)
                .count(),
            7
        );
        assert_eq!(series.len(), 78 + 48 + 7);

        // Snapshot: spark covers EXACTLY Thursday's regular session (09:30–16:00 ET).
        let q = build_snapshot(&view, "five", now_ms).unwrap();
        assert_eq!(q.spark.len(), 78);
        assert_eq!(q.spark.first().unwrap().t_ms, thu_reg.0);
        assert_eq!(q.spark.last().unwrap().t_ms, thu_reg.1 - 300_000);
        assert!(q
            .spark
            .iter()
            .all(|c| c.t_ms >= thu_reg.0 && c.t_ms < thu_reg.1));

        // Quote semantics unchanged: meta prices, previousClose wins over chartPreviousClose,
        // pre-market price = last Friday pre candle, session = PreMarket.
        assert_eq!(q.session, MarketSession::PreMarket);
        assert_eq!(q.windows, et_windows(4));
        assert_eq!(q.regular_price, 328.73);
        assert_eq!(q.regular_prev_close, 326.57);
        approx(q.extended_price.unwrap(), cmp_price(4, 4 * 3_600 + 1_800));
        // Pre-market base = Thursday's close (the most recent regular close).
        assert_eq!(q.extended_prev_close, Some(328.73));
        approx(
            q.regular_change_pct().unwrap(),
            (328.73 - 326.57) / 326.57 * 100.0,
        );
    }

    #[test]
    fn d1_mid_session_friday_anchors_to_friday_open() {
        // (b) Friday 2026-12-18 11:00 ET (16:00 UTC), regular session in progress.
        let now_ms = et_ms(4, 11 * 3_600);
        let payload = five_day_payload(now_ms, 4, 326.57, 338.65);
        let view = parse_chart_view(&payload).unwrap();
        // Windows stay on Friday even though Thursday has far more candles in the 5-day
        // payload (the previous max-count alignment would have picked Thursday).
        assert_eq!(view.windows, et_windows(4));

        let fri_reg = et_windows(4).regular.unwrap();
        assert_eq!(anchor_regular_window(now_ms, ET_OFFSET_S), Some(fri_reg));

        let series = d1_series_candles(&view, now_ms);
        assert_eq!(series.first().unwrap().t_ms, fri_reg.0); // Friday 09:30 ET, no pre candles
        assert_eq!(series.last().unwrap().t_ms, now_ms);
        assert!(series.iter().all(|c| c.t_ms >= fri_reg.0));
        assert_eq!(series.len(), 19); // 09:30..11:00 ET inclusive, 5-minute bars

        let q = build_snapshot(&view, "FIVE", now_ms).unwrap();
        assert_eq!(q.session, MarketSession::Regular);
        assert_eq!(q.extended_price, None);
        assert_eq!(q.extended_prev_close, None);
        // Spark = Friday's regular session so far only (no pre-market, no earlier days).
        assert_eq!(q.spark.len(), 19);
        assert_eq!(q.spark.first().unwrap().t_ms, fri_reg.0);
        assert_eq!(q.spark.last().unwrap().t_ms, now_ms);
        assert!(q
            .spark
            .iter()
            .all(|c| c.t_ms >= fri_reg.0 && c.t_ms < fri_reg.1));
    }

    #[test]
    fn d1_saturday_anchors_to_friday_completed_session() {
        // (c) Payload as of Friday's post close (last candle 19:55 ET), evaluated Saturday
        // 12:00 ET. On Saturday Yahoo's meta.currentTradingPeriod already points at
        // Monday's session (day 7).
        let candles_until = et_ms(4, POST_CLOSE_S) - 1;
        let now_ms = et_ms(5, 12 * 3_600);
        let payload = five_day_payload(candles_until, 7, 326.57, 338.65);
        let view = parse_chart_view(&payload).unwrap();
        // Windows realigned from Monday (day 7) back to Friday (day 4): latest candle's day.
        assert_eq!(view.windows, et_windows(4));

        let fri_reg = et_windows(4).regular.unwrap();
        assert_eq!(anchor_regular_window(now_ms, ET_OFFSET_S), Some(fri_reg));

        let series = d1_series_candles(&view, now_ms);
        // Friday regular + Friday post candles: 78 + 48 = 126, 09:30..19:55 ET.
        assert_eq!(series.len(), 126);
        assert_eq!(series.first().unwrap().t_ms, fri_reg.0);
        assert_eq!(series.last().unwrap().t_ms, et_ms(4, POST_CLOSE_S - 300));

        let q = build_snapshot(&view, "FIVE", now_ms).unwrap();
        assert_eq!(q.session, MarketSession::Closed);
        assert_eq!(q.windows, et_windows(4));
        // Spark = Friday's regular session only (last completed session, no post candles).
        assert_eq!(q.spark.len(), 78);
        assert_eq!(q.spark.first().unwrap().t_ms, fri_reg.0);
        assert_eq!(q.spark.last().unwrap().t_ms, fri_reg.1 - 300_000);
        // Closed keeps the last after-hours quote for the secondary line (existing semantics).
        approx(q.extended_price.unwrap(), cmp_price(4, POST_CLOSE_S - 300));
        assert_eq!(q.extended_prev_close, Some(328.73));
        assert_eq!(q.regular_prev_close, 326.57);
    }

    #[test]
    fn no_candles_in_anchor_gives_empty_spark_and_series_falls_back() {
        // (d) The response only reaches Friday 04:30 ET, but "now" is Friday 11:00 ET, so
        // the anchor is Friday's regular session and holds no candles.
        let now_ms = et_ms(4, 11 * 3_600);
        let payload = five_day_payload(et_ms(4, 4 * 3_600 + 1_800), 4, 326.57, 338.65);
        let view = parse_chart_view(&payload).unwrap();
        let fri_reg = et_windows(4).regular.unwrap();
        assert_eq!(anchor_regular_window(now_ms, ET_OFFSET_S), Some(fri_reg));
        assert!(view.candles.iter().all(|c| c.t_ms < fri_reg.0));

        let q = build_snapshot(&view, "FIVE", now_ms).unwrap();
        assert_eq!(q.session, MarketSession::Regular);
        assert!(q.spark.is_empty()); // anchor present but captures nothing -> empty spark
        assert_eq!(q.regular_price, 328.73); // quote itself still builds from meta

        // The series slice would be empty -> falls back to every candle in the response.
        let series = d1_series_candles(&view, now_ms);
        assert_eq!(series, view.candles);
        assert_eq!(series.first().unwrap().t_ms, et_ms(0, PRE_OPEN_S));
        assert_eq!(series.last().unwrap().t_ms, et_ms(4, 4 * 3_600 + 1_800));

        // No candles at all -> empty series, empty spark.
        let mut empty = payload.clone();
        empty["chart"]["result"][0]["timestamp"] = json!([]);
        empty["chart"]["result"][0]["indicators"]["quote"][0]["close"] = json!([]);
        let view_empty = parse_chart_view(&empty).unwrap();
        assert!(d1_series_candles(&view_empty, now_ms).is_empty());
        assert!(build_snapshot(&view_empty, "FIVE", now_ms).unwrap().spark.is_empty());
    }

    #[test]
    fn post_holiday_weekend_anchor_uses_reported_trading_sessions() {
        let payload: Value = serde_json::from_str(AAPL_5D_POST_HOLIDAY_FIXTURE)
            .expect("post-holiday fixture JSON");
        let view = parse_chart_view(&payload).expect("post-holiday fixture parses");
        assert_eq!(view.gmtoffset_sec, ET_OFFSET_S);
        assert_eq!(view.candles.len(), 355);
        // Array-shape tradingPeriods = the five actual sessions, Dec 18 + Dec 21..24.
        let dec24 = (
            (MON_0000_ET_S + 10 * DAY_S + REG_OPEN_S) * 1000,
            (MON_0000_ET_S + 10 * DAY_S + 13 * 3_600) * 1000,
        );
        assert_eq!(view.regular_sessions.len(), 5);
        assert_eq!(view.regular_sessions[4], dec24);

        // Sunday Dec 27 12:00 ET: the weekday heuristic anchors to Friday Dec 25
        // (Christmas, no session), whose slice is empty and falls back to all 355 candles.
        let now_ms = (MON_0000_ET_S + 13 * DAY_S + 12 * 3_600) * 1000;
        let holiday_anchor = anchor_regular_window(now_ms, view.gmtoffset_sec).unwrap();
        assert_eq!(holiday_anchor.0, et_ms(11, REG_OPEN_S)); // Fri Dec 25 09:30 ET
        assert!(view.candles.iter().all(|c| c.t_ms < holiday_anchor.0));

        // The reported sessions anchor to Thursday Dec 24's early-close session.
        assert_eq!(anchor_session(&view, now_ms), Some(dec24));
        let series = d1_series_candles(&view, now_ms);
        assert_eq!(series.len(), 43);
        assert_eq!(series.first().unwrap().t_ms, dec24.0);
        assert_eq!(series.last().unwrap().t_ms, dec24.1); // 13:00 ET phantom close bar
        assert!(series.iter().all(|c| c.t_ms >= dec24.0));

        // The D1 series parse (same regular-only payload) is Thursday Dec 24
        // alone, with the zero-volume 13:00 early-close phantom bar removed
        // because the actual session ends at 13:00 (`[start, end)`).
        let (d1, offset) =
            parse_series_payload(&payload, "AAPL", ChartRange::D1, now_ms).unwrap();
        assert_eq!(offset, Some(ET_OFFSET_S));
        assert_eq!(d1.range, ChartRange::D1);
        assert_eq!(d1.candles.len(), 42);
        assert_eq!(d1.candles, series[..42]);
        assert_eq!(d1.candles.last().unwrap().t_ms, dec24.1 - 300_000);
        assert_eq!(d1.chart_previous_close, Some(328.73));

        // Snapshot spark covers the exact early-close regular session (09:30..13:00).
        let q = build_snapshot(&view, "aapl", now_ms).unwrap();
        assert_eq!(q.spark.len(), 42);
        assert_eq!(q.spark.first().unwrap().t_ms, dec24.0);
        assert_eq!(q.spark.last().unwrap().t_ms, dec24.1 - 300_000);
        assert!(q.spark.iter().all(|c| c.t_ms >= dec24.0 && c.t_ms < dec24.1));
    }

    #[test]
    fn trading_periods_parse_both_yahoo_shapes() {
        let p: Value = serde_json::from_str(AAPL_5D_FIXTURE).expect("5d fixture JSON");
        let object_view = parse_chart_view(&p).unwrap();
        let expected: Vec<(i64, i64)> = (0..=4)
            .map(|day| et_windows(day).regular.unwrap())
            .collect();
        assert_eq!(object_view.regular_sessions, expected);

        // includePrePost=false returns the regular-period array directly (live shape).
        let mut array_payload = p.clone();
        array_payload["chart"]["result"][0]["meta"]["tradingPeriods"] =
            p["chart"]["result"][0]["meta"]["tradingPeriods"]["regular"].clone();
        let array_view = parse_chart_view(&array_payload).unwrap();
        assert_eq!(array_view.regular_sessions, expected);

        // Missing or malformed tradingPeriods -> empty list, wall-clock fallback stays.
        let mut missing = p.clone();
        missing["chart"]["result"][0]["meta"]
            .as_object_mut()
            .unwrap()
            .remove("tradingPeriods");
        assert!(parse_chart_view(&missing).unwrap().regular_sessions.is_empty());
    }

    #[test]
    fn prev_close_prefers_previous_close_over_five_day_chart_previous_close() {
        // Real range=5d meta: chartPreviousClose is the close BEFORE the whole 5-day range
        // (338.65) while previousClose is the prior regular close (326.57). The primary
        // regular change must be measured against previousClose.
        let now_ms = et_ms(4, 11 * 3_600);
        let payload = five_day_payload(now_ms, 4, 326.57, 338.65);
        let view = parse_chart_view(&payload).unwrap();
        assert_eq!(view.prev_close, Some(326.57));
        let q = build_snapshot(&view, "FIVE", now_ms).unwrap();
        assert_eq!(q.regular_prev_close, 326.57);
        approx(
            q.regular_change_pct().unwrap(),
            (328.73 - 326.57) / 326.57 * 100.0,
        );

        // When previousClose is absent, chartPreviousClose is still the fallback.
        let mut p = payload.clone();
        p["chart"]["result"][0]["meta"]
            .as_object_mut()
            .unwrap()
            .remove("previousClose");
        let view2 = parse_chart_view(&p).unwrap();
        assert_eq!(view2.prev_close, Some(338.65));
    }

    #[test]
    fn series_payload_reports_exchange_offset_and_distinguishes_missing_meta() {
        let payload = aapl_payload();
        let (series, offset) = parse_series_payload(&payload, "aapl", ChartRange::W1, 0).unwrap();
        assert_eq!(offset, Some(ET_OFFSET_S));
        assert_eq!(series.symbol, "AAPL");
        assert_eq!(series.range, ChartRange::W1);
        assert!(!series.candles.is_empty());

        // An explicit UTC+0 offset is still reported metadata.
        let mut utc = payload.clone();
        utc["chart"]["result"][0]["meta"]["gmtoffset"] = json!(0);
        let (_, offset) = parse_series_payload(&utc, "AAPL", ChartRange::W1, 0).unwrap();
        assert_eq!(offset, Some(0));

        // Missing gmtoffset in both meta and regular period -> None so the
        // caller can fall back to the cached quote's offset.
        let mut missing = payload.clone();
        let meta = missing["chart"]["result"][0]["meta"]
            .as_object_mut()
            .unwrap();
        meta.remove("gmtoffset");
        if let Some(regular) = meta
            .get_mut("currentTradingPeriod")
            .and_then(|tp| tp.get_mut("regular"))
            .and_then(|r| r.as_object_mut())
        {
            regular.remove("gmtoffset");
        }
        let (_, offset) = parse_series_payload(&missing, "AAPL", ChartRange::W1, 0).unwrap();
        assert_eq!(offset, None);
    }

    #[test]
    fn exchange_codes_display_familiar_market_names() {
        assert_eq!(display_exchange("NMS"), "NASDAQ");
        assert_eq!(display_exchange("NasdaqGS"), "NASDAQ");
        assert_eq!(display_exchange("NYQ"), "NYSE");
        assert_eq!(display_exchange("PCX"), "NYSE Arca");
        assert_eq!(display_exchange("TOR"), "TOR");
        assert_eq!(display_exchange(""), "");
    }

    #[test]
    fn chart_url_controls_pre_and_post_market() {
        let on = YahooClient::build_url(
            "query1.finance.yahoo.com",
            "AAPL",
            Some("5d"),
            "5m",
            None,
            true,
        )
        .unwrap();
        assert!(on.as_str().contains("range=5d"));
        assert!(on.as_str().contains("includePrePost=true"));
        // Detail charts ask for regular hours only; snapshots ask for all.
        let off = YahooClient::build_url(
            "query1.finance.yahoo.com",
            "AAPL",
            Some("5d"),
            "5m",
            None,
            false,
        )
        .unwrap();
        assert!(off.as_str().contains("includePrePost=false"));

        // ALL uses an explicit full-history weekly period instead of range=max
        // (which Yahoo coarsens to 3-month bars starting in the mid-1980s).
        let all = YahooClient::build_url(
            "query1.finance.yahoo.com",
            "%5EGSPC",
            None,
            "1wk",
            Some((ALL_HISTORY_PERIOD1_S, 1_798_445_591)),
            false,
        )
        .unwrap();
        let text = all.to_string();
        assert!(text.contains("period1=-2208988800"));
        assert!(text.contains("period2=1798445591"));
        assert!(text.contains("interval=1wk"));
        assert!(!text.contains("range="));
    }

    #[test]
    fn intraday_candles_keep_only_the_regular_session() {
        use chrono::{TimeZone, Utc};

        let at = |day: u32, hour: u32, minute: u32| {
            Utc.with_ymd_and_hms(2026, 12, day, hour, minute, 0)
                .unwrap()
                .timestamp_millis()
        };
        let candle = |t_ms| Candle { t_ms, price: 1.0, volume: None, high: None, low: None };
        let offset = -5 * 3600;
        // Monday Dec 21 2026: 09:30-16:00 ET = 14:30-21:00 UTC.
        let start = at(21, 14, 30);
        let end = at(21, 21, 0);
        let candles = vec![
            candle(at(21, 9, 0)),   // 4 AM ET pre-market
            candle(start),         // open
            candle(at(21, 20, 59)), // 15:59 ET
            candle(end),           // 16:00 ET close
            candle(at(26, 13, 0)),  // Saturday 8 AM ET, before the band
        ];
        // Fallback time-band path when no tradingPeriods are available.
        let kept = regular_session_candles(
            candles.clone(),
            &[],
            Some((start, end)),
            offset,
            true,
        );
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].t_ms, start);
        assert_eq!(kept[1].t_ms, at(21, 20, 59));
        // Unknown offset, no window, or a 24-hour market keeps everything.
        assert_eq!(
            regular_session_candles(candles.clone(), &[], Some((start, end)), offset, false).len(),
            5
        );
        assert_eq!(regular_session_candles(candles.clone(), &[], None, offset, true).len(), 5);
        assert_eq!(
            regular_session_candles(
                candles.clone(),
                &[],
                Some((start, start + 86_400_000)),
                offset,
                true
            )
            .len(),
            5
        );
        // If the fallback band excludes every candle (stale window / mismatched
        // session) the original series is kept rather than returning empty.
        let only_premarket = vec![candle(at(21, 9, 0)), candle(at(26, 13, 0))];
        assert_eq!(
            regular_session_candles(only_premarket.clone(), &[], Some((start, end)), offset, true),
            only_premarket
        );

        // Actual sessions take precedence: exact UTC bounds keep the in-session
        // candles even when the fallback band/offset would be wrong, and drop a
        // candle exactly at the exclusive session end.
        let sessions = vec![(start, end)];
        let kept = regular_session_candles(candles.clone(), &sessions, Some((start, end)), 9 * 3600, true);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].t_ms, start);
        assert_eq!(kept[1].t_ms, at(21, 20, 59));

        // DST: a Friday before the switch (EDT, UTC-4) and a Monday after (EST,
        // UTC-5) use different session bounds; both keep their full regular day.
        let fri_start = at(30, 13, 30); // Oct 30 2026 09:30 EDT
        let fri_end = at(30, 20, 0); //   16:00 EDT
        let mon_start = at(2, 14, 30); // Nov 2 2026 09:30 EST
        let mon_end = at(2, 21, 0); //    16:00 EST
        let dst_candles = vec![
            candle(at(30, 13, 0)), // pre-market before Fri open
            candle(fri_start),
            candle(at(30, 19, 59)),
            candle(fri_end), // exact close excluded
            candle(at(2, 14, 0)), // pre-market before Mon open
            candle(mon_start),
            candle(at(2, 20, 59)),
        ];
        let dst_kept = regular_session_candles(
            dst_candles,
            &[(fri_start, fri_end), (mon_start, mon_end)],
            Some((mon_start, mon_end)),
            offset,
            true,
        );
        let times: Vec<i64> = dst_kept.iter().map(|c| c.t_ms).collect();
        assert_eq!(
            times,
            vec![fri_start, at(30, 19, 59), mon_start, at(2, 20, 59)]
        );

        // 24-hour market: per-day sessions are contiguous 24h windows and keep
        // every bar including just before midnight.
        let day0 = at(28, 0, 0);
        let sessions = vec![(day0, day0 + 86_399_000), (day0 + 86_400_000, day0 + 172_799_000)];
        let crypto = vec![
            candle(day0),
            candle(day0 + 86_340_000), // 23:59? 23:50 actually; inside day 0
            candle(day0 + 86_400_000),
        ];
        let all = regular_session_candles(crypto, &sessions, None, 0, true);
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn weekly_and_monthly_trailing_partials_fold_into_their_bucket() {
        use chrono::{TimeZone, Utc};
        let utc = |y, m, d, h, min| {
            Utc.with_ymd_and_hms(y, m, d, h, min, 0)
                .unwrap()
                .timestamp_millis()
        };
        let day = 86_400_000i64;
        let c = |t_ms, price, high, low, volume| Candle {
            t_ms,
            price,
            volume: Some(volume),
            high: Some(high),
            low: Some(low),
        };
        // Monday Dec 21 2026 05:00 UTC bucket + Thursday Dec 24 duplicate.
        let mon = utc(2026, 12, 21, 5, 0);
        let thu = utc(2026, 12, 24, 18, 0);
        let mut duplicate = vec![
            c(mon - 7 * day, 90.0, 95.0, 85.0, 500.0),
            c(mon, 100.0, 105.0, 95.0, 1000.0),
            c(thu, 100.0, 104.0, 98.0, 200.0),
        ];
        fold_trailing_partial(&mut duplicate, AggPeriod::Week, -5 * 3600);
        assert_eq!(duplicate.len(), 2);
        assert_eq!(duplicate[1].t_ms, mon);
        assert_eq!(duplicate[1].price, 100.0);
        assert_eq!(duplicate[1].high, Some(105.0));
        assert_eq!(duplicate[1].low, Some(95.0));
        // Already included in the weekly bucket -> do not double count.
        assert_eq!(duplicate[1].volume, Some(1000.0));

        // A new live day (close moved) updates the bucket and adds its volume.
        let mut live = vec![
            c(mon, 100.0, 105.0, 95.0, 1000.0),
            c(utc(2026, 12, 23, 15, 0), 110.0, 115.0, 100.0, 300.0),
        ];
        fold_trailing_partial(&mut live, AggPeriod::Week, -5 * 3600);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].t_ms, mon);
        assert_eq!(live[0].price, 110.0);
        assert_eq!(live[0].high, Some(115.0));
        assert_eq!(live[0].low, Some(95.0));
        assert_eq!(live[0].volume, Some(1300.0));

        // A normal next-week bucket exactly 7 days later is not folded.
        let mut next_week = vec![
            c(mon, 100.0, 105.0, 95.0, 1000.0),
            c(mon + 7 * day, 101.0, 106.0, 96.0, 900.0),
        ];
        fold_trailing_partial(&mut next_week, AggPeriod::Week, -5 * 3600);
        assert_eq!(next_week.len(), 2);

        // Monthly: October bucket stamped 2026-10-01 00:00 CEST = Sep 30 22:00 UTC;
        // current winter offset is +1h, so it reads Sep 30 23:00 local and must
        // still round to Oct 1 and merge with the mid-October live bar.
        let oct_bucket = utc(2026, 9, 30, 22, 0);
        let mid_oct = utc(2026, 10, 15, 6, 0);
        let mut monthly = vec![
            c(utc(2026, 8, 31, 22, 0), 10.0, 12.0, 9.0, 100.0),
            c(oct_bucket, 11.0, 13.0, 10.0, 1000.0),
            c(mid_oct, 12.0, 14.0, 10.5, 200.0),
        ];
        fold_trailing_partial(&mut monthly, AggPeriod::Month, 3600);
        assert_eq!(monthly.len(), 2);
        assert_eq!(monthly[1].t_ms, oct_bucket);
        assert_eq!(monthly[1].price, 12.0);
        assert_eq!(monthly[1].high, Some(14.0));
        assert_eq!(monthly[1].low, Some(10.0)); // min(10.0, 10.5)
        assert_eq!(monthly[1].volume, Some(1200.0));

        // Next month's bucket (Nov 1) is not same-month and stays separate.
        let mut next_month = vec![
            c(oct_bucket, 11.0, 13.0, 10.0, 1000.0),
            c(utc(2026, 11, 1, 23, 0), 12.0, 14.0, 11.0, 200.0),
        ];
        fold_trailing_partial(&mut next_month, AggPeriod::Month, 3600);
        assert_eq!(next_month.len(), 2);
    }

    #[test]
    fn weekly_and_monthly_fixtures_drop_early_close_phantom_bars() {
        use chrono::{TimeZone, Utc};
        let utc_ms = |y, m, d, h, min| {
            Utc.with_ymd_and_hms(y, m, d, h, min, 0)
                .unwrap()
                .timestamp_millis()
        };

        // Real range=5d&interval=15m capture: 119 raw bars; Dec 24 has 15 bars
        // ending with the zero-volume 13:00 ET phantom close bar.
        let w1_payload: Value = serde_json::from_str(AAPL_5D_15M_FIXTURE).unwrap();
        let (w1, _) = parse_series_payload(&w1_payload, "AAPL", ChartRange::W1, 0).unwrap();
        assert_eq!(w1.candles.len(), 118);
        assert_eq!(w1.chart_previous_close, Some(328.73));
        let last = w1.candles.last().unwrap();
        assert_eq!(last.t_ms, utc_ms(2026, 12, 24, 17, 45)); // 12:45 EST
        approx(last.high.unwrap(), 345.8299865722656);
        approx(last.low.unwrap(), 344.75);
        assert!(w1.candles.iter().all(|c| c.t_ms != utc_ms(2026, 12, 24, 18, 0)));

        // Real range=1mo&interval=30m capture: 263 raw bars; Nov 27 and Dec 24
        // early closes each have 8 raw bars ending with a 13:00 phantom bar.
        let m1_payload: Value = serde_json::from_str(AAPL_1MO_30M_FIXTURE).unwrap();
        let (m1, _) = parse_series_payload(&m1_payload, "AAPL", ChartRange::M1, 0).unwrap();
        assert_eq!(m1.candles.len(), 261);
        assert_eq!(m1.chart_previous_close, Some(354.07));
        let last = m1.candles.last().unwrap();
        assert_eq!(last.t_ms, utc_ms(2026, 12, 24, 17, 30)); // 12:30 EST
        approx(last.high.unwrap(), 345.8299865722656);
        approx(last.low.unwrap(), 344.4599914550781);
        let nov27_end = utc_ms(2026, 11, 27, 17, 30); // 12:30 EST
        let nov27: Vec<&Candle> = m1
            .candles
            .iter()
            .filter(|c| (utc_ms(2026, 11, 27, 14, 30)..=nov27_end).contains(&c.t_ms))
            .collect();
        assert_eq!(nov27.len(), 7);
        assert_eq!(nov27.last().unwrap().t_ms, nov27_end);
        assert!(m1.candles.iter().all(|c| c.t_ms != utc_ms(2026, 12, 24, 18, 0)));

        // Deck end: stats high/low from raw bar arrays exist on kept candles.
        let first = m1.candles.first().unwrap();
        assert_eq!(first.t_ms, utc_ms(2026, 11, 25, 14, 30)); // 09:30 EST
        approx(first.high.unwrap(), 353.8399963378906);
        approx(first.low.unwrap(), 347.70001220703125);
    }

    fn synth_two_bar_payload(
        granularity: Option<&str>,
        t0: i64,
        t1: i64,
        c0: Option<f64>,
        c1: Option<f64>,
        meta_time: i64,
        meta_price: f64,
    ) -> Value {
        let js = |v: Option<f64>| v.map_or(Value::Null, |x| json!(x));
        json!({
            "chart": {
                "result": [{
                    "meta": {
                        "symbol": "TEST",
                        "gmtoffset": ET_OFFSET_S,
                        "regularMarketPrice": meta_price,
                        "chartPreviousClose": 214.111,
                        "regularMarketTime": meta_time,
                        "dataGranularity": granularity
                    },
                    "timestamp": [t0, t1],
                    "indicators": {
                        "quote": [{
                            "open": [80.0, 83.46],
                            "high": [91.51, 88.2779],
                            "low": [86.44, 82.8],
                            "close": [js(c0), js(c1)],
                            "volume": [51_508_200.0, 72_615_005.0]
                        }]
                    }
                }],
                "error": null
            }
        })
    }

    #[test]
    fn trailing_null_daily_close_uses_meta_price() {
        // Mon 2026-12-28: real range=3mo&interval=1d shape from query1 — the
        // newest bar has high/low/volume but close=null while meta already has
        // the official regularMarketPrice.
        let prev = et_s(10, REG_OPEN_S); // Thu Dec 24 09:30 ET
        let today = et_s(14, REG_OPEN_S); // Mon Dec 28 09:30 ET
        let meta_time = et_s(14, REG_CLOSE_S); // Mon Dec 28 16:00 ET
        let payload = synth_two_bar_payload(
            Some("1d"),
            prev,
            today,
            Some(87.46),
            None,
            meta_time,
            87.70,
        );
        let (series, offset) =
            parse_series_payload(&payload, "SNDK", ChartRange::M3, meta_time * 1000).unwrap();
        assert_eq!(offset, Some(ET_OFFSET_S));
        assert_eq!(series.candles.len(), 2);
        assert_eq!(
            *series.candles.last().unwrap(),
            Candle {
                t_ms: today * 1000,
                price: 87.70,
                volume: Some(72_615_005.0),
                high: Some(88.2779),
                low: Some(82.8),
            }
        );
        assert_eq!(series.chart_previous_close, Some(214.111));

        // A mutual-fund-style bar can have no OHLC/volume at all; the meta
        // price still completes today's close when the bucket matches.
        let mut fund = payload.clone();
        fund["chart"]["result"][0]["indicators"]["quote"][0]["high"][1] = Value::Null;
        fund["chart"]["result"][0]["indicators"]["quote"][0]["low"][1] = Value::Null;
        fund["chart"]["result"][0]["indicators"]["quote"][0]["volume"][1] = Value::Null;
        fund["chart"]["result"][0]["meta"]["regularMarketPrice"] = json!(257.6);
        let (fund_series, _) =
            parse_series_payload(&fund, "FXAIX", ChartRange::M3, meta_time * 1000).unwrap();
        assert_eq!(
            *fund_series.candles.last().unwrap(),
            Candle {
                t_ms: today * 1000,
                price: 257.6,
                volume: None,
                high: None,
                low: None,
            }
        );
    }

    #[test]
    fn trailing_null_close_matches_weekly_and_monthly_buckets() {
        // Weekly: bar stamped Mon Dec 28 00:00 ET while meta time is Wed
        // Dec 30 16:00 ET — same week bucket, so the null-close weekly bar is kept.
        let prev_week = et_s(7, 0);
        let this_week = et_s(14, 0);
        let meta_wed = et_s(16, REG_CLOSE_S);
        let weekly = synth_two_bar_payload(
            Some("1wk"),
            prev_week,
            this_week,
            Some(87.46),
            None,
            meta_wed,
            87.70,
        );
        let (w, _) = parse_series_payload(&weekly, "SNDK", ChartRange::Y2, meta_wed * 1000).unwrap();
        assert_eq!(w.candles.len(), 2);
        assert_eq!(w.candles[1].t_ms, this_week * 1000);
        approx(w.candles[1].price, 87.70);
        assert_eq!(w.candles[1].high, Some(88.2779));
        assert_eq!(w.candles[1].low, Some(82.8));
        assert_eq!(w.candles[1].volume, Some(72_615_005.0));

        // Meta time in the previous week must NOT backfill the next week's bar.
        let prior_sun = et_s(13, REG_CLOSE_S);
        let mismatch = synth_two_bar_payload(
            Some("1wk"),
            prev_week,
            this_week,
            Some(87.46),
            None,
            prior_sun,
            87.70,
        );
        let (w_mismatch, _) =
            parse_series_payload(&mismatch, "SNDK", ChartRange::Y2, prior_sun * 1000).unwrap();
        assert_eq!(w_mismatch.candles.len(), 1);
        assert_eq!(w_mismatch.candles[0].t_ms, prev_week * 1000);

        // Monthly: Dec 1 bucket matches Dec 28 meta time; Jan meta time does not.
        let prev_month = et_s(-43, 0);
        let this_month = et_s(-13, 0);
        let meta_dec = et_s(14, REG_CLOSE_S);
        let monthly = synth_two_bar_payload(
            Some("1mo"),
            prev_month,
            this_month,
            Some(87.46),
            None,
            meta_dec,
            87.70,
        );
        let (m, _) =
            parse_series_payload(&monthly, "SNDK", ChartRange::Y10, meta_dec * 1000).unwrap();
        assert_eq!(m.candles.len(), 2);
        assert_eq!(m.candles[1].t_ms, this_month * 1000);
        approx(m.candles[1].price, 87.70);

        let meta_jan = et_s(21, REG_CLOSE_S);
        let monthly_mismatch = synth_two_bar_payload(
            Some("1mo"),
            prev_month,
            this_month,
            Some(87.46),
            None,
            meta_jan,
            87.70,
        );
        let (m_mismatch, _) =
            parse_series_payload(&monthly_mismatch, "SNDK", ChartRange::Y10, meta_jan * 1000)
                .unwrap();
        assert_eq!(m_mismatch.candles.len(), 1);
    }

    #[test]
    fn trailing_close_backfill_only_fills_missing_close_in_matching_bucket() {
        let prev = et_s(10, REG_OPEN_S);
        let today = et_s(14, REG_OPEN_S);
        let meta_time = et_s(14, REG_CLOSE_S);

        // A present trailing close always wins over meta.regularMarketPrice.
        let present = synth_two_bar_payload(
            Some("1d"),
            prev,
            today,
            Some(87.46),
            Some(86.90),
            meta_time,
            87.70,
        );
        let view = parse_chart_view(&present).unwrap();
        assert_eq!(view.candles.len(), 2);
        approx(view.candles[1].price, 86.90);

        // Daily bucket mismatch (meta time next day) -> trailing null skipped.
        let next_day = et_s(15, REG_CLOSE_S);
        let stale = synth_two_bar_payload(
            Some("1d"),
            prev,
            today,
            Some(87.46),
            None,
            next_day,
            87.70,
        );
        assert_eq!(parse_chart_view(&stale).unwrap().candles.len(), 1);

        // Intraday granularity, missing granularity, and non-positive meta
        // prices are never backfilled.
        let intraday = synth_two_bar_payload(
            Some("5m"),
            prev,
            today,
            Some(87.46),
            None,
            meta_time,
            87.70,
        );
        assert_eq!(parse_chart_view(&intraday).unwrap().candles.len(), 1);
        let no_gran = synth_two_bar_payload(None, prev, today, Some(87.46), None, meta_time, 87.70);
        assert_eq!(parse_chart_view(&no_gran).unwrap().candles.len(), 1);
        let zero_price = synth_two_bar_payload(
            Some("1d"),
            prev,
            today,
            Some(87.46),
            None,
            meta_time,
            0.0,
        );
        assert_eq!(parse_chart_view(&zero_price).unwrap().candles.len(), 1);

        // A non-trailing null close is still skipped (only the newest bar may
        // be completed from meta).
        let middle_payload = json!({
            "chart": {
                "result": [{
                    "meta": {
                        "symbol": "TEST",
                        "gmtoffset": ET_OFFSET_S,
                        "regularMarketPrice": 87.70,
                        "regularMarketTime": meta_time,
                        "dataGranularity": "1d"
                    },
                    "timestamp": [prev, today],
                    "indicators": { "quote": [{ "close": [null, 87.70] }] }
                }],
                "error": null
            }
        });
        let middle = parse_chart_view(&middle_payload).unwrap();
        assert_eq!(middle.candles.len(), 1);
        assert_eq!(middle.candles[0].t_ms, today * 1000);
    }

    #[test]
    fn null_close_bucket_before_partial_bar_is_recovered_and_folded() {
        use chrono::{TimeZone, Utc};
        let utc_s = |y, m, d, h, min| {
            Utc.with_ymd_and_hms(y, m, d, h, min, 0)
                .unwrap()
                .timestamp()
        };
        let prev_week = utc_s(2026, 12, 21, 0, 0);
        let cur_week = utc_s(2026, 12, 28, 0, 0);
        let partial = utc_s(2026, 12, 29, 1, 8);
        let meta_t = partial;

        // Real BTC-USD range=max shape: Monday's weekly bucket has open/high/
        // low/volume but close=null, followed by a non-null trailing partial
        // bar carrying the same week's data at the live timestamp.
        let weekly = json!({
            "chart": {
                "result": [{
                    "meta": {
                        "symbol": "BTC-USD",
                        "gmtoffset": 0,
                        "regularMarketPrice": 48911.97,
                        "chartPreviousClose": 465.864,
                        "regularMarketTime": meta_t,
                        "dataGranularity": "1wk"
                    },
                    "timestamp": [prev_week, cur_week, partial],
                    "indicators": { "quote": [{
                        "open": [46406.33, 48965.51, 48965.51],
                        "high": [50651.16, 49030.83203125, 49030.83203125],
                        "low": [44472.09, 48886.203125, 48886.203125],
                        "close": [49236.99, null, 48911.97],
                        "volume": [166276580335.0, 21307492352.0, 21307492352.0]
                    }] }
                }],
                "error": null
            }
        });
        let view = parse_chart_view(&weekly).unwrap();
        assert_eq!(view.candles.len(), 3);
        assert_eq!(view.candles[1].t_ms, cur_week * 1000);
        approx(view.candles[1].price, 48911.97);
        approx(view.candles[1].high.unwrap(), 49030.83203125);
        approx(view.candles[1].low.unwrap(), 48886.203125);

        let (series, _) =
            parse_series_payload(&weekly, "BTC-USD", ChartRange::Y2, meta_t * 1000).unwrap();
        assert_eq!(series.candles.len(), 2);
        let last = series.candles.last().unwrap();
        assert_eq!(last.t_ms, cur_week * 1000);
        approx(last.price, 48911.97);
        approx(last.high.unwrap(), 49030.83203125);
        approx(last.low.unwrap(), 48886.203125);
        // Bucket and partial carry the same volume; folding must not double it.
        assert_eq!(last.volume, Some(21307492352.0));

        // Same shape on a monthly payload: December's bucket close=null and a
        // late-December partial bar both land on the December bucket.
        let nov_bucket = utc_s(2026, 11, 1, 0, 0);
        let dec_bucket = utc_s(2026, 12, 1, 0, 0);
        let monthly = json!({
            "chart": {
                "result": [{
                    "meta": {
                        "symbol": "BTC-USD",
                        "gmtoffset": 0,
                        "regularMarketPrice": 48911.97,
                        "chartPreviousClose": 973.497,
                        "regularMarketTime": meta_t,
                        "dataGranularity": "1mo"
                    },
                    "timestamp": [nov_bucket, dec_bucket, partial],
                    "indicators": { "quote": [{
                        "open": [41000.0, 48965.51, 48965.51],
                        "high": [52000.0, 49030.83203125, 49030.83203125],
                        "low": [39000.0, 48886.203125, 48886.203125],
                        "close": [49297.64453125, null, 48911.97],
                        "volume": [200000000000.0, 21307492352.0, 21307492352.0]
                    }] }
                }],
                "error": null
            }
        });
        let (m, _) =
            parse_series_payload(&monthly, "BTC-USD", ChartRange::Y10, meta_t * 1000).unwrap();
        assert_eq!(m.candles.len(), 2);
        let last = m.candles.last().unwrap();
        assert_eq!(last.t_ms, dec_bucket * 1000);
        approx(last.price, 48911.97);
        approx(last.high.unwrap(), 49030.83203125);
        approx(last.low.unwrap(), 48886.203125);
        assert_eq!(last.volume, Some(21307492352.0));
    }
}
