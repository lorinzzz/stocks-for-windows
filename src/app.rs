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

use crate::data::search;
use crate::data::session::{self, ChangeMode};
use crate::data::types::{self, ChartRange, MarketSession, QuoteSnapshot};
use crate::data::yahoo::YahooClient;
use crate::store::WatchlistStore;
use crate::{MainWindow, PointData, RowData};
use slint::{
    ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel, invoke_from_event_loop,
};
use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const REGULAR_REFRESH_MS: u64 = 60_000;
const CLOSED_REFRESH_MS: u64 = 300_000;
const TIMER_TICK_MS: u64 = 30_000;

type Shared<T> = Arc<Mutex<T>>;

enum Request {
    Refresh(Vec<String>),
    Series(String, ChartRange),
    Search(String),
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
}

fn prepare_row(q: &QuoteSnapshot) -> RowPrepared {
    let display = session::row_display(q, ChangeMode::PercentageChange);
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
        spark_commands: path_commands(&prices, 100.0, 100.0),
        exchange: q.exchange.clone(),
        currency: q.currency.clone(),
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
    }
}

struct SeriesPrepared {
    commands: String,
    points: Vec<(i32, f32)>,
    hover_labels: Vec<String>,
    axis_labels: Vec<String>,
    axis_x_labels: Vec<String>,
}

fn prepare_series(series: &types::Series, offset_sec: i32) -> SeriesPrepared {
    let prices: Vec<f64> = series.candles.iter().map(|c| c.price).collect();
    // Hover labels: compact readouts, e.g. "Mon, 4:00 PM  231.45".
    let hover_labels = series
        .candles
        .iter()
        .map(|c| {
            format!(
                "{}  {}",
                session::format_hover(c.t_ms, series.range, offset_sec),
                session::format_price(c.price)
            )
        })
        .collect();
    SeriesPrepared {
        commands: path_commands(&prices, 100.0, 100.0),
        points: series
            .candles
            .iter()
            .map(|c| {
                // t_ms overflows i32 — the UI never reads this field, it only
                // carries it; hover labels are precomputed strings instead.
                (c.t_ms as i32, c.price as f32)
            })
            .collect(),
        hover_labels,
        axis_labels: axis_labels(&prices),
        axis_x_labels: axis_x_labels(series, offset_sec),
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

/// SVG-ish path commands in a 100x100 box with INVERTED y (0 = top/max),
/// evenly spaced x. Empty prices -> "".
fn path_commands(prices: &[f64], _w: f64, _h: f64) -> String {
    let n = prices.len();
    if n == 0 {
        return String::new();
    }
    let min = prices.iter().cloned().fold(f64::INFINITY, f64::min);
    let max = prices.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let span = if (max - min).abs() < f64::EPSILON {
        0.0
    } else {
        max - min
    };
    let mut out = String::new();
    for (i, p) in prices.iter().enumerate() {
        let x = if n == 1 { 0.0 } else { 100.0 * i as f64 / (n - 1) as f64 };
        let y = if span == 0.0 { 50.0 } else { 100.0 * (max - p) / span };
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
    if prices.is_empty() {
        return Vec::new();
    }
    let min = prices.iter().cloned().fold(f64::INFINITY, f64::min);
    let max = prices.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let span = max - min;
    (0..5)
        .map(|i| session::format_price(min + span * i as f64 / 4.0))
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
    }
}

fn set_rows(app: &MainWindow, prepared: Vec<RowPrepared>) {
    let model: ModelRc<RowData> =
        ModelRc::new(VecModel::from(prepared.into_iter().map(into_row_data).collect::<Vec<_>>()));
    app.set_rows(model);
}

fn set_search_results(app: &MainWindow, prepared: Vec<RowPrepared>) {
    let model: ModelRc<RowData> =
        ModelRc::new(VecModel::from(prepared.into_iter().map(into_row_data).collect::<Vec<_>>()));
    app.set_search_results(model);
}

fn update_detail_header(app: &MainWindow, q: &QuoteSnapshot) {
    let display = session::row_display(q, ChangeMode::PercentageChange);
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
    let hover: ModelRc<SharedString> =
        ModelRc::new(VecModel::from(s.hover_labels.iter().map(Into::into).collect::<Vec<_>>()));
    app.set_detail_hover_labels(hover);
    let axis: ModelRc<SharedString> =
        ModelRc::new(VecModel::from(s.axis_labels.iter().map(Into::into).collect::<Vec<_>>()));
    app.set_detail_axis_labels(axis);
    let axis_x: ModelRc<SharedString> = ModelRc::new(VecModel::from(
        s.axis_x_labels.iter().map(Into::into).collect::<Vec<_>>(),
    ));
    app.set_detail_axis_x_labels(axis_x);
}

// ---------------------------------------------------------------------------
// App entry
// ---------------------------------------------------------------------------

pub fn run() -> Result<(), slint::PlatformError> {
    let app = MainWindow::new()?;

    let store: Shared<WatchlistStore> = Arc::new(Mutex::new(WatchlistStore::load()));
    let client = Arc::new(YahooClient::new());
    let snapshots: Shared<HashMap<String, QuoteSnapshot>> = Arc::new(Mutex::new(HashMap::new()));
    // (last refresh ms, current interval ms)
    let last_refresh: Shared<(i64, u64)> = Arc::new(Mutex::new((0, REGULAR_REFRESH_MS)));
    let (tx, rx) = mpsc::channel::<Request>();

    // Seed the sidebar with placeholders in store order (row i == symbol i).
    {
        let st = store.lock().unwrap();
        app.set_watchlist_name(st.current().name.clone().into());
        let prepared: Vec<RowPrepared> = st
            .current()
            .symbols
            .iter()
            .map(|s| placeholder_row(s))
            .collect();
        set_rows(&app, prepared);
        if let Some(sym) = st.current().symbols.first() {
            app.set_selected_symbol(sym.as_str().into());
        }
    }

    // ---- UI callbacks ----------------------------------------------------

    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_row_selected(move |i| {
            let app = weak.unwrap();
            app.set_selected_index(i);
            let symbol = {
                let st = store.lock().unwrap();
                st.current()
                    .symbols
                    .get(i.max(0) as usize)
                    .cloned()
            };
            let Some(symbol) = symbol else { return };
            app.set_selected_symbol(symbol.as_str().into());
            if let Some(q) = snapshots.lock().unwrap().get(&symbol) {
                let q = q.clone();
                update_detail_header(&app, &q);
            }
            let range = range_at(app.get_selected_range());
            tx.send(Request::Series(symbol, range)).ok();
        });
    }

    {
        let store = store.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_remove_requested(move |i| {
            let app = weak.unwrap();
            let mut st = store.lock().unwrap();
            let list = st.current_index();
            if let Some(sym) = st.current().symbols.get((i.max(0) as usize)).cloned() {
                st.remove_symbol(list, &sym);
                let _ = st.save();
                // Keep a valid selection after removal.
                let symbols = st.current().symbols.clone();
                let new_sel = symbols
                    .get((i.max(0) as usize).min(symbols.len().saturating_sub(1)))
                    .cloned();
                drop(st);
                if let Some(sym) = new_sel {
                    app.set_selected_symbol(sym.into());
                }
                tx.send(Request::Refresh(symbols)).ok();
            }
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
        let tx = tx.clone();
        app.on_search_query_changed(move |q| {
            tx.send(Request::Search(q.to_string())).ok();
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
        let tx = tx.clone();
        app.on_refresh(move || {
            let symbols = store_ref_symbols(&store);
            tx.send(Request::Refresh(symbols)).ok();
        });
    }

    // on_search_close: nothing to do (main.slint clears search-open itself).

    // ---- Worker thread ----------------------------------------------------

    let weak = app.as_weak();
    let snapshots_w = snapshots.clone();
    let last_refresh_w = last_refresh.clone();
    let store_w = store.clone();
    let tx_w = tx.clone();
    std::thread::spawn(move || {
        let search_client = search::default_client();
        while let Ok(req) = rx.recv() {
            match req {
                Request::Refresh(symbols) => {
                    let fetched = client.fetch_snapshots(&symbols);
                    let (snaps, _failed) = fetched.unwrap_or_default();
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
                    let tx_c = tx_w.clone();
                    let _ = invoke_from_event_loop(move || {
                        let app = weak.unwrap();
                        {
                            let mut map = snapshots_c.lock().unwrap();
                            for s in &snaps {
                                map.insert(s.symbol.clone(), s.clone());
                            }
                        }
                        // Rows follow STORE order so indexes stay in sync.
                        let st = store_c.lock().unwrap();
                        let map = snapshots_c.lock().unwrap();
                        let prepared: Vec<RowPrepared> = st
                            .current()
                            .symbols
                            .iter()
                            .map(|sym| {
                                map.get(sym)
                                    .map(prepare_row)
                                    .unwrap_or_else(|| placeholder_row(sym))
                            })
                            .collect();
                        drop(map);
                        drop(st);
                        set_rows(&app, prepared);
                        let selected = app.get_selected_symbol().to_string();
                        if !selected.is_empty() {
                            let map = snapshots_c.lock().unwrap();
                            if let Some(q) = map.get(&selected) {
                                let q = q.clone();
                                update_detail_header(&app, &q);
                            }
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
                Request::Search(query) => {
                    let results = if query.trim().is_empty() {
                        Vec::new()
                    } else {
                        search::search_symbols(&search_client, &query).unwrap_or_default()
                    };
                    let prepared: Vec<RowPrepared> = results
                        .iter()
                        .map(|r| RowPrepared {
                            symbol: r.symbol.clone(),
                            name: r.name.clone(),
                            price: String::new(),
                            change: String::new(),
                            secondary: String::new(),
                            gain: false,
                            secondary_gain: false,
                            spark: Vec::new(),
                            spark_commands: String::new(),
                            exchange: r.exchange.clone(),
                            currency: String::new(),
                        })
                        .collect();
                    let weak = weak.clone();
                    let _ = invoke_from_event_loop(move || {
                        let app = weak.unwrap();
                        set_search_results(&app, prepared);
                    });
                }
            }
        }
    });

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

    // Initial load + initial series for the preselected symbol.
    {
        let symbols = store_ref_symbols(&store);
        tx.send(Request::Refresh(symbols)).ok();
        let selected = app.get_selected_symbol().to_string();
        if !selected.is_empty() {
            tx.send(Request::Series(selected, ChartRange::D1)).ok();
        }
    }

    app.run()?;
    drop(timer);
    Ok(())
}

fn store_ref_symbols(store: &Shared<WatchlistStore>) -> Vec<String> {
    store.lock().unwrap().current().symbols.clone()
}
