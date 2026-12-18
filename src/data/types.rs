//! Shared data-layer contracts. ORCHESTRATOR-OWNED: work-package agents must
//! NOT edit this file. If a contract must change, say so in your final report.
//!
//! Ownership map:
//! - `yahoo.rs`   — WP2-A (HTTP client + JSON parsing)
//! - `session.rs` — WP2-B (session classification + display formatting + tests)
//! - `search.rs`  — WP2-C (symbol search client)
//! - `store.rs`   — WP2-C (watchlist persistence)
//!
//! The ACCEPTANCE RULE of this app: a watchlist row's primary number is the
//! REGULAR-session change vs the previous regular close, at all times of day.
//! Extended-hours movement is secondary.

use serde::{Deserialize, Serialize};

/// Chart ranges mirroring macOS Stocks. Order matters: the UI range selector
/// uses this exact order (1D 1W 1M 3M 6M YTD 1Y 2Y 5Y 10Y ALL).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ChartRange {
    #[default]
    D1,
    W1,
    M1,
    M3,
    M6,
    Ytd,
    Y1,
    Y2,
    Y5,
    Y10,
    All,
}

impl ChartRange {
    pub const ALL: [ChartRange; 11] = [
        ChartRange::D1,
        ChartRange::W1,
        ChartRange::M1,
        ChartRange::M3,
        ChartRange::M6,
        ChartRange::Ytd,
        ChartRange::Y1,
        ChartRange::Y2,
        ChartRange::Y5,
        ChartRange::Y10,
        ChartRange::All,
    ];

    /// Index into ALL — the range selector's position.
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|r| *r == self).unwrap_or(0)
    }

    /// `(range, interval)` parameters for the Yahoo v8 chart endpoint.
    /// NOTE: D1 deliberately requests 5d/5m — Yahoo's "1d" rolls to the new
    /// trading day once pre-market opens, leaving only a few minutes of
    /// candles; the caller slices the response to the anchor session.
    pub fn yahoo_params(self) -> (&'static str, &'static str) {
        match self {
            ChartRange::D1 => ("5d", "5m"),
            ChartRange::W1 => ("5d", "15m"),
            ChartRange::M1 => ("1mo", "30m"),
            ChartRange::M3 => ("3mo", "1d"),
            ChartRange::M6 => ("6mo", "1d"),
            ChartRange::Ytd => ("ytd", "1d"),
            ChartRange::Y1 => ("1y", "1d"),
            ChartRange::Y2 => ("2y", "1wk"),
            ChartRange::Y5 => ("5y", "1wk"),
            ChartRange::Y10 => ("10y", "1mo"),
            ChartRange::All => ("max", "1mo"),
        }
    }

    /// Label shown in the range selector.
    pub fn label(self) -> &'static str {
        match self {
            ChartRange::D1 => "1D",
            ChartRange::W1 => "1W",
            ChartRange::M1 => "1M",
            ChartRange::M3 => "3M",
            ChartRange::M6 => "6M",
            ChartRange::Ytd => "YTD",
            ChartRange::Y1 => "1Y",
            ChartRange::Y2 => "2Y",
            ChartRange::Y5 => "5Y",
            ChartRange::Y10 => "10Y",
            ChartRange::All => "ALL",
        }
    }
}

/// One price point (epoch milliseconds + price) for sparklines and charts.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Candle {
    pub t_ms: i64,
    pub price: f64,
    /// Bar volume at this point, when the endpoint provides it (used by the
    /// detail chart's volume band). Absent for e.g. index intraday points.
    #[serde(default)]
    pub volume: Option<f64>,
}

/// UTC epoch-ms bounds of each trading session, from the Yahoo chart response
/// `meta.currentTradingPeriod`. `None` when the exchange doesn't report it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionWindows {
    pub pre: Option<(i64, i64)>,
    pub regular: Option<(i64, i64)>,
    pub post: Option<(i64, i64)>,
}

/// Which session a given instant falls into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MarketSession {
    #[default]
    Closed,
    PreMarket,
    Regular,
    PostMarket,
}

/// Everything one watchlist row needs. The `regular_*` fields are ALWAYS the
/// regular-session values (frozen after the close); `extended_*` carry the
/// pre/post-market price and are `None` outside extended hours.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QuoteSnapshot {
    pub symbol: String,
    pub name: String,
    pub currency: String,
    pub exchange: String,
    /// Last regular-session price (== official close once the session ended).
    pub regular_price: f64,
    /// Previous regular-session close.
    pub regular_prev_close: f64,
    pub market_cap: Option<f64>,
    pub extended_price: Option<f64>,
    /// Base for the extended-hours move: the most recent REGULAR close.
    /// During post-market that is TODAY's regular close (`regular_price`,
    /// e.g. 102.4 in the acceptance scenario); during pre-market it is the
    /// anchor day's close — also `regular_price` (Friday pre-market moves
    /// are measured from Thursday's close). The data layer (WP2-A) must set
    /// this accordingly — None means "fall back to regular_prev_close".
    pub extended_prev_close: Option<f64>,
    pub session: MarketSession,
    pub windows: SessionWindows,
    /// Exchange UTC offset in seconds (Yahoo meta.gmtoffset) — used to format
    /// hover readouts in the exchange's local time.
    #[serde(default)]
    pub gmtoffset_sec: i32,
    /// Set true when data came from cache rather than a fresh fetch.
    pub stale: bool,
    pub last_updated_ms: Option<i64>,
    /// Regular-session 1D candles for the sparkline (may be empty pre-open).
    pub spark: Vec<Candle>,
}

impl QuoteSnapshot {
    /// ACCEPTANCE RULE: primary number = regular-session change, vs previous
    /// regular close, at all times of day (regular or extended hours).
    pub fn regular_change_pct(&self) -> Option<f64> {
        pct(self.regular_price, self.regular_prev_close)
    }

    pub fn regular_change_abs(&self) -> Option<f64> {
        Some(self.regular_price - self.regular_prev_close)
    }

    /// Extended-hours move, measured from the regular close. None in regular
    /// hours or when no extended trading is reported.
    pub fn extended_change_pct(&self) -> Option<f64> {
        pct(self.extended_price?, self.extended_prev_close.unwrap_or(self.regular_prev_close))
    }

    pub fn extended_change_abs(&self) -> Option<f64> {
        Some(self.extended_price? - self.extended_prev_close.unwrap_or(self.regular_prev_close))
    }
}

fn pct(price: f64, prev: f64) -> Option<f64> {
    if prev == 0.0 {
        None
    } else {
        Some((price - prev) / prev * 100.0)
    }
}

/// Full detail-chart series for one symbol at one range.
#[derive(Debug, Clone, Default)]
pub struct Series {
    pub symbol: String,
    pub range: ChartRange,
    pub candles: Vec<Candle>,
}

/// One symbol-search result (Yahoo search endpoint).
#[derive(Debug, Clone, Default)]
pub struct SearchResult {
    pub symbol: String,
    pub name: String,
    pub exchange: String,
    /// e.g. "EQUITY", "ETF", "INDEX", "CRYPTOCURRENCY".
    pub quote_type: String,
}
