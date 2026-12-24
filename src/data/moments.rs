//! Deterministic "Key moments" detection — DATA ONLY.
//!
//! Pure, deterministic post-processing over the candles and corporate events
//! already returned by `yahoo::YahooClient::fetch_series_with_events`. No I/O,
//! no new providers, no AI, no UI types. The app/chart owner maps
//! [`KeyMoment::index`] onto the chart X axis and [`KeyMoment::price`] onto
//! the same padded bounds as the drawn path.
//!
//! # App API
//!
//! ```ignore
//! let fetched = client.fetch_series_with_events(&symbol, range)?;
//! let exchange_offset = fetched.offset_sec.unwrap_or(quote_offset);
//! let moments = data::moments::detect_moments(
//!     range,
//!     &fetched.series.candles,
//!     &fetched.events,
//!     exchange_offset, // EXCHANGE UTC offset (exchange-local day grouping)
//! );
//! ```
//!
//! - [`supports_moments`] is true for 1M and longer (`M1`, `M3`, `M6`, `Ytd`,
//!   `Y1`, `Y2`, `Y5`, `Y10`, `All`); `D1`/`W1` return an empty list.
//! - `exchange_offset_sec` is the exchange's UTC offset from the series/quote
//!   response. It is used only to group `M1` 30-minute bars into exchange-local
//!   trading days and to snap event dates to the same local calendar dates.
//!   (A constant exchange offset across a 1M window is plenty: regular-session
//!   bars sit far from midnight even around a DST switch.)
//! - [`detect_moments`] returns at most [`MAX_MOMENTS`] (5) entries sorted by
//!   significance descending (ties: lower candle index first). Each `index` is
//!   a candle index into the displayed series; `price` is that candle's close.
//!
//! # Detection rules
//!
//! *Periods:* `M1` rolls 30-minute candles into one period per exchange-local
//! day (last close, summed volume, period high/low close for anchor placement).
//! Every longer supported range uses one candle per period (daily, weekly or
//! monthly, as returned by Yahoo).
//!
//! *Price moves* ([`MomentKind::PriceMove`]): close-to-close percent move vs
//! the previous period, kept when `|move| >= max(2%, 2.5 * median |move|)`.
//! Top [`MAX_PRICE_MOMENTS`] (4) by absolute move, never two adjacent periods.
//! The marker anchors at the period's high close for up-moves and low close for
//! down-moves (for daily+ candles that is simply the candle itself).
//!
//! *Volume spikes* ([`MomentKind::VolumeSpike`]): period volume `>= 2.5x` the
//! median of up to the previous 20 valid positive periods, requiring at least
//! 5 baseline periods. Top [`MAX_VOLUME_MOMENTS`] (2), not adjacent to a
//! selected price move (or to each other). Missing/zero volume simply yields no
//! volume moments. When a period has multiple bars its volume is the sum.
//!
//! *Splits* ([`MomentKind::Split`]): every valid split is a candidate (ratio
//! never thresholded). *Dividends* ([`MomentKind::Dividend`]): only material
//! ones — cash amount at least `0.5%` of the matched candle's close — and at
//! most [`MAX_MATERIAL_DIVIDENDS`] (2) highest-yield candidates per range.
//! Both match to the latest period at or before the event's exchange-local
//! date (so a weekend/holiday event snaps back to the prior trading day, and
//! weekly/monthly events land in the period that contains them).
//!
//! *Cap and priority:* candidates get a category-weighted
//! [`KeyMoment::significance`] score (`Split > PriceMove > Dividend >
//! VolumeSpike`, within a category proportional to ratio / |move| / yield /
//! ratio). Walking that ranking, at most one marker is kept per period and the
//! list stops at [`MAX_MOMENTS`] (5).

use std::cmp::Ordering;

use super::types::{Candle, ChartRange};
use super::yahoo::{CorporateEvent, CorporateEventKind};

/// Hard cap on returned key moments per range.
pub const MAX_MOMENTS: usize = 5;
/// Absolute floor for a price move, in percent.
pub const MIN_PRICE_MOVE_PCT: f64 = 2.0;
/// Price move must also be at least this multiple of the median absolute move.
pub const PRICE_MOVE_MEDIAN_MULTIPLE: f64 = 2.5;
/// Most price moves that can enter the candidate pool.
pub const MAX_PRICE_MOMENTS: usize = 4;
/// Volume must be at least this multiple of its trailing median.
pub const VOLUME_MEDIAN_MULTIPLE: f64 = 2.5;
/// Number of prior periods considered for the trailing volume median.
pub const VOLUME_BASELINE_WINDOW: usize = 20;
/// Minimum number of prior valid volumes needed before flagging a spike.
pub const VOLUME_MIN_BASELINE: usize = 5;
/// Most volume spikes that can enter the candidate pool.
pub const MAX_VOLUME_MOMENTS: usize = 2;
/// A dividend is material when amount / price is at least this many percent.
pub const MATERIAL_DIVIDEND_YIELD_PCT: f64 = 0.5;
/// Most material dividends that can enter the candidate pool.
pub const MAX_MATERIAL_DIVIDENDS: usize = 2;

const DAY_MS: i64 = 86_400_000;
const SIGNIFICANCE_SPLIT: f64 = 4_000.0;
const SIGNIFICANCE_PRICE: f64 = 3_000.0;
const SIGNIFICANCE_DIVIDEND: f64 = 2_000.0;
const SIGNIFICANCE_VOLUME: f64 = 1_000.0;
/// Within-category strength is capped below the next category's base so the
/// category priority is total (putting score on a single comparable scale).
const STRENGTH_CAP: f64 = 999.0;

/// What produced a key moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MomentKind {
    /// Notable close-to-close move over one period/day.
    PriceMove,
    /// Unusual trading volume vs trailing median.
    VolumeSpike,
    /// Stock split corporate event.
    Split,
    /// Material cash dividend corporate event.
    Dividend,
}

/// One deterministic key moment anchored to a candle in the displayed series.
///
/// `index` is the candle index for the chart X axis; `price` is that candle's
/// close and should be mapped with the same bounds as the path for the Y axis.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyMoment {
    /// Index into the series' candles (the anchored candle).
    pub index: usize,
    /// Timestamp (epoch-ms) of the anchored candle.
    pub t_ms: i64,
    /// Price (close) of the anchored candle.
    pub price: f64,
    pub kind: MomentKind,
    /// Signed percent close-to-close move for `PriceMove`.
    pub move_pct: Option<f64>,
    /// Volume / trailing median volume for `VolumeSpike`.
    pub volume_ratio: Option<f64>,
    /// Cash dividend per share for `Dividend`.
    pub dividend_amount: Option<f64>,
    /// Dividend amount / anchored price * 100 for `Dividend`.
    pub dividend_yield_pct: Option<f64>,
    /// Split ratio (numerator / denominator, e.g. 10.0 for 10:1) for `Split`.
    pub split_ratio: Option<f64>,
    /// Split numerator for `Split`.
    pub split_numerator: Option<f64>,
    /// Split denominator for `Split`.
    pub split_denominator: Option<f64>,
    /// Original event timestamp (epoch-ms) for corporate events; `None` for
    /// price/volume moments. Useful when a weekly/monthly candle's timestamp is
    /// the period start rather than the event's exact date.
    pub event_t_ms: Option<i64>,
    /// Category-weighted ranking score; higher is more significant. Splits
    /// (4000+) > price moves (3000+) > material dividends (2000+) > volume
    /// spikes (1000+); within a category the raw strength is added (capped below
    /// the next category base).
    pub significance: f64,
}

/// Whether key moments are derived for this range (1M and longer; skip 1D/1W).
pub fn supports_moments(range: ChartRange) -> bool {
    !matches!(range, ChartRange::D1 | ChartRange::W1)
}

#[derive(Debug, Clone, Copy)]
struct Period {
    /// Candle index of the period's last bar (close/anchor for volume/events).
    last_index: usize,
    /// Index of the highest close within the period.
    high_index: usize,
    /// Index of the lowest close within the period.
    low_index: usize,
    high_price: f64,
    low_price: f64,
    close: f64,
    volume: Option<f64>,
    /// Exchange-local day number (days since epoch after offset).
    local_day: i64,
}

struct Scored {
    period_order: usize,
    moment: KeyMoment,
}

fn local_day(t_ms: i64, offset_ms: i64) -> i64 {
    t_ms.saturating_add(offset_ms).div_euclid(DAY_MS)
}

fn add_bucket_volume(total: &mut Option<f64>, next: Option<f64>) {
    if let Some(v) = next.filter(|v| v.is_finite() && *v >= 0.0) {
        *total = Some(total.map_or(v, |t| t + v));
    }
}

fn build_periods(candles: &[Candle], range: ChartRange, offset_sec: i32) -> Vec<Period> {
    let offset_ms = (offset_sec as i64).saturating_mul(1000);
    if range != ChartRange::M1 {
        return candles
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let volume = c.volume.filter(|v| v.is_finite() && *v >= 0.0);
                Period {
                    last_index: i,
                    high_index: i,
                    low_index: i,
                    high_price: c.price,
                    low_price: c.price,
                    close: c.price,
                    volume,
                    local_day: local_day(c.t_ms, offset_ms),
                }
            })
            .collect();
    }

    let mut periods: Vec<Period> = Vec::new();
    for (i, c) in candles.iter().enumerate() {
        let day = local_day(c.t_ms, offset_ms);
        let same_day = periods.last().is_some_and(|p| p.local_day == day);
        if same_day {
            let p = periods.last_mut().expect("checked non-empty");
            p.last_index = i;
            p.close = c.price;
            if c.price.is_finite() {
                if !p.high_price.is_finite() || c.price > p.high_price {
                    p.high_price = c.price;
                    p.high_index = i;
                }
                if !p.low_price.is_finite() || c.price < p.low_price {
                    p.low_price = c.price;
                    p.low_index = i;
                }
            }
            add_bucket_volume(&mut p.volume, c.volume);
        } else {
            let volume = c.volume.filter(|v| v.is_finite() && *v >= 0.0);
            periods.push(Period {
                last_index: i,
                high_index: i,
                low_index: i,
                high_price: c.price,
                low_price: c.price,
                close: c.price,
                volume,
                local_day: day,
            });
        }
    }
    periods
}

fn median(values: &[f64]) -> Option<f64> {
    let mut vals: Vec<f64> = values
        .iter()
        .copied()
        .filter(|v| v.is_finite())
        .collect();
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let n = vals.len();
    Some(if n % 2 == 1 {
        vals[n / 2]
    } else {
        (vals[n / 2 - 1] + vals[n / 2]) / 2.0
    })
}

fn score(base: f64, strength: f64) -> f64 {
    let strength = if strength.is_finite() && strength > 0.0 {
        strength
    } else {
        0.0
    };
    base + strength.min(STRENGTH_CAP)
}

fn kind_rank(kind: MomentKind) -> u8 {
    match kind {
        MomentKind::Split => 3,
        MomentKind::PriceMove => 2,
        MomentKind::Dividend => 1,
        MomentKind::VolumeSpike => 0,
    }
}

fn select_price_moments(periods: &[Period], candles: &[Candle]) -> Vec<Scored> {
    if periods.len() < 2 {
        return Vec::new();
    }
    let mut returns: Vec<(usize, f64)> = Vec::new();
    for i in 1..periods.len() {
        let prev = periods[i - 1].close;
        let cur = periods[i].close;
        if prev.is_finite() && cur.is_finite() && prev > 0.0 && cur > 0.0 {
            let pct = (cur / prev - 1.0) * 100.0;
            if pct.is_finite() {
                returns.push((i, pct));
            }
        }
    }
    if returns.is_empty() {
        return Vec::new();
    }
    let abs_moves: Vec<f64> = returns.iter().map(|(_, pct)| pct.abs()).collect();
    let median_abs = if abs_moves.len() <= 1 {
        0.0
    } else {
        median(&abs_moves).unwrap_or(0.0)
    };
    let threshold = MIN_PRICE_MOVE_PCT.max(PRICE_MOVE_MEDIAN_MULTIPLE * median_abs);

    let mut candidates: Vec<(usize, f64)> = returns
        .into_iter()
        .filter(|(_, pct)| pct.abs() >= threshold)
        .collect();
    candidates.sort_by(|a, b| {
        b.1.abs()
            .partial_cmp(&a.1.abs())
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut chosen: Vec<(usize, f64)> = Vec::new();
    for (order, pct) in candidates {
        if chosen.iter().any(|(o, _)| o.abs_diff(order) <= 1) {
            continue;
        }
        chosen.push((order, pct));
        if chosen.len() >= MAX_PRICE_MOMENTS {
            break;
        }
    }

    chosen
        .into_iter()
        .filter_map(|(order, pct)| {
            let period = periods.get(order)?;
            let anchor_index = if pct >= 0.0 {
                period.high_index
            } else {
                period.low_index
            };
            let anchor = candles.get(anchor_index)?;
            if !anchor.price.is_finite() || anchor.price <= 0.0 {
                return None;
            }
            Some(Scored {
                period_order: order,
                moment: KeyMoment {
                    index: anchor_index,
                    t_ms: anchor.t_ms,
                    price: anchor.price,
                    kind: MomentKind::PriceMove,
                    move_pct: Some(pct),
                    volume_ratio: None,
                    dividend_amount: None,
                    dividend_yield_pct: None,
                    split_ratio: None,
                    split_numerator: None,
                    split_denominator: None,
                    event_t_ms: None,
                    significance: score(SIGNIFICANCE_PRICE, pct.abs()),
                },
            })
        })
        .collect()
}

fn select_volume_moments(
    periods: &[Period],
    candles: &[Candle],
    price_orders: &[usize],
) -> Vec<Scored> {
    let mut candidates: Vec<(usize, f64)> = Vec::new();
    for i in 0..periods.len() {
        let Some(volume) = periods[i]
            .volume
            .filter(|v| v.is_finite() && *v > 0.0)
        else {
            continue;
        };
        // Keep volume markers off price-move markers and their immediate neighbors.
        if price_orders.iter().any(|p| p.abs_diff(i) <= 1) {
            continue;
        }
        let mut baseline_values: Vec<f64> = Vec::new();
        for prev in periods[..i].iter().rev() {
            if let Some(v) = prev.volume.filter(|x| x.is_finite() && *x > 0.0) {
                baseline_values.push(v);
                if baseline_values.len() >= VOLUME_BASELINE_WINDOW {
                    break;
                }
            }
        }
        if baseline_values.len() < VOLUME_MIN_BASELINE {
            continue;
        }
        let Some(baseline) = median(&baseline_values) else {
            continue;
        };
        if !baseline.is_finite() || baseline <= 0.0 {
            continue;
        }
        let ratio = volume / baseline;
        if ratio.is_finite() && ratio >= VOLUME_MEDIAN_MULTIPLE {
            candidates.push((i, ratio));
        }
    }

    candidates.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut chosen: Vec<(usize, f64)> = Vec::new();
    for (order, ratio) in candidates {
        if chosen.iter().any(|(o, _)| o.abs_diff(order) <= 1) {
            continue;
        }
        chosen.push((order, ratio));
        if chosen.len() >= MAX_VOLUME_MOMENTS {
            break;
        }
    }

    chosen
        .into_iter()
        .filter_map(|(order, ratio)| {
            let period = periods.get(order)?;
            let anchor_index = period.last_index;
            let anchor = candles.get(anchor_index)?;
            if !anchor.price.is_finite() || anchor.price <= 0.0 {
                return None;
            }
            Some(Scored {
                period_order: order,
                moment: KeyMoment {
                    index: anchor_index,
                    t_ms: anchor.t_ms,
                    price: anchor.price,
                    kind: MomentKind::VolumeSpike,
                    move_pct: None,
                    volume_ratio: Some(ratio),
                    dividend_amount: None,
                    dividend_yield_pct: None,
                    split_ratio: None,
                    split_numerator: None,
                    split_denominator: None,
                    event_t_ms: None,
                    significance: score(SIGNIFICANCE_VOLUME, ratio),
                },
            })
        })
        .collect()
}

/// Match an event to the latest period at or before its exchange-local date
/// (clamped to the first/last displayed period).
fn match_period(periods: &[Period], event_t_ms: i64, offset_ms: i64) -> Option<usize> {
    if periods.is_empty() {
        return None;
    }
    let day = local_day(event_t_ms, offset_ms);
    let mut chosen = 0usize;
    for (i, period) in periods.iter().enumerate() {
        if period.local_day <= day {
            chosen = i;
        } else {
            break;
        }
    }
    Some(chosen)
}

fn select_event_moments(
    periods: &[Period],
    candles: &[Candle],
    events: &[CorporateEvent],
    offset_ms: i64,
) -> (Vec<Scored>, Vec<Scored>) {
    let mut splits: Vec<Scored> = Vec::new();
    let mut dividends: Vec<Scored> = Vec::new();

    for event in events {
        let Some(order) = match_period(periods, event.t_ms, offset_ms) else {
            continue;
        };
        let period = &periods[order];
        let Some(anchor) = candles
            .get(period.last_index)
            .filter(|c| c.price.is_finite() && c.price > 0.0)
        else {
            continue;
        };
        match event.kind {
            CorporateEventKind::Split {
                numerator,
                denominator,
            } => {
                if !numerator.is_finite()
                    || !denominator.is_finite()
                    || numerator <= 0.0
                    || denominator <= 0.0
                {
                    continue;
                }
                let ratio = numerator / denominator;
                if !ratio.is_finite() {
                    continue;
                }
                splits.push(Scored {
                    period_order: order,
                    moment: KeyMoment {
                        index: period.last_index,
                        t_ms: anchor.t_ms,
                        price: anchor.price,
                        kind: MomentKind::Split,
                        move_pct: None,
                        volume_ratio: None,
                        dividend_amount: None,
                        dividend_yield_pct: None,
                        split_ratio: Some(ratio),
                        split_numerator: Some(numerator),
                        split_denominator: Some(denominator),
                        event_t_ms: Some(event.t_ms),
                        significance: score(SIGNIFICANCE_SPLIT, ratio),
                    },
                });
            }
            CorporateEventKind::Dividend { amount } => {
                if !amount.is_finite() || amount <= 0.0 {
                    continue;
                }
                let yield_pct = amount / anchor.price * 100.0;
                if !yield_pct.is_finite() || yield_pct < MATERIAL_DIVIDEND_YIELD_PCT {
                    continue;
                }
                dividends.push(Scored {
                    period_order: order,
                    moment: KeyMoment {
                        index: period.last_index,
                        t_ms: anchor.t_ms,
                        price: anchor.price,
                        kind: MomentKind::Dividend,
                        move_pct: None,
                        volume_ratio: None,
                        dividend_amount: Some(amount),
                        dividend_yield_pct: Some(yield_pct),
                        split_ratio: None,
                        split_numerator: None,
                        split_denominator: None,
                        event_t_ms: Some(event.t_ms),
                        significance: score(SIGNIFICANCE_DIVIDEND, yield_pct),
                    },
                });
            }
        }
    }

    // Keep the strongest split per period (Yahoo never reports duplicates, but
    // the input is public and could). Keep only the top material dividends.
    let dedupe_top = |mut items: Vec<Scored>, cap: usize| -> Vec<Scored> {
        items.sort_by(|a, b| {
            b.moment
                .significance
                .partial_cmp(&a.moment.significance)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.moment.index.cmp(&b.moment.index))
                .then_with(|| a.period_order.cmp(&b.period_order))
        });
        let mut unique: Vec<Scored> = Vec::new();
        for item in items {
            if unique.iter().any(|s| s.period_order == item.period_order) {
                continue;
            }
            unique.push(item);
            if unique.len() >= cap {
                break;
            }
        }
        unique
    };

    (
        dedupe_top(splits, MAX_MOMENTS),
        dedupe_top(dividends, MAX_MATERIAL_DIVIDENDS),
    )
}

/// Derive deterministic key moments for one displayed series.
///
/// See the module documentation for the exact rules. Returns an empty list for
/// `1D`/`1W`, empty candles, or series with nothing notable. Output is capped at
/// [`MAX_MOMENTS`] and sorted by significance descending (ties: lower index).
pub fn detect_moments(
    range: ChartRange,
    candles: &[Candle],
    events: &[CorporateEvent],
    exchange_offset_sec: i32,
) -> Vec<KeyMoment> {
    if !supports_moments(range) || candles.is_empty() {
        return Vec::new();
    }
    let offset_ms = (exchange_offset_sec as i64).saturating_mul(1000);
    let periods = build_periods(candles, range, exchange_offset_sec);
    if periods.is_empty() {
        return Vec::new();
    }

    let price = select_price_moments(&periods, candles);
    let price_orders: Vec<usize> = price.iter().map(|s| s.period_order).collect();
    let (splits, dividends) = select_event_moments(&periods, candles, events, offset_ms);
    let volume = select_volume_moments(&periods, candles, &price_orders);

    let mut pool: Vec<Scored> = Vec::new();
    pool.extend(splits);
    pool.extend(price);
    pool.extend(dividends);
    pool.extend(volume);
    pool.sort_by(|a, b| {
        b.moment
            .significance
            .partial_cmp(&a.moment.significance)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.moment.index.cmp(&b.moment.index))
            .then_with(|| kind_rank(a.moment.kind).cmp(&kind_rank(b.moment.kind)))
            .then_with(|| a.period_order.cmp(&b.period_order))
    });

    let mut selected: Vec<KeyMoment> = Vec::new();
    let mut used_orders: Vec<usize> = Vec::new();
    for candidate in pool {
        if used_orders.contains(&candidate.period_order) {
            continue;
        }
        used_orders.push(candidate.period_order);
        selected.push(candidate.moment);
        if selected.len() >= MAX_MOMENTS {
            break;
        }
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::yahoo::{CorporateEvent, CorporateEventKind};

    const DAY: i64 = 86_400_000;

    /// Day `d` at 00:00 UTC (arithmetic day, no calendar dependency).
    fn t_day(d: i64) -> i64 {
        d * DAY
    }

    /// Day `d` at `hour` UTC.
    fn t_hour(d: i64, hour: f64) -> i64 {
        d * DAY + (hour * 3_600_000.0) as i64
    }

    fn candle_day(d: i64, price: f64, volume: Option<f64>) -> Candle {
        Candle {
            t_ms: t_day(d),
            price,
            volume,
        }
    }

    fn approx(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-6,
            "expected {expected}, got {actual}"
        );
    }

    /// Build daily candles from percent returns applied to `base`.
    /// Return `r[i]` is the move from candle i to candle i+1.
    fn candles_from_returns(returns_pct: &[f64], base: f64, volume: Option<f64>) -> Vec<Candle> {
        let mut out = vec![candle_day(0, base, volume)];
        let mut price = base;
        for (i, pct) in returns_pct.iter().enumerate() {
            price *= 1.0 + pct / 100.0;
            out.push(candle_day(i as i64 + 1, price, volume));
        }
        out
    }

    fn split_event(t_ms: i64, numerator: f64, denominator: f64) -> CorporateEvent {
        CorporateEvent {
            t_ms,
            kind: CorporateEventKind::Split {
                numerator,
                denominator,
            },
        }
    }

    fn dividend_event(t_ms: i64, amount: f64) -> CorporateEvent {
        CorporateEvent {
            t_ms,
            kind: CorporateEventKind::Dividend { amount },
        }
    }

    fn kinds(moments: &[KeyMoment]) -> Vec<MomentKind> {
        moments.iter().map(|m| m.kind).collect()
    }

    // ---- range gating ------------------------------------------------------

    #[test]
    fn moments_only_for_one_month_and_longer() {
        for range in [ChartRange::D1, ChartRange::W1] {
            assert!(!supports_moments(range));
            let candles = vec![
                Candle {
                    t_ms: 0,
                    price: 100.0,
                    volume: Some(1_000.0),
                },
                Candle {
                    t_ms: DAY,
                    price: 130.0,
                    volume: Some(9_000.0),
                },
            ];
            assert!(detect_moments(range, &candles, &[], 0).is_empty());
        }
        for range in [
            ChartRange::M1,
            ChartRange::M3,
            ChartRange::M6,
            ChartRange::Ytd,
            ChartRange::Y1,
            ChartRange::Y2,
            ChartRange::Y5,
            ChartRange::Y10,
            ChartRange::All,
        ] {
            assert!(supports_moments(range));
        }
        assert!(detect_moments(ChartRange::Y1, &[], &[], 0).is_empty());
    }

    #[test]
    fn non_finite_and_degenerate_inputs_never_panic() {
        let candles = vec![
            Candle {
                t_ms: t_day(0),
                price: f64::NAN,
                volume: Some(1000.0),
            },
            Candle {
                t_ms: t_day(1),
                price: 100.0,
                volume: None,
            },
        ];
        assert!(detect_moments(ChartRange::Y1, &candles, &[], 0).is_empty());
        let one = vec![candle_day(0, 100.0, None)];
        assert!(detect_moments(ChartRange::M3, &one, &[], i32::MAX).is_empty());
    }

    // ---- price moves -------------------------------------------------------

    #[test]
    fn price_floor_two_percent_blocks_small_moves() {
        // Moves are ~0.1% except one ~1.9% move -> below the 2% floor.
        let prices = [100.0, 100.1, 100.2, 100.3, 100.4, 100.5, 102.4, 102.5];
        let candles: Vec<Candle> = prices
            .iter()
            .enumerate()
            .map(|(i, p)| candle_day(i as i64, *p, None))
            .collect();
        assert!(detect_moments(ChartRange::M3, &candles, &[], 0).is_empty());

        // Same series with a >2% move at day 6 is detected there.
        let mut prices2 = prices;
        prices2[6] = 103.0;
        let candles: Vec<Candle> = prices2
            .iter()
            .enumerate()
            .map(|(i, p)| candle_day(i as i64, *p, None))
            .collect();
        let moments = detect_moments(ChartRange::M3, &candles, &[], 0);
        assert_eq!(moments.len(), 1);
        let m = &moments[0];
        assert_eq!(m.kind, MomentKind::PriceMove);
        assert_eq!(m.index, 6);
        assert_eq!(m.t_ms, t_day(6));
        assert_eq!(m.price, 103.0);
        let expected = (103.0 / 100.5 - 1.0) * 100.0;
        approx(m.move_pct.unwrap(), expected);
        approx(m.significance, 3000.0 + expected);
        assert!(m.volume_ratio.is_none() && m.event_t_ms.is_none());
    }

    #[test]
    fn price_threshold_is_also_median_relative() {
        // Alternating +/-~4% moves: median |move| ~4%, so 2.5x median ~10%
        // rejects every 4% move; the final 15% move passes.
        let returns = [4.0, -3.846, 4.0, -3.846, 4.0, -3.846, 15.0];
        let candles = candles_from_returns(&returns, 100.0, None);
        let moments = detect_moments(ChartRange::M6, &candles, &[], 0);
        assert_eq!(moments.len(), 1);
        assert_eq!(moments[0].kind, MomentKind::PriceMove);
        assert_eq!(moments[0].index, 7);
        approx(moments[0].move_pct.unwrap(), 15.0);
    }

    #[test]
    fn price_moves_skip_adjacent_periods_and_cap_at_four() {
        // 25 returns, all 0.1% except six separated big moves.
        let mut returns = vec![0.1; 25];
        for (slot, pct) in [(2usize, 9.0), (5, 8.0), (8, 7.0), (11, 6.0), (14, 5.0), (17, 4.0)] {
            returns[slot] = pct;
        }
        let candles = candles_from_returns(&returns, 100.0, None);
        let moments = detect_moments(ChartRange::Y1, &candles, &[], 0);
        assert_eq!(moments.len(), MAX_PRICE_MOMENTS);
        assert!(moments.iter().all(|m| m.kind == MomentKind::PriceMove));
        // Sorted by significance: 9, 8, 7, 6 (the 5 and 4 ones are capped).
        let got: Vec<f64> = moments.iter().map(|m| m.move_pct.unwrap()).collect();
        approx(got[0], 9.0);
        approx(got[1], 8.0);
        approx(got[2], 7.0);
        approx(got[3], 6.0);
        let indices: Vec<usize> = moments.iter().map(|m| m.index).collect();
        assert_eq!(indices, vec![3, 6, 9, 12]); // return slot + 1 (day 0 is the base)
        // Significance strictly descending for distinct moves.
        for pair in moments.windows(2) {
            assert!(pair[0].significance > pair[1].significance);
        }

        // Adjacent big moves: only the larger +8% survives; the +7% on the
        // immediately next period is skipped.
        let mut returns = vec![0.1; 20];
        returns[3] = 8.0;
        returns[4] = 7.0;
        returns[10] = 3.0;
        let candles = candles_from_returns(&returns, 100.0, None);
        let moments = detect_moments(ChartRange::M6, &candles, &[], 0);
        let price_indices: Vec<usize> = moments
            .iter()
            .filter(|m| m.kind == MomentKind::PriceMove)
            .map(|m| m.index)
            .collect();
        assert!(price_indices.contains(&4)); // return slot 3 -> candle 4
        assert!(!price_indices.contains(&5)); // adjacent return slot 4 skipped
        assert!(price_indices.contains(&11));
    }

    #[test]
    fn down_moves_anchor_at_the_period_low() {
        // One big down day after a quiet run: close 90 vs prev 100 (-10%).
        let mut prices = [100.0; 8];
        prices[1] = 100.1;
        prices[2] = 100.0;
        prices[3] = 100.1;
        prices[4] = 100.0;
        prices[5] = 100.1;
        prices[6] = 90.0;
        prices[7] = 90.1;
        let candles: Vec<Candle> = prices
            .iter()
            .enumerate()
            .map(|(i, p)| candle_day(i as i64, *p, None))
            .collect();
        let moments = detect_moments(ChartRange::M3, &candles, &[], 0);
        assert_eq!(moments.len(), 1);
        let m = &moments[0];
        assert_eq!(m.kind, MomentKind::PriceMove);
        assert_eq!(m.index, 6);
        assert_eq!(m.price, 90.0);
        assert!(m.move_pct.unwrap() < 0.0);
        approx(m.move_pct.unwrap(), (90.0 / 100.1 - 1.0) * 100.0);
    }

    // ---- 1M day grouping ---------------------------------------------------

    #[test]
    fn one_month_groups_half_hour_bars_into_exchange_days() {
        // Exchange UTC-5 (ET). Three 30-minute bars per day at 09:30/10:00/10:30 ET
        // = 14:30/15:00/15:30 UTC.
        let offset = -5 * 3600;
        let mut candles: Vec<Candle> = Vec::new();
        let mut prev_close = 100.0;
        for d in 0..9i64 {
            let close = prev_close * 1.002;
            candles.push(Candle {
                t_ms: t_hour(d, 14.5),
                price: prev_close * 1.0005,
                volume: None,
            });
            candles.push(Candle {
                t_ms: t_hour(d, 15.0),
                price: prev_close * 1.001,
                volume: None,
            });
            candles.push(Candle {
                t_ms: t_hour(d, 15.5),
                price: close,
                volume: None,
            });
            prev_close = close;
        }
        // Day 9: +4% close-to-close, intraday high close at the middle bar.
        let day9_close = prev_close * 1.04;
        let day9_high = prev_close * 1.05;
        candles.push(Candle {
            t_ms: t_hour(9, 14.5),
            price: prev_close * 1.01,
            volume: None,
        });
        candles.push(Candle {
            t_ms: t_hour(9, 15.0),
            price: day9_high,
            volume: None,
        });
        candles.push(Candle {
            t_ms: t_hour(9, 15.5),
            price: day9_close,
            volume: None,
        });

        let moments = detect_moments(ChartRange::M1, &candles, &[], offset);
        assert_eq!(moments.len(), 1, "intraday bar noise must not produce extra moments");
        let m = &moments[0];
        assert_eq!(m.kind, MomentKind::PriceMove);
        // Anchored at the day's high-close bar (middle bar of day 9 = index 28).
        assert_eq!(m.index, 9 * 3 + 1);
        assert_eq!(m.t_ms, t_hour(9, 15.0));
        approx(m.price, day9_high);
        approx(m.move_pct.unwrap(), 4.0);
    }

    #[test]
    fn one_month_sums_volume_per_day_for_spike_detection() {
        let offset = 0;
        let mut candles: Vec<Candle> = Vec::new();
        for d in 0..10i64 {
            for (bar, hour) in [(0, 14.5), (1, 15.0), (2, 15.5)] {
                let volume = if d == 8 || d == 9 { 1000.0 } else { 100.0 };
                // Tiny price wiggle so no price moments appear.
                let price = 100.0 + 0.01 * d as f64 + 0.001 * bar as f64;
                candles.push(Candle {
                    t_ms: t_hour(d, hour),
                    price,
                    volume: Some(volume),
                });
            }
        }
        let moments = detect_moments(ChartRange::M1, &candles, &[], offset);
        // Days 0..7 each total 300. Day 8 totals 3000 -> 10x trailing median
        // (8 prior buckets >= MIN_BASELINE 5). Day 9 is adjacent to day 8 so only
        // one volume marker is kept.
        let volume: Vec<&KeyMoment> = moments
            .iter()
            .filter(|m| m.kind == MomentKind::VolumeSpike)
            .collect();
        assert_eq!(volume.len(), 1);
        let m = volume[0];
        assert_eq!(m.index, 8 * 3 + 2); // last bar of day 8
        approx(m.volume_ratio.unwrap(), 10.0);
        assert_eq!(m.t_ms, t_hour(8, 15.5));
    }

    // ---- volume ------------------------------------------------------------

    #[test]
    fn volume_spike_uses_trailing_median_and_ignores_missing_volume() {
        // Quiet prices (small moves under floor), flat 1000 volume, one 3000 day.
        let mut prices = [100.0; 8];
        prices[3] = 100.2;
        let candles: Vec<Candle> = prices
            .iter()
            .enumerate()
            .map(|(i, p)| candle_day(i as i64, *p, Some(if i == 6 { 3000.0 } else { 1000.0 })))
            .collect();
        let moments = detect_moments(ChartRange::M3, &candles, &[], 0);
        assert_eq!(moments.len(), 1);
        let m = &moments[0];
        assert_eq!(m.kind, MomentKind::VolumeSpike);
        assert_eq!(m.index, 6);
        assert_eq!(m.price, 100.0);
        assert_eq!(m.t_ms, t_day(6));
        approx(m.volume_ratio.unwrap(), 3.0);
        approx(m.significance, 1003.0);
        assert!(m.move_pct.is_none() && m.event_t_ms.is_none());

        // 2.49x is below the 2.5x threshold.
        let mut weak = candles.clone();
        weak[6].volume = Some(2490.0);
        assert!(detect_moments(ChartRange::M3, &weak, &[], 0).is_empty());

        // Insufficient baseline (spike at period 4 has only 4 prior periods).
        let mut early: Vec<Candle> = (0..10)
            .map(|d| candle_day(d, 100.0, Some(if d == 4 { 9000.0 } else { 1000.0 })))
            .collect();
        assert!(detect_moments(ChartRange::M3, &early, &[], 0).is_empty());

        // Missing or zero volume: no volume moments (price still works).
        let none: Vec<Candle> = (0..10)
            .map(|d| candle_day(d, 100.0, None))
            .collect();
        assert!(detect_moments(ChartRange::M3, &none, &[], 0).is_empty());
        let zeros: Vec<Candle> = (0..10)
            .map(|d| candle_day(d, 100.0, Some(0.0)))
            .collect();
        assert!(detect_moments(ChartRange::M3, &zeros, &[], 0).is_empty());

        // An early spike with no baseline does not poison later detection.
        early[9].volume = Some(3000.0);
        let moments = detect_moments(ChartRange::M3, &early, &[], 0);
        assert_eq!(moments.len(), 1);
        assert_eq!(moments[0].kind, MomentKind::VolumeSpike);
        assert_eq!(moments[0].index, 9);
    }

    #[test]
    fn volume_moments_near_price_moves_are_suppressed() {
        let mut prices = [100.0; 13];
        for (i, p) in prices.iter_mut().enumerate() {
            *p = 100.0 + 0.05 * (i % 2) as f64; // tiny wiggle
        }
        // Day 6 is a +10% price move.
        for p in prices.iter_mut().skip(6) {
            *p *= 1.10;
        }
        // Day 6 (same), day 7 (adjacent) and day 9 (far) all have high volume.
        let volumes: Vec<f64> = (0..13)
            .map(|d| match d {
                6 | 7 => 5000.0,
                9 => 3000.0,
                _ => 1000.0,
            })
            .collect();
        let candles: Vec<Candle> = prices
            .iter()
            .zip(volumes.iter())
            .enumerate()
            .map(|(d, (price, vol))| candle_day(d as i64, *price, Some(*vol)))
            .collect();
        let moments = detect_moments(ChartRange::Y1, &candles, &[], 0);

        let price_indices: Vec<usize> = moments
            .iter()
            .filter(|m| m.kind == MomentKind::PriceMove)
            .map(|m| m.index)
            .collect();
        assert_eq!(price_indices, vec![6]);
        let volume_indices: Vec<usize> = moments
            .iter()
            .filter(|m| m.kind == MomentKind::VolumeSpike)
            .map(|m| m.index)
            .collect();
        assert_eq!(volume_indices, vec![9]);
        // Price (3000+) ranks above volume (1000+).
        assert_eq!(kinds(&moments), vec![MomentKind::PriceMove, MomentKind::VolumeSpike]);
    }

    #[test]
    fn volume_spikes_are_capped_at_two_non_adjacent() {
        let volumes: Vec<f64> = (0..13)
            .map(|d| match d {
                5 => 5000.0, // 5x
                7 => 4000.0, // 4x (trailing median still 1000)
                9 => 3000.0, // 3x
                _ => 1000.0,
            })
            .collect();
        let candles: Vec<Candle> = volumes
            .iter()
            .enumerate()
            .map(|(d, vol)| candle_day(d as i64, 100.0, Some(*vol)))
            .collect();
        let moments = detect_moments(ChartRange::Y1, &candles, &[], 0);
        assert_eq!(moments.len(), MAX_VOLUME_MOMENTS);
        assert_eq!(kinds(&moments), vec![MomentKind::VolumeSpike; 2]);
        let indices: Vec<usize> = moments.iter().map(|m| m.index).collect();
        assert_eq!(indices, vec![5, 7]);
        approx(moments[0].volume_ratio.unwrap(), 5.0);
        approx(moments[1].volume_ratio.unwrap(), 4.0);
    }

    // ---- corporate events --------------------------------------------------

    #[test]
    fn split_is_always_a_moment_and_dividends_need_materiality() {
        let prices: Vec<f64> = (0..10).map(|d| 100.0 + d as f64).collect();
        let candles: Vec<Candle> = prices
            .iter()
            .enumerate()
            .map(|(d, p)| candle_day(d as i64, *p, None))
            .collect();
        let events = vec![
            // Different time of day on the same exchange-local date still snaps.
            split_event(t_hour(4, 3.0), 4.0, 1.0),
            // 2.0 / 106 = 1.89% -> material.
            dividend_event(t_day(6), 2.0),
            // 0.1 / 107 = 0.093% -> below 0.5%, ignored.
            dividend_event(t_day(7), 0.1),
        ];
        let moments = detect_moments(ChartRange::M3, &candles, &events, 0);
        assert_eq!(moments.len(), 2);

        let split = &moments[0];
        assert_eq!(split.kind, MomentKind::Split);
        assert_eq!(split.index, 4);
        assert_eq!(split.t_ms, t_day(4));
        assert_eq!(split.price, 104.0);
        assert_eq!(split.split_ratio, Some(4.0));
        assert_eq!(split.split_numerator, Some(4.0));
        assert_eq!(split.split_denominator, Some(1.0));
        assert_eq!(split.event_t_ms, Some(t_hour(4, 3.0)));
        approx(split.significance, 4004.0);

        let dividend = &moments[1];
        assert_eq!(dividend.kind, MomentKind::Dividend);
        assert_eq!(dividend.index, 6);
        assert_eq!(dividend.price, 106.0);
        assert_eq!(dividend.dividend_amount, Some(2.0));
        let expected_yield = 2.0 / 106.0 * 100.0;
        approx(dividend.dividend_yield_pct.unwrap(), expected_yield);
        approx(dividend.significance, 2000.0 + expected_yield);
    }

    #[test]
    fn material_dividends_are_capped_at_two_highest_yields() {
        let candles: Vec<Candle> = (0..9)
            .map(|d| candle_day(d, 100.0, None))
            .collect();
        let events = vec![
            dividend_event(t_day(1), 1.0), // 1%
            dividend_event(t_day(2), 2.0), // 2%
            dividend_event(t_day(3), 3.0), // 3%
            dividend_event(t_day(4), 4.0), // 4%
        ];
        let moments = detect_moments(ChartRange::M6, &candles, &events, 0);
        assert_eq!(moments.len(), MAX_MATERIAL_DIVIDENDS);
        assert_eq!(kinds(&moments), vec![MomentKind::Dividend; 2]);
        assert_eq!(moments[0].index, 4);
        assert_eq!(moments[1].index, 3);
        approx(moments[0].dividend_yield_pct.unwrap(), 4.0);
        approx(moments[1].dividend_yield_pct.unwrap(), 3.0);
    }

    #[test]
    fn events_snap_by_exchange_local_date_not_utc() {
        // UTC-5 exchange. Candles at 09:30 ET = 14:30 UTC on Thu/Fri.
        let offset = -5 * 3600;
        let candles = vec![
            Candle {
                t_ms: t_hour(0, 14.5), // Thu local
                price: 100.0,
                volume: None,
            },
            Candle {
                t_ms: t_hour(1, 14.5), // Fri local
                price: 101.0,
                volume: None,
            },
        ];
        // Event timestamp Friday 07:00 ET = 12:00 UTC? day arithmetic: t_hour(1, 12.0)
        // minus 5h = Friday 07:00 local -> snaps to Friday's candle.
        let same_friday = split_event(t_hour(1, 12.0), 2.0, 1.0);
        let moments = detect_moments(ChartRange::Y1, &candles, &[same_friday], offset);
        assert_eq!(moments.len(), 1);
        assert_eq!(moments[0].index, 1);
        assert_eq!(moments[0].kind, MomentKind::Split);

        // Event late Saturday local (t_hour(2, 2.0) UTC = Fri 21:00 ET) snaps back to Friday.
        let sat_local_but_friday_et = split_event(t_hour(2, 2.0), 3.0, 1.0);
        let moments = detect_moments(
            ChartRange::Y1,
            &candles,
            &[sat_local_but_friday_et],
            offset,
        );
        assert_eq!(moments.len(), 1);
        assert_eq!(moments[0].index, 1);
        assert_eq!(moments[0].split_ratio, Some(3.0));
        assert_eq!(moments[0].event_t_ms, Some(t_hour(2, 2.0)));

        // Sunday local event snaps back to Friday (last period <= event day).
        let weekend = split_event(t_hour(3, 12.0), 5.0, 1.0);
        let moments = detect_moments(ChartRange::Y1, &candles, &[weekend], offset);
        assert_eq!(moments.len(), 1);
        assert_eq!(moments[0].index, 1);
        assert_eq!(moments[0].t_ms, t_hour(1, 14.5));
    }

    #[test]
    fn weekly_period_gets_event_within_its_week() {
        // Weekly candles stamped Monday 00:00 UTC; event on Wednesday.
        let candles = vec![
            candle_day(0, 100.0, None),  // week 1
            candle_day(7, 101.0, None),  // week 2
            candle_day(14, 102.0, None), // week 3
        ];
        let event = split_event(t_day(9), 2.0, 1.0); // Wednesday of week 2
        let moments = detect_moments(ChartRange::Y5, &candles, &[event], 0);
        assert_eq!(moments.len(), 1);
        assert_eq!(moments[0].kind, MomentKind::Split);
        assert_eq!(moments[0].index, 1);
        assert_eq!(moments[0].event_t_ms, Some(t_day(9)));
        assert_eq!(moments[0].t_ms, t_day(7)); // anchored to the week's candle
    }

    #[test]
    fn same_period_keeps_strongest_candidate_once() {
        // Day 6 moves +20% and also carries a 2:1 split and a material dividend.
        let mut prices: Vec<f64> = (0..8).map(|d| 100.0 + 0.05 * d as f64).collect();
        for p in prices.iter_mut().skip(6) {
            *p *= 1.20;
        }
        let candles: Vec<Candle> = prices
            .iter()
            .enumerate()
            .map(|(d, p)| candle_day(d as i64, *p, None))
            .collect();
        let events = vec![
            dividend_event(t_day(6), 3.0), // ~2.3% yield
            split_event(t_day(6), 2.0, 1.0),
        ];
        let moments = detect_moments(ChartRange::M6, &candles, &events, 0);
        assert_eq!(moments.len(), 1);
        assert_eq!(moments[0].kind, MomentKind::Split);
        assert_eq!(moments[0].index, 6);
    }

    // ---- total cap / ordering ---------------------------------------------

    #[test]
    fn total_is_capped_at_five_with_priority_order() {
        // 21 daily candles. Four non-adjacent big price moves at days 3, 6, 9, 12.
        let mut returns = vec![0.1; 20];
        for (slot, pct) in [(2usize, 9.0), (5, 8.0), (8, 7.0), (11, 6.0)] {
            returns[slot] = pct;
        }
        let mut candles = candles_from_returns(&returns, 100.0, Some(1000.0));
        // Volume spikes separated from price days and each other.
        candles[14].volume = Some(5000.0);
        candles[19].volume = Some(5000.0);
        // Material dividends at days 15 and 17 (prices near 100 -> ~2%).
        let events = vec![dividend_event(t_day(15), 2.0), dividend_event(t_day(17), 2.0)];

        let moments = detect_moments(ChartRange::Y1, &candles, &events, 0);
        assert_eq!(moments.len(), MAX_MOMENTS);
        assert_eq!(
            kinds(&moments),
            vec![
                MomentKind::PriceMove,
                MomentKind::PriceMove,
                MomentKind::PriceMove,
                MomentKind::PriceMove,
                MomentKind::Dividend,
            ]
        );
        // Sorted by significance descending.
        for pair in moments.windows(2) {
            assert!(pair[0].significance >= pair[1].significance);
        }
        let dividend_indices: Vec<usize> = moments
            .iter()
            .filter(|m| m.kind == MomentKind::Dividend)
            .map(|m| m.index)
            .collect();
        assert_eq!(dividend_indices.len(), 1);
        assert!(dividend_indices[0] == 15 || dividend_indices[0] == 17);

        // Without material dividends, the best volume spike fills the fifth slot.
        let moments = detect_moments(ChartRange::Y1, &candles, &[], 0);
        assert_eq!(moments.len(), MAX_MOMENTS);
        assert_eq!(
            kinds(&moments),
            vec![
                MomentKind::PriceMove,
                MomentKind::PriceMove,
                MomentKind::PriceMove,
                MomentKind::PriceMove,
                MomentKind::VolumeSpike,
            ]
        );
        assert_eq!(moments[4].index, 14); // earlier of the two equal-ratio spikes
    }

    #[test]
    fn splits_survive_the_cap_and_tie_breaks_are_deterministic() {
        let candles: Vec<Candle> = (0..10)
            .map(|d| candle_day(d, 100.0, None))
            .collect();
        // Six splits -> capped at 5, strongest ratios first.
        let events: Vec<CorporateEvent> = (0..6)
            .map(|i| split_event(t_day(i), (i + 2) as f64, 1.0))
            .collect();
        let moments = detect_moments(ChartRange::All, &candles, &events, 0);
        assert_eq!(moments.len(), MAX_MOMENTS);
        assert!(moments.iter().all(|m| m.kind == MomentKind::Split));
        let ratios: Vec<f64> = moments.iter().map(|m| m.split_ratio.unwrap()).collect();
        assert_eq!(ratios, vec![7.0, 6.0, 5.0, 4.0, 3.0]);

        // Same deterministic result on repeated calls.
        assert_eq!(
            detect_moments(ChartRange::All, &candles, &events, 0),
            moments
        );
    }
}
