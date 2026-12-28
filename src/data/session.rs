//! WP2-B OWNED FILE (session logic + display formatting).
//!
//! Contract (orchestrator-fixed):
//!   pub fn classify_session(now_ms: i64, windows: &SessionWindows) -> MarketSession;
//!   pub fn format_change_pct(v: f64) -> String;            // "+1.25%" / "-0.60%" / "—"
//!   pub fn format_change_abs(v: f64, currency: &str) -> String;  // plain "+2.86" (no currency suffix)
//!   pub fn format_price(v: f64) -> String;                 // 231.45 (2 dp, thousands separators)
//!   pub fn format_market_cap(v: Option<f64>) -> String;    // "2.40T" / "812.50B" / "45.60M" / "—"
//!   pub fn format_hover(t_ms: i64, range: ChartRange, utc_offset_sec: i32) -> String;
//!       every range: "Dec 15, 2025 at 4:00 PM". Offset supplied by caller
//!       (Yahoo meta gmtoffset); implemented with chrono's FixedOffset (no chrono-tz).
//!   pub fn secondary_line(q: &QuoteSnapshot) -> String;    // "After hours −0.60%" (PostMarket or Closed, when extended data exists) / "Pre-market +0.31%" / ""
//!   pub fn row_display(q: &QuoteSnapshot, mode: ChangeMode) -> RowDisplay;
//!
//!   pub enum ChangeMode { PriceChange, PercentageChange, MarketCap }  // Apple's cycling order
//!   pub struct RowDisplay { pub change: String, pub gain: bool, pub secondary: String }
//!
//! ACCEPTANCE RULE: row_display's primary `change` is ALWAYS derived from the
//! regular-session fields (via `QuoteSnapshot::regular_change_pct` /
//! `regular_change_abs`), at any time of day. Extended-hours movement only
//! ever appears in `secondary`, where the last "After hours ..." move stays
//! visible through `PostMarket` and `Closed` (after 8 PM ET, weekends) until a
//! new pre-market quote replaces it.

use chrono::{DateTime, Datelike, FixedOffset, Timelike, Utc};

use super::types::{ChartRange, MarketSession, QuoteSnapshot, SessionWindows};

/// Em-dash shown when a value is unavailable or undefined.
pub const DASH: &str = "—";

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];


/// Apple Stocks' cycling order for the watchlist change column.
/// Default is the PRICE DELTA (`+145.55`), per both official references
/// (macOS 27 guide stills and the Ventura video) — not the percentage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeMode {
    PercentageChange,
    MarketCap,
    #[default]
    #[serde(other)]
    PriceChange,
}

impl ChangeMode {
    /// Next mode in the cycle PriceChange -> PercentageChange -> MarketCap -> PriceChange.
    pub fn next(self) -> Self {
        match self {
            ChangeMode::PriceChange => ChangeMode::PercentageChange,
            ChangeMode::PercentageChange => ChangeMode::MarketCap,
            ChangeMode::MarketCap => ChangeMode::PriceChange,
        }
    }
}

/// What the watchlist row renders for the currently selected change mode.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RowDisplay {
    /// Primary value text (regular-session based, or market cap).
    pub change: String,
    /// True only when the regular-session change is strictly positive.
    pub gain: bool,
    /// Extended-hours line: "Pre-market ..." in pre-market, "After hours ..."
    /// in post-market or after the close (while extended data is present),
    /// empty during regular hours or when no extended quote exists.
    pub secondary: String,
}

/// Classify `now_ms` against the exchange's session windows.
///
/// Windows are `[start, end)` in UTC epoch-ms: the start instant belongs to the
/// session and the end instant belongs to whatever comes next. Regular hours
/// take precedence if windows ever overlap; missing or malformed windows
/// (`start >= end`) never match, so the result falls back to `Closed`.
pub fn classify_session(now_ms: i64, windows: &SessionWindows) -> MarketSession {
    fn contains(window: Option<(i64, i64)>, now_ms: i64) -> bool {
        match window {
            Some((start, end)) => start < end && start <= now_ms && now_ms < end,
            None => false,
        }
    }

    if contains(windows.regular, now_ms) {
        MarketSession::Regular
    } else if contains(windows.pre, now_ms) {
        MarketSession::PreMarket
    } else if contains(windows.post, now_ms) {
        MarketSession::PostMarket
    } else {
        MarketSession::Closed
    }
}

/// Format a signed percentage change with two decimals and an explicit sign:
/// `2.4 -> "+2.40%"`, `-0.6 -> "-0.60%"`, `0.0 -> "+0.00%"`. Non-finite -> "—".
pub fn format_change_pct(v: f64) -> String {
    if !v.is_finite() {
        return DASH.to_string();
    }
    let rounded = (v * 100.0).round() / 100.0;
    // `rounded < 0.0` is false for -0.0, so values that round to zero get "+".
    // U+2212 (true minus) is vertically centered like Apple's glyph; a plain
    // hyphen sits visibly lower.
    let sign = if rounded < 0.0 { '\u{2212}' } else { '+' };
    format!("{sign}{:.2}%", rounded.abs())
}

/// Format a signed absolute change with two decimals and thousands separators:
/// `2.86 -> "+2.86"`, `-1.5 -> "-1.50"`, `1234.5 -> "+1,234.50"`. Non-finite -> "—".
/// `_currency` is accepted for API symmetry; no currency suffix is appended.
pub fn format_change_abs(v: f64, _currency: &str) -> String {
    if !v.is_finite() {
        return DASH.to_string();
    }
    let rounded = (v * 100.0).round() / 100.0;
    let sign = if rounded < 0.0 { '\u{2212}' } else { '+' };
    format!("{sign}{}", format_fixed_abs(rounded.abs()))
}

/// Format a price with thousands separators and enough decimals to keep
/// sub-dollar values readable: `1234.56 -> "1,234.56"`, `0.1234 -> "0.1234"`,
/// `0.00001234 -> "0.00001234"`. Whole-dollar values keep two decimals.
/// Non-finite -> "—".
pub fn format_price(v: f64) -> String {
    if !v.is_finite() {
        return DASH.to_string();
    }
    let abs = v.abs();
    let decimals = if abs >= 1.0 {
        2
    } else if abs >= 0.01 {
        4
    } else if abs >= 0.0001 {
        6
    } else if abs >= 1e-8 {
        8
    } else if abs >= 1e-10 {
        10
    } else {
        12
    };
    let mut body = format_fixed_abs_with(abs, decimals);
    // Trim insignificant zeros, but keep the familiar two decimals ("0.50").
    while body.ends_with('0')
        && body.split_once('.').is_some_and(|(_, fraction)| fraction.len() > 2)
    {
        body.pop();
    }
    let sign = if v < 0.0 { "-" } else { "" };
    if body == "0.00" {
        // Never render "-0.00".
        body
    } else {
        format!("{sign}{body}")
    }
}

/// Format a market capitalization compactly: `Some(2.4e12) -> "2.40T"`,
/// `Some(812.5e9) -> "812.50B"`, `Some(45.6e6) -> "45.60M"`.
/// `None`, non-finite or negative -> "—".
pub fn format_market_cap(v: Option<f64>) -> String {
    let Some(v) = v else {
        return DASH.to_string();
    };
    if !v.is_finite() || v < 0.0 {
        return DASH.to_string();
    }
    const TRILLION: f64 = 1e12;
    const BILLION: f64 = 1e9;
    const MILLION: f64 = 1e6;
    const THOUSAND: f64 = 1e3;

    if v >= TRILLION {
        format!("{:.2}T", v / TRILLION)
    } else if v >= BILLION {
        format!("{:.2}B", v / BILLION)
    } else if v >= MILLION {
        format!("{:.2}M", v / MILLION)
    } else if v >= THOUSAND {
        format!("{:.2}K", v / THOUSAND)
    } else {
        format!("{:.2}", v)
    }
}

/// Format a chart hover timestamp in the exchange's local time.
///
/// Intraday ranges (`1D`, `1W`, `1M` - 1M is 30-minute bars) include the clock
/// time: `"Dec 18, 2026 at 11:42 AM"`. Daily-and-up ranges show only the date
/// (`"Dec 18, 2026"`), because a single fixed UTC offset cannot account for DST
/// across months of history and the time of a daily bar is not meaningful.
///
/// `utc_offset_sec` is the caller-supplied offset east of UTC (e.g. Yahoo
/// `meta.gmtoffset`); invalid offsets fall back to UTC, and unrepresentable
/// timestamps render as "—".
pub fn format_hover(t_ms: i64, range: ChartRange, utc_offset_sec: i32) -> String {
    let Some(utc) = DateTime::<Utc>::from_timestamp_millis(t_ms) else {
        return DASH.to_string();
    };
    let offset = FixedOffset::east_opt(utc_offset_sec)
        .unwrap_or_else(|| FixedOffset::east_opt(0).expect("UTC offset 0 is always valid"));
    let dt = utc.with_timezone(&offset);

    let hour = dt.hour();
    let hour12 = match hour % 12 {
        0 => 12,
        h => h,
    };
    let meridiem = if hour < 12 { "AM" } else { "PM" };
    let month = MONTHS[(dt.month() - 1) as usize];
    let date = format!("{month} {}, {}", dt.day(), dt.year());
    match range {
        ChartRange::D1 | ChartRange::W1 | ChartRange::M1 => {
            format!("{date} at {hour12}:{:02} {meridiem}", dt.minute())
        }
        _ => date,
    }
}

/// The PC's UTC offset east of UTC at `t_ms`, with daylight saving applied.
/// Intraday chart labels use this so a Pacific user sees 6:30 AM-1:00 PM for a
/// US regular session instead of exchange time.
pub fn viewer_offset_sec(t_ms: i64) -> i32 {
    let Some(utc) = DateTime::<Utc>::from_timestamp_millis(t_ms) else {
        return 0;
    };
    utc.with_timezone(&chrono::Local).offset().local_minus_utc()
}

/// Secondary extended-hours line for a watchlist row.
///
/// PreMarket -> `"Pre-market +0.31%"`; PostMarket **or Closed** ->
/// `"After hours −0.60%"`; Regular -> `""`; no usable extended quote -> `""`.
///
/// The `Closed` arm is deliberate: after 8 PM ET (and over weekends) the
/// session is closed, but the last post-market move stays visible beneath the
/// regular-session number until a new pre-market quote replaces it (e.g. at
/// 9 PM ET the row still shows the regular `+2.40%` with `After hours −0.60%`
/// below it). The percentage is the extended-hours move from
/// `QuoteSnapshot::extended_change_pct()`; the primary regular-session number
/// is never touched here.
pub fn secondary_line(q: &QuoteSnapshot) -> String {
    let label = match q.session {
        MarketSession::PostMarket | MarketSession::Closed => "After hours",
        MarketSession::PreMarket => "Pre-market",
        MarketSession::Regular => return String::new(),
    };
    match q.extended_change_pct() {
        // A flat extended move (rounds to ±0.00%) conveys nothing — e.g.
        // indices, whose post-window candles just repeat the official
        // close. Suppress it so index rows never grow an after-hours line.
        Some(pct) if pct.abs() >= 0.005 => format!("{label} {}", format_change_pct(pct)),
        Some(_) | None => String::new(),
    }
}

/// Build the watchlist row's display strings and gain flag.
///
/// ACCEPTANCE RULE: `change` is always the regular-session value (or market cap
/// when `mode == MarketCap`), regardless of `q.session`. Extended-hours data is
/// reported only through `secondary`, which (per `secondary_line`) keeps the
/// last `"After hours ..."` move visible while the session is `PostMarket` or
/// `Closed`. `gain` is strictly `regular_change_pct() > 0.0` and false whenever
/// that percentage is unavailable.
pub fn row_display(q: &QuoteSnapshot, mode: ChangeMode) -> RowDisplay {
    let change = match mode {
        ChangeMode::PriceChange => {
            // A zero previous close makes the change undefined; mirror the
            // percentage path and show a dash instead of the full price.
            if q.regular_prev_close == 0.0 {
                DASH.to_string()
            } else {
                match q.regular_change_abs() {
                    Some(v) => format_change_abs(v, &q.currency),
                    None => DASH.to_string(),
                }
            }
        }
        ChangeMode::PercentageChange => match q.regular_change_pct() {
            Some(v) => format_change_pct(v),
            None => DASH.to_string(),
        },
        ChangeMode::MarketCap => format_market_cap(q.market_cap),
    };

    RowDisplay {
        change,
        gain: q.regular_change_pct().map(|p| p > 0.0).unwrap_or(false),
        secondary: secondary_line(q),
    }
}

/// What the custom-range drag readout renders: both endpoint prices, the
/// signed percentage move between them, and the gain flag used for coloring.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CustomRangeDisplay {
    /// Formatted price at the drag origin, or "—" when unavailable.
    pub start_price: String,
    /// Formatted price at the drag end, or "—" when unavailable.
    pub end_price: String,
    /// Signed percent move start → end (e.g. "+2.75%"), or "—".
    pub change: String,
    /// True only when the percent move is finite and strictly positive.
    pub gain: bool,
}

/// Build the custom-range readout for a drag between two chart points.
///
/// Prices go through [`format_price`]. `change` is
/// `format_change_pct((end / start - 1) * 100)` — the ratio is converted to
/// percent units because `format_change_pct` formats percent units (the same
/// unit as `QuoteSnapshot::regular_change_pct`). The percent move is
/// undefined (change "—", gain false) when either endpoint is missing or
/// non-finite, or when `start <= 0` (zero division; a negative start would
/// flip the sign of the move), mirroring the percentage guard used by
/// `row_display`.
pub fn custom_range_display(
    start_price: Option<f64>,
    end_price: Option<f64>,
) -> CustomRangeDisplay {
    let start_text = start_price.map(format_price).unwrap_or_else(|| DASH.to_string());
    let end_text = end_price.map(format_price).unwrap_or_else(|| DASH.to_string());

    let pct = match (start_price, end_price) {
        (Some(start), Some(end)) if start.is_finite() && end.is_finite() && start > 0.0 => {
            let pct = (end / start - 1.0) * 100.0;
            // Overflow to ±inf (e.g. 1e-300 -> 1e300) is not a usable move.
            pct.is_finite().then_some(pct)
        }
        _ => None,
    };

    CustomRangeDisplay {
        start_price: start_text,
        end_price: end_text,
        change: pct.map(format_change_pct).unwrap_or_else(|| DASH.to_string()),
        gain: pct.map(|p| p > 0.0).unwrap_or(false),
    }
}

/// Two-decimal fixed string with thousands separators for a non-negative value.
fn format_fixed_abs(v: f64) -> String {
    format_fixed_abs_with(v, 2)
}

/// Fixed-decimal string with thousands separators for a non-negative value.
fn format_fixed_abs_with(v: f64, decimals: usize) -> String {
    let s = format!("{v:.decimals$}");
    let (int_part, frac_part) = s.split_once('.').unwrap_or((s.as_str(), ""));
    let mut grouped = String::with_capacity(int_part.len() + int_part.len() / 3 + 1);
    let len = int_part.len();
    for (i, ch) in int_part.chars().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    if frac_part.is_empty() {
        grouped
    } else {
        format!("{grouped}.{frac_part}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::types::{Candle, MarketSession, QuoteSnapshot, SessionWindows};
    use chrono::TimeZone;

    // ---- fixed UTC anchors -------------------------------------------------

    /// 2025-12-15 (Monday) 00:00:00 UTC in epoch-ms.
    fn day_start_ms() -> i64 {
        Utc.with_ymd_and_hms(2025, 12, 15, 0, 0, 0)
            .unwrap()
            .timestamp_millis()
    }

    fn hours_ms(h: i64) -> i64 {
        h * 3_600_000
    }

    /// Fixed US-Eastern-style windows expressed in UTC (EST = UTC-5 in December):
    /// pre 08:00-13:30 UTC (04:00-09:30 ET), regular 13:30-20:00 UTC
    /// (09:30-16:00 ET), post 20:00-24:00 UTC (16:00-20:00 ET).
    fn typical_windows() -> SessionWindows {
        let d = day_start_ms();
        SessionWindows {
            pre: Some((d + hours_ms(8), d + hours_ms(13) + 30 * 60_000)),
            regular: Some((
                d + hours_ms(13) + 30 * 60_000,
                d + hours_ms(20),
            )),
            post: Some((d + hours_ms(20), d + hours_ms(24))),
        }
    }

    /// Acceptance-scenario stock: regular close 102.40 vs 100.00 prev close
    /// (+2.40%), after-hours price 101.784 (-0.60% vs the 102.40 regular close,
    /// which is what `extended_prev_close` carries).
    fn acceptance_stock(session: MarketSession) -> QuoteSnapshot {
        QuoteSnapshot {
            symbol: "AAPL".into(),
            name: "Apple Inc.".into(),
            currency: "USD".into(),
            exchange: "NMS".into(),
            regular_price: 102.4,
            regular_prev_close: 100.0,
            market_cap: Some(2.4e12),
            extended_price: Some(101.784),
            extended_prev_close: Some(102.4),
            session,
            windows: typical_windows(),
            gmtoffset_sec: -18000,
            stale: false,
            last_updated_ms: Some(day_start_ms()),
            spark: vec![Candle {
                t_ms: day_start_ms(),
                price: 101.0,
                volume: None,
                high: None,
                low: None,
            }],
        }
    }

    // ---- 1. acceptance scenario -------------------------------------------

    #[test]
    fn acceptance_after_hours_primary_is_regular_change() {
        let q = acceptance_stock(MarketSession::PostMarket);

        let row = row_display(&q, ChangeMode::PercentageChange);
        assert_eq!(row.change, "+2.40%");
        assert!(row.gain);
        assert_eq!(row.secondary, "After hours −0.60%");

        assert_eq!(secondary_line(&q), "After hours −0.60%");
    }

    #[test]
    fn acceptance_primary_is_regular_in_every_session() {
        for session in [
            MarketSession::PreMarket,
            MarketSession::Regular,
            MarketSession::PostMarket,
            MarketSession::Closed,
        ] {
            let q = acceptance_stock(session);
            for mode in [
                ChangeMode::PercentageChange,
                ChangeMode::PriceChange,
                ChangeMode::MarketCap,
            ] {
                let row = row_display(&q, mode);
                match mode {
                    ChangeMode::PercentageChange => assert_eq!(row.change, "+2.40%"),
                    ChangeMode::PriceChange => assert_eq!(row.change, "+2.40"),
                    ChangeMode::MarketCap => assert_eq!(row.change, "2.40T"),
                }
                assert!(row.gain, "gain must come from regular change only");
            }
        }
    }

    #[test]
    fn extended_secondary_uses_extended_change_pct_from_types() {
        // types.rs measures the extended move against `extended_prev_close`
        // (the regular close, 102.40) -> 101.784 is -0.60%.
        let q = acceptance_stock(MarketSession::PostMarket);
        let ext = q.extended_change_pct().expect("extended pct is defined");
        assert!((ext - (-0.6015625)).abs() < 1e-9, "extended pct = {ext}");
        assert_eq!(format_change_pct(ext), "−0.60%");
        assert_eq!(secondary_line(&q), "After hours −0.60%");

        // Without `extended_prev_close`, types.rs falls back to
        // regular_prev_close (100.00) -> +1.78%; secondary_line just mirrors it.
        let mut q = acceptance_stock(MarketSession::PostMarket);
        q.extended_prev_close = None;
        assert_eq!(secondary_line(&q), "After hours +1.78%");
        // Primary is unaffected either way.
        assert_eq!(row_display(&q, ChangeMode::PercentageChange).change, "+2.40%");
    }

    // ---- 2. after-close classification ------------------------------------

    #[test]
    fn classify_post_market_at_2100_after_fixed_regular_window() {
        // Fixed regular window 13:30-20:00 UTC; post window 20:00-24:00 UTC.
        // now_ms is derived from that window: 21:00 UTC = one hour after the
        // 20:00 UTC close (21:00 on the fixed clock) -> PostMarket.
        let w = typical_windows();
        let regular = w.regular.expect("fixed regular window");
        assert_eq!(regular, (day_start_ms() + hours_ms(13) + 30 * 60_000, day_start_ms() + hours_ms(20)));
        let now_ms = regular.1 + 3_600_000; // 21:00
        assert_eq!(now_ms, day_start_ms() + hours_ms(21));
        assert_eq!(classify_session(now_ms, &w), MarketSession::PostMarket);

        // Row shown at that instant: primary regular +2.40%, secondary after hours -0.60%.
        let q = acceptance_stock(MarketSession::PostMarket);
        let row = row_display(&q, ChangeMode::PercentageChange);
        assert_eq!(row.change, "+2.40%");
        assert!(row.gain);
        assert_eq!(row.secondary, "After hours −0.60%");
    }

    #[test]
    fn classify_session_boundaries_are_half_open() {
        let w = typical_windows();
        let d = day_start_ms();
        let pre_start = d + hours_ms(8);
        let reg_start = d + hours_ms(13) + 30 * 60_000;
        let reg_end = d + hours_ms(20);
        let post_end = d + hours_ms(24);

        assert_eq!(classify_session(pre_start - 1, &w), MarketSession::Closed);
        assert_eq!(classify_session(pre_start, &w), MarketSession::PreMarket);
        assert_eq!(classify_session(reg_start - 1, &w), MarketSession::PreMarket);
        assert_eq!(classify_session(reg_start, &w), MarketSession::Regular);
        assert_eq!(classify_session(reg_end - 1, &w), MarketSession::Regular);
        assert_eq!(classify_session(reg_end, &w), MarketSession::PostMarket);
        assert_eq!(classify_session(post_end - 1, &w), MarketSession::PostMarket);
        assert_eq!(classify_session(post_end, &w), MarketSession::Closed);
    }

    // ---- 3. pre-market / regular / closed ---------------------------------

    #[test]
    fn classify_pre_market_and_extended_secondary() {
        let w = typical_windows();
        let now_ms = day_start_ms() + hours_ms(12); // 07:00 ET, inside 04:00-09:30 ET
        assert_eq!(classify_session(now_ms, &w), MarketSession::PreMarket);

        // Pre-open: regular_price is still yesterday's close (flat), extended +0.31%.
        let q = QuoteSnapshot {
            symbol: "AAPL".into(),
            name: "Apple Inc.".into(),
            currency: "USD".into(),
            exchange: "NMS".into(),
            regular_price: 100.0,
            regular_prev_close: 100.0,
            market_cap: Some(2.4e12),
            extended_price: Some(100.31),
            extended_prev_close: Some(100.0),
            session: MarketSession::PreMarket,
            windows: w,
            gmtoffset_sec: -18000,
            stale: false,
            last_updated_ms: Some(now_ms),
            spark: Vec::new(),
        };

        assert_eq!(secondary_line(&q), "Pre-market +0.31%");
        let row = row_display(&q, ChangeMode::PercentageChange);
        assert_eq!(row.change, "+0.00%"); // regular, not the pre-market move
        assert!(!row.gain);
        assert_eq!(row.secondary, "Pre-market +0.31%");
    }

    #[test]
    fn classify_regular_hours_with_empty_secondary() {
        let w = typical_windows();
        let now_ms = day_start_ms() + hours_ms(15) + 30 * 60_000; // 10:30 ET
        assert_eq!(classify_session(now_ms, &w), MarketSession::Regular);

        // Even if a stray extended price is present, regular hours show no secondary line.
        let q = acceptance_stock(MarketSession::Regular);
        assert!(q.extended_price.is_some());
        assert_eq!(secondary_line(&q), "");
        let row = row_display(&q, ChangeMode::PercentageChange);
        assert_eq!(row.change, "+2.40%");
        assert!(row.gain);
        assert_eq!(row.secondary, "");
    }

    #[test]
    fn closed_session_keeps_after_hours_secondary_when_extended_data_exists() {
        // Closed with usable extended data: the last post-market move stays visible.
        let q = acceptance_stock(MarketSession::Closed);
        assert_eq!(secondary_line(&q), "After hours −0.60%");
        let row = row_display(&q, ChangeMode::PercentageChange);
        assert_eq!(row.change, "+2.40%");
        assert!(row.gain);
        assert_eq!(row.secondary, "After hours −0.60%");

        // Closed with NO usable extended data: empty secondary (not "After hours —").
        let mut no_ext = acceptance_stock(MarketSession::Closed);
        no_ext.extended_price = None;
        assert_eq!(secondary_line(&no_ext), "");
        let row = row_display(&no_ext, ChangeMode::PercentageChange);
        assert_eq!(row.change, "+2.40%");
        assert!(row.gain);
        assert_eq!(row.secondary, "");

        // Closed where extended price exists but the extended percentage is
        // undefined (extended prev close and regular prev close both zero).
        let mut zero_base = acceptance_stock(MarketSession::Closed);
        zero_base.extended_prev_close = Some(0.0);
        zero_base.regular_prev_close = 0.0;
        assert_eq!(zero_base.extended_change_pct(), None);
        assert_eq!(secondary_line(&zero_base), "");
    }

    #[test]
    fn literal_9pm_et_scenario_row_keeps_after_hours_line() {
        // Fixed windows: regular 13:30-20:00 UTC, post 20:00-24:00 UTC.
        // 02:00 UTC on 2025-12-16 is 21:00 EST (9 PM ET) on 2025-12-15 ->
        // post-market has ended, so the session is Closed ...
        let w = typical_windows();
        let at_9pm_et = day_start_ms() + hours_ms(26); // 2025-12-16 02:00 UTC
        assert_eq!(classify_session(at_9pm_et, &w), MarketSession::Closed);

        // ... yet the watchlist row still shows regular +2.40% with the
        // after-hours -0.60% beneath it.
        let q = QuoteSnapshot {
            symbol: "AAPL".into(),
            name: "Apple Inc.".into(),
            currency: "USD".into(),
            exchange: "NMS".into(),
            regular_price: 102.4,
            regular_prev_close: 100.0,
            market_cap: Some(2.4e12),
            extended_price: Some(101.784),
            extended_prev_close: Some(102.4),
            session: classify_session(at_9pm_et, &w),
            windows: w,
            gmtoffset_sec: -18000,
            stale: false,
            last_updated_ms: Some(at_9pm_et),
            spark: Vec::new(),
        };
        assert_eq!(secondary_line(&q), "After hours −0.60%");
        let row = row_display(&q, ChangeMode::PercentageChange);
        assert_eq!(row.change, "+2.40%");
        assert!(row.gain);
        assert_eq!(row.secondary, "After hours −0.60%");

        // Same row one hour earlier, 21:00 UTC (still PostMarket): identical secondary.
        let at_9pm_utc = day_start_ms() + hours_ms(21);
        assert_eq!(classify_session(at_9pm_utc, &w), MarketSession::PostMarket);
        let mut post_q = q.clone();
        post_q.session = classify_session(at_9pm_utc, &w);
        post_q.last_updated_ms = Some(at_9pm_utc);
        assert_eq!(secondary_line(&post_q), "After hours −0.60%");
        let post_row = row_display(&post_q, ChangeMode::PercentageChange);
        assert_eq!(post_row.change, "+2.40%");
        assert!(post_row.gain);
        assert_eq!(post_row.secondary, "After hours −0.60%");
    }

    #[test]
    fn weekend_with_weekday_windows_is_closed() {
        let w = typical_windows(); // Monday's windows
        // Saturday 2025-12-20 17:00 UTC, Sunday 2025-12-21 17:00 UTC.
        let saturday = day_start_ms() + hours_ms(5 * 24 + 17);
        let sunday = day_start_ms() + hours_ms(6 * 24 + 17);
        assert_eq!(classify_session(saturday, &w), MarketSession::Closed);
        assert_eq!(classify_session(sunday, &w), MarketSession::Closed);

        // Weekend snapshot still holding Friday's post-market data: the
        // after-hours line remains visible under the regular change.
        let friday_data = acceptance_stock(MarketSession::Closed);
        assert_eq!(secondary_line(&friday_data), "After hours −0.60%");
        let row = row_display(&friday_data, ChangeMode::PercentageChange);
        assert_eq!(row.change, "+2.40%");
        assert!(row.gain);
        assert_eq!(row.secondary, "After hours −0.60%");

        // Weekend snapshot without extended data: empty secondary.
        let mut no_ext = acceptance_stock(MarketSession::Closed);
        no_ext.extended_price = None;
        assert_eq!(secondary_line(&no_ext), "");
        assert_eq!(row_display(&no_ext, ChangeMode::PercentageChange).secondary, "");
    }

    // ---- 4. windows with None / malformed fields --------------------------

    #[test]
    fn windows_with_none_fields() {
        let d = day_start_ms();
        let all_none = SessionWindows::default();
        for h in [0, 12, 15, 21, 23] {
            assert_eq!(
                classify_session(d + hours_ms(h), &all_none),
                MarketSession::Closed,
                "default windows must classify as Closed at hour {h}"
            );
        }

        let only_regular = SessionWindows {
            pre: None,
            regular: Some((d + hours_ms(13) + 30 * 60_000, d + hours_ms(20))),
            post: None,
        };
        assert_eq!(
            classify_session(d + hours_ms(12), &only_regular),
            MarketSession::Closed,
            "no pre window => pre-open is Closed"
        );
        assert_eq!(
            classify_session(d + hours_ms(15), &only_regular),
            MarketSession::Regular
        );
        assert_eq!(
            classify_session(d + hours_ms(21), &only_regular),
            MarketSession::Closed,
            "no post window => after-close is Closed"
        );

        let pre_and_post_only = SessionWindows {
            pre: Some((d + hours_ms(8), d + hours_ms(13))),
            regular: None,
            post: Some((d + hours_ms(20), d + hours_ms(24))),
        };
        assert_eq!(
            classify_session(d + hours_ms(9), &pre_and_post_only),
            MarketSession::PreMarket
        );
        assert_eq!(
            classify_session(d + hours_ms(15), &pre_and_post_only),
            MarketSession::Closed,
            "no regular window => mid-day is Closed"
        );
        assert_eq!(
            classify_session(d + hours_ms(22), &pre_and_post_only),
            MarketSession::PostMarket
        );

        // Malformed windows (start >= end) never match.
        let malformed = SessionWindows {
            pre: Some((d + hours_ms(12), d + hours_ms(12))),
            regular: Some((d + hours_ms(20), d + hours_ms(13))),
            post: Some((d + hours_ms(21), d + hours_ms(21))),
        };
        for h in [0, 9, 12, 15, 20, 21, 23] {
            assert_eq!(
                classify_session(d + hours_ms(h), &malformed),
                MarketSession::Closed,
                "malformed windows must classify as Closed at hour {h}"
            );
        }
    }

    #[test]
    fn extended_secondary_without_usable_extended_quote_is_empty() {
        // Post-market but extended_price missing.
        let mut q = acceptance_stock(MarketSession::PostMarket);
        q.extended_price = None;
        assert_eq!(secondary_line(&q), "");
        assert_eq!(row_display(&q, ChangeMode::PercentageChange).secondary, "");

        // Pre-market with zero extended prev close -> extended pct undefined.
        let mut q = acceptance_stock(MarketSession::PreMarket);
        q.extended_prev_close = Some(0.0);
        q.regular_prev_close = 0.0;
        assert_eq!(q.extended_change_pct(), None);
        assert_eq!(secondary_line(&q), "");
    }

    // ---- 5. formatting: pct / abs / price / market cap --------------------

    #[test]
    fn format_change_pct_cases() {
        assert_eq!(format_change_pct(1.25), "+1.25%");
        assert_eq!(format_change_pct(2.4), "+2.40%");
        assert_eq!(format_change_pct(-0.6), "−0.60%");
        assert_eq!(format_change_pct(0.0), "+0.00%");
        assert_eq!(format_change_pct(-0.0), "+0.00%");
        assert_eq!(format_change_pct(-0.001), "+0.00%"); // never "-0.00%"
        assert_eq!(format_change_pct(0.006), "+0.01%");
        assert_eq!(format_change_pct(-0.006), "−0.01%");
        assert_eq!(format_change_pct(f64::NAN), "—");
        assert_eq!(format_change_pct(f64::INFINITY), "—");
        assert_eq!(format_change_pct(f64::NEG_INFINITY), "—");
    }

    #[test]
    fn format_change_abs_cases() {
        assert_eq!(format_change_abs(2.4, "USD"), "+2.40");
        assert_eq!(format_change_abs(2.86, "USD"), "+2.86");
        assert_eq!(format_change_abs(-0.5, "USD"), "−0.50");
        assert_eq!(format_change_abs(0.0, "USD"), "+0.00");
        assert_eq!(format_change_abs(-0.0, "USD"), "+0.00");
        assert_eq!(format_change_abs(-0.001, "USD"), "+0.00");
        assert_eq!(format_change_abs(1234.5, "USD"), "+1,234.50");
        assert_eq!(format_change_abs(-1234.5, "USD"), "−1,234.50");
        assert_eq!(format_change_abs(f64::NAN, "USD"), "—");
    }

    #[test]
    fn format_price_cases() {
        assert_eq!(format_price(231.45), "231.45");
        assert_eq!(format_price(1234.56), "1,234.56");
        assert_eq!(format_price(1000000.0), "1,000,000.00");
        assert_eq!(format_price(999.999), "1,000.00");
        assert_eq!(format_price(0.5), "0.50");
        assert_eq!(format_price(-1234.5), "-1,234.50");
        // Sub-dollar values keep their significant digits instead of "0.00".
        assert_eq!(format_price(0.1234), "0.1234");
        assert_eq!(format_price(0.001234), "0.001234");
        assert_eq!(format_price(0.00001234), "0.00001234");
        assert_eq!(format_price(-0.001), "-0.001");
        assert_eq!(format_price(0.31), "0.31");
        assert_eq!(format_price(f64::NAN), "—");
    }

    #[test]
    fn format_market_cap_cases() {
        assert_eq!(format_market_cap(Some(2.4e12)), "2.40T");
        assert_eq!(format_market_cap(Some(812.5e9)), "812.50B");
        assert_eq!(format_market_cap(Some(45.6e6)), "45.60M");
        assert_eq!(format_market_cap(Some(1.5e3)), "1.50K");
        assert_eq!(format_market_cap(Some(500.0)), "500.00");
        assert_eq!(format_market_cap(None), "—");
        assert_eq!(format_market_cap(Some(f64::NAN)), "—");
        assert_eq!(format_market_cap(Some(-1.0)), "—");
    }

    // ---- 6. hover formatting ----------------------------------------------

    #[test]
    fn format_hover_intraday_includes_date_and_time() {
        // Monday 2025-12-15 21:00 UTC = 16:00 EST (UTC-5).
        let t = Utc
            .with_ymd_and_hms(2025, 12, 15, 21, 0, 0)
            .unwrap()
            .timestamp_millis();
        assert_eq!(format_hover(t, ChartRange::D1, -5 * 3600), "Dec 15, 2025 at 4:00 PM");
        assert_eq!(format_hover(t, ChartRange::W1, -5 * 3600), "Dec 15, 2025 at 4:00 PM");
        // Same instant at UTC.
        assert_eq!(format_hover(t, ChartRange::D1, 0), "Dec 15, 2025 at 9:00 PM");
    }

    #[test]
    fn format_hover_midnight_noon_and_shifted_day() {
        // 00:05 UTC on Tuesday -> "Tue, 12:05 AM" at UTC.
        let midnight = Utc
            .with_ymd_and_hms(2025, 12, 16, 0, 5, 0)
            .unwrap()
            .timestamp_millis();
        assert_eq!(format_hover(midnight, ChartRange::D1, 0), "Dec 16, 2025 at 12:05 AM");

        // 12:30 UTC -> "Mon, 12:30 PM".
        let noon = Utc
            .with_ymd_and_hms(2025, 12, 15, 12, 30, 0)
            .unwrap()
            .timestamp_millis();
        assert_eq!(format_hover(noon, ChartRange::D1, 0), "Dec 15, 2025 at 12:30 PM");

        // 20:00 UTC + 5:30 (IST) -> Tuesday 01:30 local.
        let evening = Utc
            .with_ymd_and_hms(2025, 12, 15, 20, 0, 0)
            .unwrap()
            .timestamp_millis();
        assert_eq!(format_hover(evening, ChartRange::D1, 19_800), "Dec 16, 2025 at 1:30 AM");
        assert_eq!(format_hover(evening, ChartRange::M1, 19_800), "Dec 16, 2025 at 1:30 AM");
        // 20:00 UTC - 5:00 -> still Monday 15:00.
        assert_eq!(format_hover(evening, ChartRange::D1, -18_000), "Dec 15, 2025 at 3:00 PM");
    }

    #[test]
    fn format_hover_long_ranges_use_date() {
        // Monday 2025-12-15 21:00 UTC.
        let t = Utc
            .with_ymd_and_hms(2025, 12, 15, 21, 0, 0)
            .unwrap()
            .timestamp_millis();
        // 1M is 30-minute data, so it keeps the clock time.
        assert_eq!(format_hover(t, ChartRange::M1, -5 * 3600), "Dec 15, 2025 at 4:00 PM");
        for range in [
            ChartRange::M3,
            ChartRange::M6,
            ChartRange::Ytd,
            ChartRange::Y1,
            ChartRange::Y2,
            ChartRange::Y5,
            ChartRange::Y10,
            ChartRange::All,
        ] {
            assert_eq!(format_hover(t, range, -5 * 3600), "Dec 15, 2025");
        }
        assert_eq!(format_hover(t, ChartRange::Y1, 0), "Dec 15, 2025");
        // Out-of-range timestamp renders as a dash instead of panicking.
        assert_eq!(format_hover(i64::MAX, ChartRange::D1, 0), "—");
    }

    #[test]
    fn viewer_offset_uses_the_pc_timezone_with_dst() {
        use chrono::{Local, TimeZone};

        // A July instant and a December one can have different offsets.
        for t in [
            Utc.with_ymd_and_hms(2026, 7, 15, 13, 30, 0)
                .unwrap()
                .timestamp_millis(),
            Utc.with_ymd_and_hms(2026, 12, 15, 21, 0, 0)
                .unwrap()
                .timestamp_millis(),
        ] {
            let expected = Local
                .timestamp_millis_opt(t)
                .unwrap()
                .format("%b %-d, %Y at %-I:%M %p")
                .to_string();
            assert_eq!(format_hover(t, ChartRange::D1, viewer_offset_sec(t)), expected);
        }
    }

    // ---- 7. zero / None percentage edge cases in row_display --------------

    #[test]
    fn zero_and_none_pct_edges() {
        // Previous close zero -> percentage undefined.
        let q = QuoteSnapshot {
            regular_price: 102.4,
            regular_prev_close: 0.0,
            market_cap: None,
            session: MarketSession::Regular,
            ..QuoteSnapshot::default()
        };
        assert_eq!(q.regular_change_pct(), None);
        let pct_row = row_display(&q, ChangeMode::PercentageChange);
        assert_eq!(pct_row.change, "—");
        assert!(!pct_row.gain);
        assert_eq!(pct_row.secondary, "");
        let abs_row = row_display(&q, ChangeMode::PriceChange);
        assert_eq!(abs_row.change, "—");
        assert!(!abs_row.gain);
        let cap_row = row_display(&q, ChangeMode::MarketCap);
        assert_eq!(cap_row.change, "—");
        assert!(!cap_row.gain);

        // Completely empty snapshot: all dashes, gain false.
        let empty = QuoteSnapshot::default();
        for mode in [
            ChangeMode::PriceChange,
            ChangeMode::PercentageChange,
            ChangeMode::MarketCap,
        ] {
            let row = row_display(&empty, mode);
            assert_eq!(row.change, "—");
            assert!(!row.gain);
            assert_eq!(row.secondary, "");
        }

        // Exactly flat regular session: "+0.00%" / "+0.00", gain false.
        let flat = QuoteSnapshot {
            regular_price: 100.0,
            regular_prev_close: 100.0,
            market_cap: Some(0.0),
            ..QuoteSnapshot::default()
        };
        let flat_pct = row_display(&flat, ChangeMode::PercentageChange);
        assert_eq!(flat_pct.change, "+0.00%");
        assert!(!flat_pct.gain);
        let flat_abs = row_display(&flat, ChangeMode::PriceChange);
        assert_eq!(flat_abs.change, "+0.00");
        assert!(!flat_abs.gain);
        let flat_cap = row_display(&flat, ChangeMode::MarketCap);
        assert_eq!(flat_cap.change, "0.00");
        assert!(!flat_cap.gain);

        // Losing regular session: negative percent, gain false.
        let loser = QuoteSnapshot {
            regular_price: 99.5,
            regular_prev_close: 100.0,
            market_cap: Some(2.4e12),
            session: MarketSession::PostMarket,
            extended_price: Some(100.1),
            extended_prev_close: Some(100.0),
            ..QuoteSnapshot::default()
        };
        let loser_pct = row_display(&loser, ChangeMode::PercentageChange);
        assert_eq!(loser_pct.change, "−0.50%");
        assert!(!loser_pct.gain);
        assert_eq!(loser_pct.secondary, "After hours +0.10%");
        let loser_abs = row_display(&loser, ChangeMode::PriceChange);
        assert_eq!(loser_abs.change, "−0.50");
        assert!(!loser_abs.gain);
        // Market cap mode changes only the primary text, never the gain flag or secondary.
        let loser_cap = row_display(&loser, ChangeMode::MarketCap);
        assert_eq!(loser_cap.change, "2.40T");
        assert!(!loser_cap.gain);
        assert_eq!(loser_cap.secondary, "After hours +0.10%");

        // NaN price with a valid previous close -> dash, gain false.
        let nan_q = QuoteSnapshot {
            regular_price: f64::NAN,
            regular_prev_close: 100.0,
            ..QuoteSnapshot::default()
        };
        let nan_row = row_display(&nan_q, ChangeMode::PercentageChange);
        assert_eq!(nan_row.change, "—");
        assert!(!nan_row.gain);
    }

    #[test]
    fn change_mode_cycles_in_apple_order() {
        assert_eq!(ChangeMode::default(), ChangeMode::PriceChange);
        assert_eq!(ChangeMode::PriceChange.next(), ChangeMode::PercentageChange);
        assert_eq!(ChangeMode::PercentageChange.next(), ChangeMode::MarketCap);
        assert_eq!(ChangeMode::MarketCap.next(), ChangeMode::PriceChange);
    }

    // ---- 8. custom range readout ------------------------------------------

    #[test]
    fn custom_range_display_gain() {
        let d = custom_range_display(Some(141.22), Some(145.10));
        assert_eq!(d.start_price, "141.22");
        assert_eq!(d.end_price, "145.10");
        assert_eq!(d.change, "+2.75%"); // 145.10 / 141.22 - 1 = +2.7475%
        assert!(d.gain);
    }

    #[test]
    fn custom_range_display_loss() {
        let d = custom_range_display(Some(145.10), Some(141.22));
        assert_eq!(d.start_price, "145.10");
        assert_eq!(d.end_price, "141.22");
        assert_eq!(d.change, "−2.67%"); // 141.22 / 145.10 - 1 = -2.6736%
        assert!(!d.gain);
    }

    #[test]
    fn custom_range_display_flat() {
        let d = custom_range_display(Some(100.0), Some(100.0));
        assert_eq!(d.change, "+0.00%");
        assert!(!d.gain, "flat is not a gain");
    }

    #[test]
    fn custom_range_display_missing_endpoints() {
        // Missing start: price dash, no percent (cannot divide by nothing).
        let no_start = custom_range_display(None, Some(145.10));
        assert_eq!(no_start.start_price, "—");
        assert_eq!(no_start.end_price, "145.10");
        assert_eq!(no_start.change, "—");
        assert!(!no_start.gain);

        // Missing end: same treatment for the end price.
        let no_end = custom_range_display(Some(141.22), None);
        assert_eq!(no_end.start_price, "141.22");
        assert_eq!(no_end.end_price, "—");
        assert_eq!(no_end.change, "—");
        assert!(!no_end.gain);

        // Both missing.
        let none = custom_range_display(None, None);
        assert_eq!(none.start_price, "—");
        assert_eq!(none.end_price, "—");
        assert_eq!(none.change, "—");
        assert!(!none.gain);
    }

    #[test]
    fn custom_range_display_zero_or_negative_start_guards_percent() {
        // Zero start: division undefined, prices still render.
        let zero = custom_range_display(Some(0.0), Some(145.10));
        assert_eq!(zero.start_price, "0.00");
        assert_eq!(zero.end_price, "145.10");
        assert_eq!(zero.change, "—");
        assert!(!zero.gain);

        // Negative start: the ratio would flip the sign of the move.
        let negative = custom_range_display(Some(-10.0), Some(5.0));
        assert_eq!(negative.start_price, "-10.00");
        assert_eq!(negative.change, "—");
        assert!(!negative.gain);
    }

    #[test]
    fn custom_range_display_non_finite_endpoints() {
        let nan_start = custom_range_display(Some(f64::NAN), Some(145.0));
        assert_eq!(nan_start.start_price, "—");
        assert_eq!(nan_start.change, "—");
        assert!(!nan_start.gain);

        let inf_end = custom_range_display(Some(100.0), Some(f64::INFINITY));
        assert_eq!(inf_end.end_price, "—");
        assert_eq!(inf_end.change, "—");
        assert!(!inf_end.gain);
    }

    #[test]
    fn custom_range_display_formats_large_prices_with_separators() {
        let d = custom_range_display(Some(1234.56), Some(1300.0));
        assert_eq!(d.start_price, "1,234.56");
        assert_eq!(d.end_price, "1,300.00");
        assert_eq!(d.change, "+5.30%"); // 1300 / 1234.56 - 1 = +5.2997%
        assert!(d.gain);
    }
}
