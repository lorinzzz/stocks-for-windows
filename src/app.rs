//! WP4 integration (orchestrator-owned): Rust <-> Slint bridge.
//!
//! Threading model:
//! - UI thread: Slint event loop + all callbacks. Slint types (RowData,
//!   VecModel, ...) are constructed ONLY here.
//! - Worker thread: blocking Yahoo calls. Results cross back via
//!   `invoke_from_event_loop` as plain Rust values (Send), converted to
//!   Slint types inside the closure.
//! - Refresh cadence: 60s while any symbol is in the regular session,
//!   300s otherwise; a 30s slint::Timer checks the deadline.

use crate::cli::LaunchArgs;
use crate::data::news;
use crate::data::search;
use crate::data::session::{self, ChangeMode};
use crate::data::types::{self, ChartRange, MarketSession, QuoteSnapshot};
use crate::data::yahoo::YahooClient;
use crate::sort::{SortKey, SortState, sort_symbols};
use crate::store::WatchlistStore;
use crate::{ListCheck, MainWindow, PointData, RowData, StatItem, TabData};
use slint::{
    ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel,
    invoke_from_event_loop,
};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const REGULAR_REFRESH_MS: u64 = 60_000;
const CLOSED_REFRESH_MS: u64 = 300_000;
const TIMER_TICK_MS: u64 = 30_000;

type Shared<T> = Arc<Mutex<T>>;

enum Request {
    Refresh(Vec<String>),
    Series(String, ChartRange),
    News(String),
}

/// One debounced search keystroke. `seq` identifies the newest query so
/// superseded work can be skipped before and after the network calls.
struct SearchRequest {
    query: String,
    seq: u64,
}

/// One headline prepared on the quote worker as plain (Send) data. Slint
/// values - above all `Image` - are built from this on the UI thread only.
#[derive(Clone)]
struct NewsPrepared {
    title: String,
    publisher: String,
    published: String,
    url: String,
    image_url: Option<String>,
    image_path: Option<PathBuf>,
    tile_index: usize,
    tile_initial: String,
}

/// Thumbnail download job handed to the dedicated thumbnail worker, so slow
/// image hosts never block quote refreshes on the main worker.
struct ThumbJob {
    symbol: String,
    items: Vec<NewsPrepared>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn range_at(index: i32) -> ChartRange {
    ChartRange::ALL
        .get(index.max(0) as usize % ChartRange::ALL.len())
        .copied()
        .unwrap_or(ChartRange::D1)
}

// ---------------------------------------------------------------------------
// Plain (Send) view models, built on the worker, rendered on the UI thread
// ---------------------------------------------------------------------------

struct RowPrepared {
    symbol: String,
    name: String,
    price: String,
    change: String,
    secondary: String,
    gain: bool,
    secondary_gain: bool,
    spark: Vec<f32>,
    spark_commands: String,
    exchange: String,
    currency: String,
    added: bool,
}

fn prepare_row(q: &QuoteSnapshot, mode: ChangeMode) -> RowPrepared {
    let display = session::row_display(q, mode);
    let prices: Vec<f64> = q.spark.iter().map(|c| c.price).collect();
    RowPrepared {
        symbol: q.symbol.clone(),
        name: q.name.clone(),
        price: session::format_price(q.regular_price),
        change: display.change,
        secondary: display.secondary,
        gain: display.gain,
        secondary_gain: q
            .extended_change_pct()
            .map(|v| v > 0.0)
            .unwrap_or(display.gain),
        spark: prices.iter().map(|p| *p as f32).collect(),
        spark_commands: path_commands(&prices, BASE_PADDING),
        exchange: q.exchange.clone(),
        currency: q.currency.clone(),
        added: false,
    }
}

fn placeholder_row(symbol: &str) -> RowPrepared {
    RowPrepared {
        symbol: symbol.to_string(),
        name: symbol.to_string(),
        price: String::new(),
        change: String::new(),
        secondary: String::new(),
        gain: false,
        secondary_gain: false,
        spark: Vec::new(),
        spark_commands: String::new(),
        exchange: String::new(),
        currency: String::new(),
        added: false,
    }
}

/// Rows in DISPLAY order: the current watchlist's saved order arranged by the
/// active display sort. `WatchlistStore` itself is never reordered here.
fn build_rows(
    store: &WatchlistStore,
    snapshots: &HashMap<String, QuoteSnapshot>,
    mode: ChangeMode,
    sort: SortState,
) -> Vec<RowPrepared> {
    sort_symbols(&store.current().symbols, sort, snapshots)
        .iter()
        .map(|sym| {
            snapshots
                .get(sym)
                .map(|q| prepare_row(q, mode))
                .unwrap_or_else(|| placeholder_row(sym))
        })
        .collect()
}

struct SeriesPrepared {
    commands: String,
    points: Vec<(i32, f32)>,
    hover_dates: Vec<String>,
    hover_prices: Vec<String>,
    axis_labels: Vec<String>,
    axis_x_labels: Vec<String>,
    volume_bars: Vec<f32>,
}

fn prepare_series(series: &types::Series, offset_sec: i32) -> SeriesPrepared {
    let prices: Vec<f64> = series.candles.iter().map(|c| c.price).collect();
    // Hover labels: legacy full readout plus the FW2-B two-line split
    // (bold date line / blue price line).
    let hover_dates: Vec<String> = series
        .candles
        .iter()
        .map(|c| session::format_hover(c.t_ms, series.range, offset_sec))
        .collect();
    let hover_prices: Vec<String> = series
        .candles
        .iter()
        .map(|c| session::format_price(c.price))
        .collect();
    // Volume band: normalized 0..1 bar heights; empty when no volume data.
    let raw_volumes: Vec<f64> = series.candles.iter().filter_map(|c| c.volume).collect();
    let volume_bars: Vec<f32> = if raw_volumes.is_empty() {
        Vec::new()
    } else {
        let vmax = raw_volumes.iter().cloned().fold(0.0f64, f64::max);
        series
            .candles
            .iter()
            .map(|c| {
                c.volume
                    .map(|v| if vmax > 0.0 { (v / vmax) as f32 } else { 0.0 })
                    .unwrap_or(0.0)
            })
            .collect()
    };
    SeriesPrepared {
        commands: path_commands(&prices, DETAIL_TOP_PADDING),
        points: series
            .candles
            .iter()
            .map(|c| {
                // t_ms overflows i32 — the UI never reads this field, it only
                // carries it; hover labels are precomputed strings instead.
                (c.t_ms as i32, c.price as f32)
            })
            .collect(),
        hover_dates,
        hover_prices,
        axis_labels: axis_labels(&prices),
        axis_x_labels: axis_x_labels(series, offset_sec),
        volume_bars,
    }
}

/// Up to 5 x-axis tick labels, left->right, evenly spaced over the candles.
fn axis_x_labels(series: &types::Series, offset_sec: i32) -> Vec<String> {
    let n = series.candles.len();
    if n == 0 {
        return Vec::new();
    }
    let year_only = matches!(
        series.range,
        ChartRange::Y5 | ChartRange::Y10 | ChartRange::All
    );
    (0..5)
        .map(|i| {
            let idx = if n == 1 {
                0
            } else {
                ((n - 1) as f64 * i as f64 / 4.0).round() as usize
            };
            let c = &series.candles[idx.min(n - 1)];
            let dt = chrono::TimeZone::timestamp_millis_opt(
                &chrono::FixedOffset::east_opt(offset_sec.clamp(-86_400, 86_400))
                    .unwrap_or_else(|| chrono::FixedOffset::east_opt(0).unwrap()),
                c.t_ms,
            )
            .single();
            match dt {
                Some(dt) if year_only => dt.format("%Y").to_string(),
                // 1D ticks are times of day; 1W ticks are weekday names
                // (Apple shows day labels for the week, not times).
                Some(dt) if matches!(series.range, ChartRange::D1) => {
                    dt.format("%-I:%M %p").to_string()
                }
                Some(dt) if matches!(series.range, ChartRange::W1) => {
                    dt.format("%a").to_string()
                }
                Some(dt) => dt.format("%b %-d").to_string(),
                None => String::new(),
            }
        })
        .collect()
}

/// Fractions of the observed high-low span. Sparklines stay symmetric.
const BASE_PADDING: f64 = 0.08;
const DETAIL_TOP_PADDING: f64 = 0.13;

/// Plot bounds with headroom. Both the path and the axis labels use this so
/// the drawn line and the labelled ticks stay registered. Flat series get a
/// small fallback pad (0.1% of the price level) so they still sit mid-chart.
fn padded_bounds(prices: &[f64], top_padding: f64) -> Option<(f64, f64)> {
    let min = prices.iter().cloned().fold(f64::INFINITY, f64::min);
    let max = prices.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    if !min.is_finite() || !max.is_finite() {
        return None;
    }
    let observed = max - min;
    if observed > 0.0 {
        return Some((min - observed * BASE_PADDING, max + observed * top_padding));
    }
    let pad = (max.abs() * 0.001).max(f64::EPSILON);
    Some((min - pad, max + pad))
}

/// SVG-ish path commands in a 100x100 box with INVERTED y (0 = top/max),
/// evenly spaced x. Empty prices -> "".
fn path_commands(prices: &[f64], top_padding: f64) -> String {
    let n = prices.len();
    if n == 0 {
        return String::new();
    }
    let Some((low, high)) = padded_bounds(prices, top_padding) else {
        return String::new();
    };
    let span = high - low;
    let mut out = String::new();
    for (i, p) in prices.iter().enumerate() {
        let x = if n == 1 { 0.0 } else { 100.0 * i as f64 / (n - 1) as f64 };
        let y = (100.0 * (high - p) / span).clamp(0.0, 100.0);
        if i == 0 {
            out.push_str(&format!("M {x:.2} {y:.2}"));
        } else {
            out.push_str(&format!(" L {x:.2} {y:.2}"));
        }
    }
    out
}

/// Five y-axis labels, bottom -> top (index 0 = lowest = min).
fn axis_labels(prices: &[f64]) -> Vec<String> {
    let Some((low, high)) = padded_bounds(prices, DETAIL_TOP_PADDING) else {
        return Vec::new();
    };
    let span = high - low;
    (0..5)
        .map(|i| session::format_price(low + span * i as f64 / 4.0))
        .collect()
}

// ---------------------------------------------------------------------------
// UI-thread helpers (Slint types constructed here only)
// ---------------------------------------------------------------------------

fn into_row_data(p: RowPrepared) -> RowData {
    RowData {
        symbol: p.symbol.into(),
        name: p.name.into(),
        price: p.price.into(),
        change: p.change.into(),
        secondary: p.secondary.into(),
        gain: p.gain,
        secondary_gain: p.secondary_gain,
        spark: ModelRc::new(VecModel::from(p.spark)),
        spark_commands: p.spark_commands.into(),
        exchange: p.exchange.into(),
        currency: p.currency.into(),
        added: p.added,
    }
}

fn set_rows(app: &MainWindow, prepared: Vec<RowPrepared>) {
    // Selection is tracked by SYMBOL: a display sort (or a re-quote) moves
    // rows around, so the highlight index is re-derived from the symbol here.
    let selected = app.get_selected_symbol().to_string();
    let selected_index = if selected.is_empty() {
        -1
    } else {
        prepared
            .iter()
            .position(|p| p.symbol == selected)
            .map(|i| i as i32)
            .unwrap_or(-1)
    };
    let model: ModelRc<RowData> =
        ModelRc::new(VecModel::from(prepared.into_iter().map(into_row_data).collect::<Vec<_>>()));
    app.set_rows(model);
    app.set_selected_index(selected_index);
}

fn set_search_results(app: &MainWindow, prepared: Vec<RowPrepared>) {
    let model: ModelRc<RowData> =
        ModelRc::new(VecModel::from(prepared.into_iter().map(into_row_data).collect::<Vec<_>>()));
    app.set_search_results(model);
}

/// Build search rows. `quotes` may be empty for the first paint so the list
/// appears as soon as the search returns, with prices filling in after.
fn search_rows(
    results: &[types::SearchResult],
    quotes: &HashMap<String, crate::data::quote::QuoteStats>,
    membership: &[bool],
) -> Vec<RowPrepared> {
    results
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let qs = quotes.get(&r.symbol);
            RowPrepared {
                symbol: r.symbol.clone(),
                name: r.name.clone(),
                price: qs
                    .and_then(|q| q.price)
                    .map(session::format_price)
                    .unwrap_or_default(),
                change: qs
                    .and_then(|q| q.change_abs)
                    .map(|v| session::format_change_abs(v, ""))
                    .unwrap_or_default(),
                gain: qs
                    .and_then(|q| q.change_abs)
                    .map(|v| v > 0.0)
                    .unwrap_or(false),
                secondary: String::new(),
                secondary_gain: false,
                spark: Vec::new(),
                spark_commands: String::new(),
                exchange: r.exchange.clone(),
                currency: qs.and_then(|q| q.currency.clone()).unwrap_or_default(),
                added: membership.get(i).copied().unwrap_or(false),
            }
        })
        .collect()
}

/// Convert one prepared headline to the Slint model type. Runs on the UI
/// thread: `Image` is not `Send`, so thumbnails are decoded here from the
/// paths the thumbnail worker cached.
fn into_news_item(item: &NewsPrepared) -> crate::NewsItem {
    let thumb = item
        .image_path
        .as_deref()
        .and_then(|path| slint::Image::load_from_path(path).ok())
        .unwrap_or_default();
    let size = thumb.size();
    let has_thumb = size.width > 0 && size.height > 0;
    crate::NewsItem {
        title: item.title.as_str().into(),
        publisher: item.publisher.as_str().into(),
        published: item.published.as_str().into(),
        url: item.url.as_str().into(),
        thumb,
        has_thumb,
        tile_index: item.tile_index as i32,
        tile_initial: item.tile_initial.as_str().into(),
    }
}

fn apply_news(app: &MainWindow, items: &[NewsPrepared]) {
    let model: Vec<crate::NewsItem> = items.iter().map(into_news_item).collect();
    app.set_detail_news(ModelRc::new(VecModel::from(model)));
}

/// True when the news model on screen is still the feed these items came
/// from (same headlines in the same order) - guards late thumbnail results
/// against a symbol switch and back.
fn news_feed_matches(app: &MainWindow, items: &[NewsPrepared]) -> bool {
    let current = app.get_detail_news();
    current.row_count() == items.len()
        && (0..items.len()).all(|i| {
            current
                .row_data(i)
                .map(|shown| shown.url.as_str() == items[i].url)
                .unwrap_or(false)
        })
}

fn update_detail_header(app: &MainWindow, q: &QuoteSnapshot) {
    let display = session::row_display(q, ChangeMode::default());
    app.set_detail_name(q.name.clone().into());
    let exch = if q.exchange.is_empty() {
        q.currency.clone()
    } else if q.currency.is_empty() {
        q.exchange.clone()
    } else {
        format!("{} · {}", q.exchange, q.currency)
    };
    app.set_detail_exchange(exch.into());
    app.set_detail_price(session::format_price(q.regular_price).into());
    app.set_detail_change(display.change.into());
    app.set_detail_gain(display.gain);
    app.set_detail_secondary(display.secondary.clone().into());
    app.set_detail_secondary_gain(
        q.extended_change_pct()
            .map(|v| v > 0.0)
            .unwrap_or(display.gain),
    );
}

fn apply_detail_series(app: &MainWindow, symbol: &str, range: ChartRange, s: &SeriesPrepared) {
    if app.get_selected_symbol().to_string() != symbol || range_at(app.get_selected_range()) != range
    {
        return; // selection moved on — discard stale result
    }
    app.set_detail_series_commands(s.commands.clone().into());
    let points: ModelRc<PointData> = ModelRc::new(VecModel::from(
        s.points
            .iter()
            .map(|(t, p)| PointData {
                t_ms: *t,
                price: *p,
            })
            .collect::<Vec<_>>(),
    ));
    app.set_detail_series(points);
    let hover_dates: ModelRc<SharedString> =
        ModelRc::new(VecModel::from(s.hover_dates.iter().map(Into::into).collect::<Vec<_>>()));
    app.set_detail_hover_dates(hover_dates);
    let hover_prices: ModelRc<SharedString> =
        ModelRc::new(VecModel::from(s.hover_prices.iter().map(Into::into).collect::<Vec<_>>()));
    app.set_detail_hover_prices(hover_prices);
    let volumes: ModelRc<f32> = ModelRc::new(VecModel::from(s.volume_bars.clone()));
    app.set_detail_volume_bars(volumes);
    let axis: ModelRc<SharedString> =
        ModelRc::new(VecModel::from(s.axis_labels.iter().map(Into::into).collect::<Vec<_>>()));
    app.set_detail_axis_labels(axis);
    let axis_x: ModelRc<SharedString> = ModelRc::new(VecModel::from(
        s.axis_x_labels.iter().map(Into::into).collect::<Vec<_>>(),
    ));
    app.set_detail_axis_x_labels(axis_x);
    // NOTE: detail-stats are per-SYMBOL quote data — they are applied by the
    // refresh closure / row selection (apply_cached_stats), NOT here; setting
    // them from series data would clobber real values with placeholders.
}

/// Stats grid labels, row-major (docs/reference-notes.md §4): the model is
/// 4 columns x 3 visual rows; items 0-3 = row 1, 4-7 = row 2, 8-11 = row 3.
const STATS_LABELS: [&str; 12] = [
    "Open", "Vol", "52W H", "Yield", "High", "P-E", "52W L", "Beta", "Low", "Mkt Cap", "Avg Vol",
    "EPS",
];

/// Apple compact volume/market-cap format: "5.288B", "1.149M", "335.0B".
fn fmt_compact(v: f64) -> String {
    let (div, suf) = if v >= 1e12 {
        (1e12_f64, "T")
    } else if v >= 1e9 {
        (1e9_f64, "B")
    } else if v >= 1e6 {
        (1e6_f64, "M")
    } else if v >= 1e3 {
        (1e3_f64, "K")
    } else {
        return session::format_price(v);
    };
    let u = v / div;
    if u >= 100.0 {
        format!("{u:.1}{suf}")
    } else {
        format!("{u:.3}{suf}")
    }
}

/// Build the 12-cell stats model; missing values render as the dash.
fn stats_model(stats: Option<&crate::data::quote::QuoteStats>) -> ModelRc<StatItem> {
    
    let dash = || session::DASH.to_string();
    let Some(s) = stats else {
        return ModelRc::new(VecModel::from(
            STATS_LABELS
                .iter()
                .map(|l| StatItem {
                    label: (*l).into(),
                    value: session::DASH.into(),
                })
                .collect::<Vec<_>>(),
        ));
    };
    let vals: [String; 12] = [
        s.open.map(session::format_price).unwrap_or_else(dash),
        s.volume.map(fmt_compact).unwrap_or_else(dash),
        s.fifty_two_week_high
            .map(session::format_price)
            .unwrap_or_else(dash),
        s.yield_pct
            .map(|v| format!("{}%", session::format_price(v)))
            .unwrap_or_else(dash),
        s.day_high.map(session::format_price).unwrap_or_else(dash),
        s.pe_ratio.map(session::format_price).unwrap_or_else(dash),
        s.fifty_two_week_low
            .map(session::format_price)
            .unwrap_or_else(dash),
        s.beta.map(session::format_price).unwrap_or_else(dash),
        s.day_low.map(session::format_price).unwrap_or_else(dash),
        s.market_cap.map(fmt_compact).unwrap_or_else(dash),
        s.avg_vol_3m.map(fmt_compact).unwrap_or_else(dash),
        s.eps.map(session::format_price).unwrap_or_else(dash),
    ];

    ModelRc::new(VecModel::from(
        STATS_LABELS
            .iter()
            .zip(vals.iter())
            .map(|(l, v)| StatItem {
                label: (*l).into(),
                value: v.as_str().into(),
            })
            .collect::<Vec<_>>(),
    ))
}

/// Apply the cached quote stats (or the dash placeholder) for a symbol.
fn apply_cached_stats(
    app: &MainWindow,
    symbol: &str,
    stats: &Shared<HashMap<String, crate::data::quote::QuoteStats>>,
) {
    let (model, earnings) = {
        let map = stats.lock().unwrap();
        let earnings = map
            .get(symbol)
            .and_then(|q| q.earnings_date.as_deref())
            .map(str::to_owned);
        (stats_model(map.get(symbol)), earnings)
    };
    app.set_detail_stats(model);
    let today = chrono::Utc::now().date_naive();
    let banner = crate::data::quote::upcoming_earnings_banner(earnings.as_deref(), today)
        .unwrap_or_default();
    app.set_detail_earnings(banner.into());
}

/// Rebuild sidebar rows from cached snapshots without a network refresh.
/// Module-level so every watchlist handler (including row removal and the
/// membership dialog) can apply store changes immediately instead of waiting
/// for the next refresh tick.
fn rebuild_rows(
    app: &MainWindow,
    store: &Shared<WatchlistStore>,
    snapshots: &Shared<HashMap<String, QuoteSnapshot>>,
    change_mode: &Shared<ChangeMode>,
    sort: &Shared<SortState>,
) {
    let st = store.lock().unwrap();
    let mode = *change_mode.lock().unwrap();
    let sort_state = *sort.lock().unwrap();
    let map = snapshots.lock().unwrap();
    let prepared = build_rows(&st, &map, mode, sort_state);
    app.set_watchlist_name(st.current().name.clone().into());
    drop(map);
    drop(st);
    set_rows(app, prepared);
}

// ---------------------------------------------------------------------------
// App entry
// ---------------------------------------------------------------------------

pub fn run(launch: LaunchArgs) -> Result<(), slint::PlatformError> {
    let app = MainWindow::new()?;

    let store: Shared<WatchlistStore> = Arc::new(Mutex::new(WatchlistStore::load()));
    let client = Arc::new(YahooClient::new());
    let snapshots: Shared<HashMap<String, QuoteSnapshot>> = Arc::new(Mutex::new(HashMap::new()));
    // Per-symbol quote stats (crumb endpoint) for the detail stats grid.
    let quote_stats: Shared<HashMap<String, crate::data::quote::QuoteStats>> =
        Arc::new(Mutex::new(HashMap::new()));
    // Global watchlist change display mode (FW2-D: cycles on badge click).
    let change_mode: Shared<ChangeMode> = Arc::new(Mutex::new(ChangeMode::default()));
    // Display sort for the current watchlist ("View > Sort Watchlist By").
    // In-memory only: sorting never touches the persisted manual order.
    let sort: Shared<SortState> = Arc::new(Mutex::new(SortState::default()));
    // WP7: per-tab selected symbols ("" = a fresh, symbol-less tab).
    let tabs: Shared<Vec<String>> = Arc::new(Mutex::new(vec![String::new()]));
    // Saved stories (our local equivalent of Apple's Save-to-News) and the
    // most recently opened headline, used by Ctrl+S.
    let saved_path = crate::data::saved::default_path();
    let saved: Shared<crate::data::saved::SavedStories> = Arc::new(Mutex::new(
        saved_path
            .as_deref()
            .map(crate::data::saved::SavedStories::load)
            .unwrap_or_else(|| crate::data::saved::SavedStories::load(Path::new(""))),
    ));
    let last_story: Shared<Option<crate::data::saved::SavedStory>> =
        Arc::new(Mutex::new(None));
    // (last refresh ms, current interval ms)
    let last_refresh: Shared<(i64, u64)> = Arc::new(Mutex::new((0, REGULAR_REFRESH_MS)));
    let (tx, rx) = mpsc::channel::<Request>();
    // Latest search generation: keystroke N is only worth fetching or
    // applying if no newer keystroke has arrived meanwhile.
    let search_seq = Arc::new(AtomicU64::new(0));
    // Search has its own channel and thread: a 30-symbol quote refresh must
    // never delay typing.
    let (search_tx, search_rx) = mpsc::channel::<SearchRequest>();
    let (thumb_tx, thumb_rx) = mpsc::channel::<ThumbJob>();

    // Dedicated thumbnail worker: downloads run off both the UI thread and
    // the quote worker (a slow image host must never delay quotes). Results
    // are applied back on the UI thread via invoke_from_event_loop.
    {
        let weak = app.as_weak();
        let cache_dir = news::default_thumb_cache_dir().unwrap_or_else(std::env::temp_dir);
        std::thread::spawn(move || {
            let client = search::default_client();
            let cache = news::ThumbCache::new(cache_dir);
            while let Ok(job) = thumb_rx.recv() {
                let mut items = job.items;
                for item in &mut items {
                    if let Some(url) = item.image_url.as_deref() {
                        item.image_path = news::fetch_thumb(&client, &cache, url);
                    }
                }
                let symbol = job.symbol;
                let weak = weak.clone();
                let _ = invoke_from_event_loop(move || {
                    let app = weak.unwrap();
                    if app.get_selected_symbol().to_string() == symbol
                        && news_feed_matches(&app, &items)
                    {
                        apply_news(&app, &items);
                    }
                });
            }
        });
    }

    // Seed the sidebar with placeholders in store order (row i == symbol i).
    // The display sort starts at Manual, so store order == display order
    // here. `--symbol` only changes what this window shows: the persisted
    // list selection in the store is left untouched.
    {
        let st = store.lock().unwrap();
        app.set_watchlist_name(st.current().name.clone().into());
        if let Some(sym) = st.current().symbols.first() {
            app.set_selected_symbol(sym.as_str().into());
        }
        let prepared: Vec<RowPrepared> = st
            .current()
            .symbols
            .iter()
            .map(|s| placeholder_row(s))
            .collect();
        set_rows(&app, prepared);
        let initial = launch
            .symbol
            .clone()
            .or_else(|| st.current().symbols.first().cloned());
        if let Some(sym) = initial {
            app.set_selected_symbol(sym.as_str().into());
            // Highlight the matching row; a symbol outside this watchlist
            // still opens in the detail pane, just without a row highlight.
            let index = st
                .current()
                .symbols
                .iter()
                .position(|s| s.eq_ignore_ascii_case(&sym));
            app.set_selected_index(index.map(|i| i as i32).unwrap_or(-1));
        }
    }

    // ---- UI callbacks ----------------------------------------------------

    // Sync the tab strip model to the shared state.
    let sync_tabs = |app: &MainWindow, tabs: &Shared<Vec<String>>, active: i32| {
        let model: ModelRc<TabData> = ModelRc::new(VecModel::from(
            tabs.lock()
                .unwrap()
                .iter()
                .map(|s| TabData {
                    symbol: s.as_str().into(),
                })
                .collect::<Vec<_>>(),
        ));
        app.set_tabs(model);
        app.set_active_tab(active);
    };

    // Update the ACTIVE tab's symbol (row/search selection follows the tab).
    // (Inlines sync_tabs' model rebuild — a small closure can't borrow it.)
    let update_active_tab = |app: &MainWindow, tabs: &Shared<Vec<String>>, symbol: &str| {
        let mut t = tabs.lock().unwrap();
        let active = (app.get_active_tab().max(0) as usize).min(t.len().saturating_sub(1));
        let changed = t.get(active).map(|s| s.as_str()) != Some(symbol);
        if changed {
            t[active] = symbol.to_string();
        }
        drop(t);
        if changed {
            let model: ModelRc<TabData> = ModelRc::new(VecModel::from(
                tabs.lock()
                    .unwrap()
                    .iter()
                    .map(|s| TabData {
                        symbol: s.as_str().into(),
                    })
                    .collect::<Vec<_>>(),
            ));
            app.set_tabs(model);
        }
    };

    // Seed the initial tab with the preselected symbol.
    {
        let initial = app.get_selected_symbol().to_string();
        tabs.lock().unwrap()[0] = initial.clone();
        let model: ModelRc<TabData> = ModelRc::new(VecModel::from(vec![TabData {
            symbol: initial.into(),
        }]));
        app.set_tabs(model);
        app.set_active_tab(0);
    }

    {
        let snapshots = snapshots.clone();
        let quote_stats = quote_stats.clone();
        let tabs = tabs.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_row_selected(move |i| {
            let app = weak.unwrap();
            // While searching, the index refers to the SEARCH results, not
            // the watchlist rows (FW2-A integration note): show that
            // symbol's detail without disturbing row selection.
            if app.get_search_open() {
                let results = app.get_search_results();
                if let Some(row) = results.row_data(i.max(0) as usize) {
                    let symbol = row.symbol.to_string();
                    app.set_selected_symbol(symbol.clone().into());
                    if let Some(q) = snapshots.lock().unwrap().get(&symbol) {
                        let q = q.clone();
                        update_detail_header(&app, &q);
                    }
                    apply_cached_stats(&app, &symbol, &quote_stats);
                    update_active_tab(&app, &tabs, &symbol);
                    let range = range_at(app.get_selected_range());
                    tx.send(Request::Series(symbol.clone(), range)).ok();
                    tx.send(Request::News(symbol)).ok();
                }
                return;
            }
            app.set_selected_index(i);
            // Rows can be display-sorted, so `i` indexes the ROWS model, not
            // the store order: resolve it to a symbol first.
            let symbol = app
                .get_rows()
                .row_data(i.max(0) as usize)
                .map(|row| row.symbol.to_string());
            let Some(symbol) = symbol else { return };
            app.set_selected_symbol(symbol.as_str().into());
            if let Some(q) = snapshots.lock().unwrap().get(&symbol) {
                let q = q.clone();
                update_detail_header(&app, &q);
            }
            apply_cached_stats(&app, &symbol, &quote_stats);
            update_active_tab(&app, &tabs, &symbol);
            let range = range_at(app.get_selected_range());
            tx.send(Request::Series(symbol, range)).ok();
        });
    }

    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_remove_requested(move |i| {
            let app = weak.unwrap();
            let idx = i.max(0) as usize;
            // The sidebar index is a DISPLAY index: resolve it to a symbol.
            let displayed = app.get_rows();
            let Some(sym) = displayed.row_data(idx).map(|row| row.symbol.to_string())
            else {
                return;
            };
            let symbols = {
                let mut st = store.lock().unwrap();
                let list = st.current_index();
                st.remove_symbol(list, &sym);
                let _ = st.save();
                st.current().symbols.clone()
            };
            // Keep a valid selection: the neighbor in the displayed order.
            let mut shown: Vec<String> = (0..displayed.row_count())
                .filter_map(|j| displayed.row_data(j).map(|row| row.symbol.to_string()))
                .collect();
            shown.retain(|s| s != &sym);
            match shown.get(idx.min(shown.len().saturating_sub(1))) {
                Some(next) => app.set_selected_symbol(next.as_str().into()),
                None => app.set_selected_symbol("".into()),
            }
            tx.send(Request::Refresh(symbols)).ok();
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
        });
    }

    // Drag-to-reorder of watchlist rows (ui/sidebar.slint). The UI sends the
    // dragged symbol plus the target DISPLAY index; both ends are resolved by
    // SYMBOL here because a quote refresh or display sort can shift indices.
    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let weak = app.as_weak();
        app.on_row_reordered(move |symbol, target_index| {
            let app = weak.unwrap();
            // Dragging only edits the manual order. The sidebar already
            // disables the gesture under a display sort; this guard covers a
            // sort being picked between press and release.
            if sort.lock().unwrap().key != SortKey::Manual {
                return;
            }
            let target_symbol = app
                .get_rows()
                .row_data(target_index.max(0) as usize)
                .map(|row| row.symbol.to_string());
            let Some(target_symbol) = target_symbol else { return };
            {
                let mut st = store.lock().unwrap();
                let list = st.current_index();
                if st.move_symbol_to(list, symbol.as_str(), &target_symbol) {
                    let _ = st.save();
                }
            }
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
        });
    }

    {
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_range_selected(move |i| {
            let app = weak.unwrap();
            let symbol = app.get_selected_symbol().to_string();
            if symbol.is_empty() {
                return;
            }
            tx.send(Request::Series(symbol, range_at(i))).ok();
        });
    }

    {
        let weak = app.as_weak();
        app.on_custom_range_dragged(move |start, end| {
            let app = weak.unwrap();
            let series = app.get_detail_series();
            let price_at = |i: i32| -> Option<f64> {
                (i >= 0).then(|| series.row_data(i as usize).map(|p| p.price as f64)).flatten()
            };
            let display = session::custom_range_display(price_at(start), price_at(end));
            let text = format!(
                "{}  →  {}   {}",
                display.start_price, display.end_price, display.change
            );
            app.set_detail_custom_range_text(text.into());
        });
    }

    {
        let weak = app.as_weak();
        app.on_share_clicked(move || {
            let app = weak.unwrap();
            let symbol = app.get_selected_symbol().to_string();
            if !symbol.is_empty() {
                copy_to_clipboard(&quote_url(&symbol));
            }
        });
    }

    {
        let copy = last_story.clone();
        app.on_news_opened(move |url, title, publisher| {
            let url = url.to_string();
            *copy.lock().unwrap() = Some(crate::data::saved::SavedStory {
                title: title.to_string(),
                url: url.clone(),
                publisher: publisher.to_string(),
                saved_at: now_ms(),
            });
            if url.starts_with("https://") || url.starts_with("http://") {
                // Windows URL handler; no shell, so no injection surface.
                let _ = Command::new("rundll32.exe")
                    .args(["url.dll,FileProtocolHandler", &url])
                    .spawn();
            }
        });
    }

    {
        let saved = saved.clone();
        let last_story = last_story.clone();
        app.on_save_story_requested(move || {
            let story = { last_story.lock().unwrap().clone() };
            if let Some(story) = story {
                let mut store = saved.lock().unwrap();
                store.toggle(story);
                if let Some(path) = &saved_path {
                    let _ = store.save(path);
                }
            }
        });
    }

    {
        app.on_new_window_requested(move || {
            if let Ok(exe) = std::env::current_exe() {
                let _ = Command::new(exe).spawn();
            }
        });
    }

    {
        let store = store.clone();
        let weak = app.as_weak();
        app.on_manage_requested(move || {
            let app = weak.unwrap();
            let names: Vec<SharedString> = {
                let st = store.lock().unwrap();
                st.lists().iter().skip(1).map(|l| l.name.clone().into()).collect()
            };
            let names: ModelRc<SharedString> = ModelRc::new(VecModel::from(names));
            app.set_manageable_list_names(names);
            app.set_managed_selected_index(0);
            app.set_managed_rename_target(String::new().into());
            app.set_manage_open(true);
        });
    }

    {
        let store = store.clone();
        app.on_favorite_requested(move || {
            let mut st = store.lock().unwrap();
            let idx = st.current_index();
            st.toggle_favorite(idx);
            let _ = st.save();
        });
    }

    {
        app.on_close_window_requested(move || {
            std::process::exit(0);
        });
    }

    {
        app.on_open_symbol_in_new_window(move |symbol| {
            // A separate process is enough: pass the clicked symbol as a
            // launch argument and let the new instance preselect it.
            if let Ok(exe) = std::env::current_exe() {
                let mut cmd = Command::new(exe);
                if let Some(sym) = crate::cli::normalize_symbol(&symbol.to_string()) {
                    cmd.arg("--symbol").arg(sym);
                }
                let _ = cmd.spawn();
            }
        });
    }

    {
        app.on_copy_link_requested(move |symbol| {
            copy_to_clipboard(&quote_url(&symbol));
        });
    }

    {
        let store = store.clone();
        let weak = app.as_weak();
        app.on_manage_symbol_requested(move |symbol| {
            let app = weak.unwrap();
            let sym = symbol.to_string();
            if sym.is_empty() {
                return;
            }
            app.set_add_symbol_target(sym.into());
            let checks: ModelRc<ListCheck> = ModelRc::new(VecModel::from({
                let st = store.lock().unwrap();
                st.lists()
                    .iter()
                    .enumerate()
                    .map(|(i, l)| ListCheck {
                        name: l.name.clone().into(),
                        checked: i == st.current_index(),
                    })
                    .collect::<Vec<_>>()
            }));
            app.set_add_symbol_checks(checks);
            app.set_add_symbol_open(true);
        });
    }

    {
        let search_tx = search_tx.clone();
        let search_seq = search_seq.clone();
        app.on_search_query_changed(move |q| {
            let seq = search_seq.fetch_add(1, Ordering::SeqCst) + 1;
            search_tx
                .send(SearchRequest {
                    query: q.to_string(),
                    seq,
                })
                .ok();
        });
    }

    {
        let store = store.clone();
        let tx = tx.clone();
        app.on_search_add_requested(move |symbol| {
            let sym = symbol.to_string();
            if sym.is_empty() {
                return;
            }
            let symbols = {
                let mut st = store.lock().unwrap();
                let idx = st.current_index();
                st.add_symbol(idx, &sym);
                let _ = st.save();
                st.current().symbols.clone()
            };
            tx.send(Request::Refresh(symbols)).ok();
        });
    }

    {
        let store = store.clone();
        let weak = app.as_weak();
        app.on_add_symbol_requested(move |symbol| {
            let app = weak.unwrap();
            let sym = symbol.trim().to_string();
            if sym.is_empty() {
                return;
            }
            app.set_add_symbol_target(sym.into());
            // Full list space (index 0 = My Symbols), matching membership-toggled.
            let checks: ModelRc<ListCheck> = ModelRc::new(VecModel::from({
                let st = store.lock().unwrap();
                st.lists()
                    .iter()
                    .enumerate()
                    .map(|(i, l)| ListCheck {
                        name: l.name.clone().into(),
                        checked: i == st.current_index(),
                    })
                    .collect::<Vec<_>>()
            }));
            app.set_add_symbol_checks(checks);
            app.set_add_symbol_open(true);
        });
    }

    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_remove_symbol_requested(move |symbol| {
            let app = weak.unwrap();
            let symbols = {
                let mut st = store.lock().unwrap();
                let list = st.current_index();
                st.remove_symbol(list, &symbol);
                let _ = st.save();
                st.current().symbols.clone()
            };
            tx.send(Request::Refresh(symbols)).ok();
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
        });
    }

    {
        let store = store.clone();
        let tx = tx.clone();
        app.on_refresh(move || {
            let symbols = store_ref_symbols(&store);
            tx.send(Request::Refresh(symbols)).ok();
        });
    }

    // Show the detail pane for a symbol (or the empty state) and refresh
    // the sidebar's selection highlight when the symbol is in the list.
    let show_symbol = |app: &MainWindow,
                       snapshots: &Shared<HashMap<String, QuoteSnapshot>>,
                       quote_stats: &Shared<HashMap<String, crate::data::quote::QuoteStats>>,
                       tx: &Sender<Request>,
                       symbol: &str| {
        app.set_selected_symbol(symbol.into());
        if let Some(q) = snapshots.lock().unwrap().get(symbol) {
            let q = q.clone();
            update_detail_header(&app, &q);
        }
        apply_cached_stats(app, symbol, quote_stats);
        // Sidebar highlight follows the tab's symbol in the DISPLAYED rows
        // (the sort may have moved it).
        let rows = app.get_rows();
        let idx = (0..rows.row_count())
            .find(|i| rows.row_data(*i).map(|r| r.symbol == symbol).unwrap_or(false));
        app.set_selected_index(idx.map(|i| i as i32).unwrap_or(-1));
        if !symbol.is_empty() {
            let range = range_at(app.get_selected_range());
            tx.send(Request::Series(symbol.to_string(), range)).ok();
            tx.send(Request::News(symbol.to_string())).ok();
        } else {
            app.set_detail_news(ModelRc::new(VecModel::from(Vec::<crate::NewsItem>::new())));
        }
    };

    {
        let tabs = tabs.clone();
        let snapshots = snapshots.clone();
        let quote_stats = quote_stats.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_open_symbol_in_new_tab(move |symbol| {
            let app = weak.unwrap();
            let symbol = symbol.to_string();
            let mut t = tabs.lock().unwrap();
            t.push(symbol.clone());
            let active = (t.len() - 1) as i32;
            drop(t);
            app.set_active_tab(active);
            show_symbol(&app, &snapshots, &quote_stats, &tx, &symbol);
            sync_tabs(&app, &tabs, active);
        });
    }

    // ---- WP7 tab handlers ---------------------------------------------------

    {
        let tabs = tabs.clone();
        let snapshots = snapshots.clone();
        let quote_stats = quote_stats.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_tab_selected(move |i| {
            let app = weak.unwrap();
            let mut t = tabs.lock().unwrap();
            let idx = (i.max(0) as usize).min(t.len().saturating_sub(1));
            let symbol = t.get(idx).cloned().unwrap_or_default();
            drop(t);
            show_symbol(&app, &snapshots, &quote_stats, &tx, &symbol);
        });
    }

    {
        let tabs = tabs.clone();
        let snapshots = snapshots.clone();
        let quote_stats = quote_stats.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_new_tab_opened(move || {
            let app = weak.unwrap();
            let mut t = tabs.lock().unwrap();
            t.push(String::new());
            let active = (t.len() - 1) as i32;
            drop(t);
            show_symbol(&app, &snapshots, &quote_stats, &tx, "");
            sync_tabs(&app, &tabs, active);
        });
    }

    {
        let tabs = tabs.clone();
        let snapshots = snapshots.clone();
        let quote_stats = quote_stats.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_tab_closed(move |i| {
            let app = weak.unwrap();
            let mut t = tabs.lock().unwrap();
            if t.len() <= 1 {
                // Never close the last tab: it becomes an empty one.
                t[0] = String::new();
                let active = 0;
                drop(t);
                show_symbol(&app, &snapshots, &quote_stats, &tx, "");
                sync_tabs(&app, &tabs, active);
                return;
            }
            let idx = (i.max(0) as usize).min(t.len() - 1);
            t.remove(idx);
            let active = (idx.min(t.len() - 1)) as i32;
            let symbol = t.get(active as usize).cloned().unwrap_or_default();
            drop(t);
            show_symbol(&app, &snapshots, &quote_stats, &tx, &symbol);
            sync_tabs(&app, &tabs, active);
        });
    }

    // ---- FW2 menu / dialog handlers (watchlist management) -----------------

    // Populate the checks model: every list with the active one checked.
    let list_checks = |store: &Shared<WatchlistStore>| -> Vec<ListCheck> {
        let st = store.lock().unwrap();
        st.lists()
            .iter()
            .enumerate()
            .map(|(i, l)| ListCheck {
                name: l.name.clone().into(),
                checked: i == st.current_index(),
            })
            .collect()
    };

    // User-list names excluding "My Symbols" (Manage dialog space).
    let manageable_names = |store: &Shared<WatchlistStore>| -> Vec<String> {
        let st = store.lock().unwrap();
        st.lists().iter().skip(1).map(|l| l.name.clone()).collect()
    };

    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let weak = app.as_weak();
        app.on_change_mode_clicked(move || {
            let app = weak.unwrap();
            {
                let mut mode = change_mode.lock().unwrap();
                *mode = mode.next();
            }
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
        });
    }

    // ---- Display sorting (View > Sort Watchlist By) ------------------------
    // Entry point: the watchlist-name menu (ui/sidebar.slint header ->
    // ui/menus.slint WatchlistMenu -> these callbacks). Sorting is display
    // only; the store's manual order is never written here.

    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let weak = app.as_weak();
        app.on_sort_key_selected(move |i| {
            let app = weak.unwrap();
            let (key, ascending) = {
                let mut state = sort.lock().unwrap();
                let key = SortKey::from_index(i.max(0) as usize);
                if key != state.key {
                    state.key = key;
                    // Fresh key: start in its natural direction.
                    state.ascending = key.default_ascending();
                }
                (state.key, state.ascending)
            };
            app.set_sort_key(key.index() as i32);
            app.set_sort_ascending(ascending);
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
        });
    }

    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let weak = app.as_weak();
        app.on_sort_direction_selected(move |ascending| {
            let app = weak.unwrap();
            sort.lock().unwrap().ascending = ascending;
            app.set_sort_ascending(ascending);
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
        });
    }

    {
        let store = store.clone();
        let weak = app.as_weak();
        app.on_watchlist_menu_clicked(move || {
            let app = weak.unwrap();
            let checks: ModelRc<ListCheck> = ModelRc::new(VecModel::from(list_checks(&store)));
            app.set_watchlist_checks(checks);
            // Pre-populate the Manage dialog's list so "Manage Watchlists"
            // opens with fresh names (FW2-E integration note).
            let names: ModelRc<SharedString> = ModelRc::new(VecModel::from(
                manageable_names(&store).iter().map(Into::into).collect::<Vec<_>>(),
            ));
            app.set_manageable_list_names(names);
            app.set_managed_selected_index(0);
            app.set_managed_rename_target(String::new().into());
            app.set_watchlist_menu_open(true);
        });
    }

    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_select_list(move |i| {
            let app = weak.unwrap();
            let symbols = {
                let mut st = store.lock().unwrap();
                st.set_current(i.max(0) as usize);
                let _ = st.save();
                st.current().symbols.clone()
            };
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
            tx.send(Request::Refresh(symbols)).ok();
        });
    }

    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_new_list_submitted(move |name| {
            let app = weak.unwrap();
            let (created, symbols) = {
                let mut st = store.lock().unwrap();
                let created = st.new_list(&name);
                if created {
                    // Switch to the newly created (last user) list only when
                    // creation actually succeeded (empty/duplicate names fail).
                    let new_idx = st.lists().len().saturating_sub(1);
                    st.set_current(new_idx);
                    let _ = st.save();
                }
                (created, st.current().symbols.clone())
            };
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
            if created {
                tx.send(Request::Refresh(symbols)).ok();
            }
        });
    }

    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let weak = app.as_weak();
        app.on_list_renamed(move |i, name| {
            let app = weak.unwrap();
            // `i` is in Manage-dialog space (user lists) -> store index + 1.
            let store_idx = i.max(0) as usize + 1;
            {
                let mut st = store.lock().unwrap();
                st.rename_list(store_idx, &name);
                let _ = st.save();
            }
            let names: ModelRc<SharedString> = ModelRc::new(VecModel::from(
                manageable_names(&store).iter().map(Into::into).collect::<Vec<_>>(),
            ));
            app.set_manageable_list_names(names);
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
        });
    }

    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_list_deleted(move |i| {
            let app = weak.unwrap();
            let store_idx = i.max(0) as usize + 1;
            let symbols = {
                let mut st = store.lock().unwrap();
                st.remove_list(store_idx);
                let _ = st.save();
                st.current().symbols.clone()
            };
            let names: ModelRc<SharedString> = ModelRc::new(VecModel::from(
                manageable_names(&store).iter().map(Into::into).collect::<Vec<_>>(),
            ));
            app.set_manageable_list_names(names);
            app.set_managed_selected_index(0);
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
            tx.send(Request::Refresh(symbols)).ok();
        });
    }

    {
        let store = store.clone();
        let weak = app.as_weak();
        app.on_list_moved(move |from, to| {
            let app = weak.unwrap();
            let from_idx = from.max(0) as usize + 1;
            let to_idx = to.max(0) as usize + 1;
            {
                let mut st = store.lock().unwrap();
                st.move_list(from_idx, to_idx);
                let _ = st.save();
            }
            let names: ModelRc<SharedString> = ModelRc::new(VecModel::from(
                manageable_names(&store).iter().map(Into::into).collect::<Vec<_>>(),
            ));
            app.set_manageable_list_names(names);
        });
    }

    // Membership dialog works in FULL list space (index 0 = My Symbols).
    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_membership_toggled(move |list_idx, symbol, on| {
            let app = weak.unwrap();
            let symbols = {
                let mut st = store.lock().unwrap();
                if on {
                    st.add_symbol(list_idx.max(0) as usize, &symbol);
                } else {
                    st.remove_symbol(list_idx.max(0) as usize, &symbol);
                }
                let _ = st.save();
                st.current().symbols.clone()
            };
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
            tx.send(Request::Refresh(symbols)).ok();
        });
    }

    // on_search_close: nothing to do (main.slint clears search-open itself).

    // ---- Worker thread ----------------------------------------------------

    let weak = app.as_weak();
    let snapshots_w = snapshots.clone();
    let last_refresh_w = last_refresh.clone();
    let store_w = store.clone();
    let mode_w = change_mode.clone();
    let sort_w = sort.clone();
    let quote_stats_w = quote_stats.clone();
    let tx_w = tx.clone();
    let thumb_tx_w = thumb_tx.clone();
    std::thread::spawn(move || {
        let search_client = search::default_client();
        while let Ok(req) = rx.recv() {
            match req {
                Request::Refresh(symbols) => {
                    let fetched = client.fetch_snapshots(&symbols);
                    let (mut snaps, _failed) = fetched.unwrap_or_default();
                    let any_regular = snaps
                        .iter()
                        .any(|s| s.session == MarketSession::Regular);
                    let interval = if any_regular {
                        REGULAR_REFRESH_MS
                    } else {
                        CLOSED_REFRESH_MS
                    };
                    *last_refresh_w.lock().unwrap() = (now_ms(), interval);

                    let weak = weak.clone();
                    let snapshots_c = snapshots_w.clone();
                    let store_c = store_w.clone();
                    let mode_c = mode_w.clone();
                    let sort_c = sort_w.clone();
                    let quote_stats_c = quote_stats_w.clone();
                    let tx_c = tx_w.clone();
                    let any_pre = snaps.iter().any(|s| s.session == MarketSession::PreMarket);
                    let any_post = snaps.iter().any(|s| s.session == MarketSession::PostMarket);
                    let market_status = if any_regular {
                        "Market Open"
                    } else if any_pre {
                        "Pre-Market"
                    } else if any_post {
                        "Post-Market"
                    } else {
                        "Market Closed"
                    };
                    // One batched crumb-auth quote call per refresh feeds the
                    // stats grid (FW2-F). Failures are non-fatal.
                    if let Ok(stats) =
                        crate::data::quote::fetch_quote_stats(&search_client, &symbols)
                    {
                        let mut map = quote_stats_w.lock().unwrap();
                        for s in stats {
                            map.insert(s.symbol.clone(), s);
                        }
                    }
                    {
                        let stats = quote_stats_w.lock().unwrap();
                        for snap in &mut snaps {
                            snap.market_cap = stats.get(&snap.symbol).and_then(|q| q.market_cap);
                        }
                    }
                    let _ = invoke_from_event_loop(move || {
                        let app = weak.unwrap();
                        app.set_market_status(market_status.into());
                        {
                            let mut map = snapshots_c.lock().unwrap();
                            for s in &snaps {
                                map.insert(s.symbol.clone(), s.clone());
                            }
                        }
                        // Rows follow the DISPLAY order (manual order plus the
                        // active sort); selection is re-derived by symbol.
                        let st = store_c.lock().unwrap();
                        let map = snapshots_c.lock().unwrap();
                        let mode = *mode_c.lock().unwrap();
                        let sort_state = *sort_c.lock().unwrap();
                        let prepared = build_rows(&st, &map, mode, sort_state);
                        drop(map);
                        drop(st);
                        set_rows(&app, prepared);
                        let selected = app.get_selected_symbol().to_string();
                        if !selected.is_empty() {
                            let map = snapshots_c.lock().unwrap();
                            if let Some(q) = map.get(&selected) {
                                let q = q.clone();
                                drop(map);
                                update_detail_header(&app, &q);
                            } else {
                                drop(map);
                            }
                            apply_cached_stats(&app, &selected, &quote_stats_c);
                            let range = range_at(app.get_selected_range());
                            // Keep the intraday chart live with the quotes.
                            tx_c.send(Request::Series(selected, range)).ok();
                        }
                    });
                }
                Request::Series(symbol, range) => {
                    if let Ok(series) = client.fetch_series(&symbol, range) {
                        let offset = snapshots_w
                            .lock()
                            .unwrap()
                            .get(&symbol)
                            .map(|q| q.gmtoffset_sec)
                            .unwrap_or(0);
                        let prepared = prepare_series(&series, offset);
                        let weak = weak.clone();
                        let _ = invoke_from_event_loop(move || {
                            let app = weak.unwrap();
                            apply_detail_series(&app, &symbol, range, &prepared);
                        });
                    }
                }
                Request::News(symbol) => {
                    let items = news::fetch_news(&search_client, &symbol);
                    let prepared: Vec<NewsPrepared> = items
                        .into_iter()
                        .map(|n| NewsPrepared {
                            tile_index: news::tile_index(&n.publisher),
                            tile_initial: news::tile_initial(&n.publisher),
                            title: n.title,
                            publisher: n.publisher,
                            published: n.published,
                            url: n.url,
                            image_url: n.image,
                            image_path: None,
                        })
                        .collect();

                    // Text first (never waits on thumbnails)...
                    let needs_thumbs = prepared.iter().any(|item| item.image_url.is_some());
                    let weak = weak.clone();
                    let ui_items = prepared.clone();
                    let ui_symbol = symbol.clone();
                    let _ = invoke_from_event_loop(move || {
                        let app = weak.unwrap();
                        // Ignore a late response for a symbol no longer shown.
                        if app.get_selected_symbol().to_string() == ui_symbol {
                            apply_news(&app, &ui_items);
                        }
                    });

                    // ...then let the thumbnail worker fill in images.
                    if needs_thumbs {
                        thumb_tx_w.send(ThumbJob { symbol, items: prepared }).ok();
                    }
                }
            }
        }
    });

    // ---- Search worker -----------------------------------------------------
    //
    // Separate from the quote worker so a 30-symbol refresh can never delay
    // typing. Each keystroke is debounced to the settled query, cached by
    // query, and painted in two phases: the symbol list as soon as search
    // returns, then prices when the batch quote lands.
    {
        let weak = app.as_weak();
        let store_s = store.clone();
        let search_seq_s = search_seq.clone();
        std::thread::spawn(move || {
            let client = search::default_client();
            let mut cache: HashMap<String, Vec<types::SearchResult>> = HashMap::new();
            while let Ok(mut req) = search_rx.recv() {
                // Debounce the typing burst: keep only the newest query.
                loop {
                    match search_rx.recv_timeout(Duration::from_millis(160)) {
                        Ok(next) => req = next,
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
                let SearchRequest { query, seq } = req;
                if search_seq_s.load(Ordering::SeqCst) != seq {
                    continue;
                }
                let key = query.trim().to_lowercase();
                let results = if key.is_empty() {
                    Vec::new()
                } else if let Some(hit) = cache.get(&key) {
                    // Backspacing to a recent query is instant.
                    hit.clone()
                } else {
                    let fetched = search::search_symbols(&client, &query).unwrap_or_default();
                    if cache.len() >= 32 {
                        cache.clear();
                    }
                    cache.insert(key, fetched.clone());
                    fetched
                };
                if search_seq_s.load(Ordering::SeqCst) != seq {
                    continue;
                }
                let membership: Vec<bool> = {
                    let st = store_s.lock().unwrap();
                    results
                        .iter()
                        .map(|r| {
                            st.current()
                                .symbols
                                .iter()
                                .any(|s| s.eq_ignore_ascii_case(&r.symbol))
                        })
                        .collect()
                };

                // First paint: no waiting on the quote batch.
                let base = search_rows(&results, &HashMap::new(), &membership);
                let weak_c = weak.clone();
                let seq_c = search_seq_s.clone();
                let _ = invoke_from_event_loop(move || {
                    if seq_c.load(Ordering::SeqCst) == seq {
                        set_search_results(&weak_c.unwrap(), base);
                    }
                });
                if results.is_empty() {
                    continue;
                }

                // Second paint: price / change / currency.
                let syms: Vec<String> = results.iter().map(|r| r.symbol.clone()).collect();
                let quotes: HashMap<String, crate::data::quote::QuoteStats> =
                    crate::data::quote::fetch_quote_stats(&client, &syms)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|s| (s.symbol.clone(), s))
                        .collect();
                if search_seq_s.load(Ordering::SeqCst) != seq {
                    continue;
                }
                let filled = search_rows(&results, &quotes, &membership);
                let weak_c = weak.clone();
                let seq_c = search_seq_s.clone();
                let _ = invoke_from_event_loop(move || {
                    if seq_c.load(Ordering::SeqCst) == seq {
                        set_search_results(&weak_c.unwrap(), filled);
                    }
                });
            }
        });
    }

    // ---- Refresh timer -----------------------------------------------------

    let timer = Timer::default();
    {
        let store = store.clone();
        let last_refresh = last_refresh.clone();
        let tx = tx.clone();
        timer.start(
            TimerMode::Repeated,
            Duration::from_millis(TIMER_TICK_MS),
            move || {
                let (last, interval) = *last_refresh.lock().unwrap();
                let now = now_ms();
                if now - last >= interval as i64 {
                    *last_refresh.lock().unwrap() = (now, interval);
                    let symbols = store_ref_symbols(&store);
                    tx.send(Request::Refresh(symbols)).ok();
                }
            },
        );
    }

    // Initial load + initial series for the preselected symbol. A `--symbol`
    // outside the current watchlist is quoted too, without being persisted.
    {
        let mut symbols = store_ref_symbols(&store);
        if let Some(sym) = &launch.symbol {
            if !symbols.iter().any(|s| s.eq_ignore_ascii_case(sym)) {
                symbols.push(sym.clone());
            }
        }
        tx.send(Request::Refresh(symbols)).ok();
        let selected = app.get_selected_symbol().to_string();
        if !selected.is_empty() {
            tx.send(Request::Series(selected.clone(), ChartRange::D1)).ok();
            tx.send(Request::News(selected)).ok();
        }
    }

    app.run()?;
    drop(timer);
    Ok(())
}

fn copy_to_clipboard(text: &str) {
    if let Ok(mut child) = Command::new("clip.exe").stdin(Stdio::piped()).spawn() {
        if let Some(stdin) = child.stdin.as_mut() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
}

fn quote_url(symbol: &str) -> String {
    format!("https://finance.yahoo.com/quote/{symbol}")
}

fn store_ref_symbols(store: &Shared<WatchlistStore>) -> Vec<String> {
    store.lock().unwrap().current().symbols.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn y_axis_has_headroom_above_and_below() {
        let prices = [100.0, 110.0, 120.0];
        let (low, high) = padded_bounds(&prices, DETAIL_TOP_PADDING).unwrap();
        assert!(low < 100.0 && high > 120.0);
        assert!((low - 98.4).abs() < 0.2, "low={low}");
        assert!((high - 122.6).abs() < 1e-8, "high={high}");

        // The highest/lowest candle no longer lands on a plot edge.
        let path = path_commands(&prices, DETAIL_TOP_PADDING);
        let nums: Vec<f64> = path
            .split_whitespace()
            .filter_map(|token| token.parse::<f64>().ok())
            .collect();
        // Tokens are: M x y, then L x y ... -> y is every second number.
        let ys: Vec<f64> = nums.iter().skip(1).step_by(2).copied().collect();
        assert!(ys.iter().all(|y| *y > 0.0 && *y < 100.0), "{path}");

        // Axis labels span the padded range, not the raw min/max.
        let labels = axis_labels(&prices);
        assert_eq!(labels.len(), 5);
        assert_eq!(labels[4], session::format_price(high));
    }

    #[test]
    fn flat_and_empty_series_are_handled() {
        assert_eq!(padded_bounds(&[], DETAIL_TOP_PADDING), None);
        assert_eq!(path_commands(&[], DETAIL_TOP_PADDING), "");
        assert!(axis_labels(&[]).is_empty());

        let (low, high) = padded_bounds(&[50.0, 50.0], DETAIL_TOP_PADDING).unwrap();
        assert!(low < 50.0 && high > 50.0);
        assert!(path_commands(&[50.0], DETAIL_TOP_PADDING).contains("50.00"));
    }
}
