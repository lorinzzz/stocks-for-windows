//! Watchlist display sorting (the macOS Stocks "View > Sort Watchlist By"
//! equivalent, surfaced from the watchlist-name menu).
//!
//! Sorting is DISPLAY-ONLY: it reorders the rows rendered in the sidebar and
//! never touches `WatchlistStore`'s persisted manual order. The store's
//! `move_symbol` stays the only writer of order; switching back to `Manual`
//! simply renders the stored order again.
//!
//! Documented fallbacks:
//! - `Manual` returns the stored order untouched (direction is ignored).
//! - Rows whose sort value is unknown (no quote snapshot yet, or a snapshot
//!   without a previous close / market cap / name) always sort LAST, in both
//!   directions, so placeholders never float above real quotes.
//! - Equal values keep the manual order: the sort is stable with the manual
//!   index as the final tiebreaker.
//! - Symbol and name comparisons are case-insensitive.

use crate::data::types::QuoteSnapshot;
use std::cmp::Ordering;
use std::collections::HashMap;

/// Sort field for the watchlist rows. The order of the variants is the order
/// shown in the menu and the integer contract passed across the Slint bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortKey {
    #[default]
    Manual,
    PriceChange,
    PercentChange,
    MarketCap,
    Symbol,
    Name,
}

impl SortKey {
    pub const ALL: [SortKey; 6] = [
        SortKey::Manual,
        SortKey::PriceChange,
        SortKey::PercentChange,
        SortKey::MarketCap,
        SortKey::Symbol,
        SortKey::Name,
    ];

    /// Position in the menu / integer sent from the UI.
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|k| *k == self).unwrap_or(0)
    }

    /// Inverse of [`SortKey::index`]; unknown indices fall back to `Manual`.
    pub fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or(SortKey::Manual)
    }

    /// Direction used when the key is first picked: alphabetical keys start
    /// A→Z, value keys start with the biggest first (descending).
    pub fn default_ascending(self) -> bool {
        matches!(self, SortKey::Symbol | SortKey::Name)
    }
}

/// Active display sort. `ascending` is ignored for `Manual`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortState {
    pub key: SortKey,
    pub ascending: bool,
}

impl Default for SortState {
    fn default() -> Self {
        SortState {
            key: SortKey::Manual,
            ascending: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum SortValue {
    Number(f64),
    Text(String),
}

fn finite(v: f64) -> Option<f64> {
    v.is_finite().then_some(v)
}

fn non_empty(v: &str) -> Option<&str> {
    let v = v.trim();
    (!v.is_empty()).then_some(v)
}

/// Sort value for one symbol, or `None` when the data is not available yet.
fn value_for(
    symbol: &str,
    key: SortKey,
    snapshots: &HashMap<String, QuoteSnapshot>,
) -> Option<SortValue> {
    let snapshot = snapshots.get(symbol);
    match key {
        // Never reached: Manual short-circuits in `sort_symbols`.
        SortKey::Manual => None,
        SortKey::Symbol => Some(SortValue::Text(symbol.to_lowercase())),
        SortKey::Name => snapshot
            .and_then(|q| non_empty(&q.name))
            .map(|name| SortValue::Text(name.to_lowercase())),
        // Mirror QuoteSnapshot's own change helpers: a zero previous close
        // has no meaningful change, so it counts as missing.
        SortKey::PriceChange => snapshot
            .filter(|q| q.regular_prev_close != 0.0)
            .and_then(|q| finite(q.regular_price - q.regular_prev_close))
            .map(SortValue::Number),
        SortKey::PercentChange => snapshot
            .and_then(QuoteSnapshot::regular_change_pct)
            .and_then(finite)
            .map(SortValue::Number),
        SortKey::MarketCap => snapshot
            .and_then(|q| q.market_cap)
            .and_then(finite)
            .map(SortValue::Number),
    }
}

fn compare_values(a: &SortValue, b: &SortValue) -> Ordering {
    match (a, b) {
        (SortValue::Number(x), SortValue::Number(y)) => {
            x.partial_cmp(y).unwrap_or(Ordering::Equal)
        }
        (SortValue::Text(x), SortValue::Text(y)) => x.cmp(y),
        // Mixed kinds cannot happen for one key; keep a total order anyway.
        (SortValue::Number(_), SortValue::Text(_)) => Ordering::Less,
        (SortValue::Text(_), SortValue::Number(_)) => Ordering::Greater,
    }
}

/// The symbols in display order for `state`. The input slice is never
/// mutated, and the result is a permutation of it.
pub fn sort_symbols(
    symbols: &[String],
    state: SortState,
    snapshots: &HashMap<String, QuoteSnapshot>,
) -> Vec<String> {
    if state.key == SortKey::Manual {
        return symbols.to_vec();
    }

    let mut indexed: Vec<(usize, &String)> = symbols.iter().enumerate().collect();
    indexed.sort_by(|(ia, sa), (ib, sb)| {
        let a = value_for(sa, state.key, snapshots);
        let b = value_for(sb, state.key, snapshots);
        match (a, b) {
            (Some(a), Some(b)) => {
                let order = compare_values(&a, &b);
                let order = if state.ascending { order } else { order.reverse() };
                // Stable: equal values keep the manual order.
                order.then(ia.cmp(ib))
            }
            // Missing values go last regardless of direction.
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => ia.cmp(ib),
        }
    });
    indexed.into_iter().map(|(_, symbol)| symbol.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::WatchlistStore;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn manual() -> Vec<String> {
        ["AAPL", "MSFT", "NVDA", "TSLA"]
            .into_iter()
            .map(String::from)
            .collect()
    }

    fn snap(
        symbol: &str,
        name: &str,
        price: f64,
        prev: f64,
        market_cap: Option<f64>,
    ) -> QuoteSnapshot {
        QuoteSnapshot {
            symbol: symbol.to_string(),
            name: name.to_string(),
            regular_price: price,
            regular_prev_close: prev,
            market_cap,
            ..Default::default()
        }
    }

    fn snapshots() -> HashMap<String, QuoteSnapshot> {
        [
            snap("AAPL", "Apple Inc.", 110.0, 100.0, Some(3.0e12)), // +10, +10%
            snap("MSFT", "Microsoft", 90.0, 100.0, Some(2.0e12)),    // -10, -10%
            snap("NVDA", "Nvidia", 120.0, 100.0, Some(1.0e12)),      // +20, +20%
            snap("TSLA", "Tesla", 100.0, 100.0, None),               // 0, no cap
        ]
        .into_iter()
        .map(|q| (q.symbol.clone(), q))
        .collect()
    }

    fn sorted(key: SortKey, ascending: bool) -> Vec<String> {
        sort_symbols(&manual(), SortState { key, ascending }, &snapshots())
    }

    fn expect(order: &[&str]) -> Vec<String> {
        order.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn manual_returns_the_stored_order_in_both_directions() {
        for ascending in [true, false] {
            assert_eq!(
                sorted(SortKey::Manual, ascending),
                manual(),
                "Manual must restore the saved order"
            );
        }
    }

    #[test]
    fn price_change_sorts_both_directions() {
        assert_eq!(
            sorted(SortKey::PriceChange, false),
            expect(&["NVDA", "AAPL", "TSLA", "MSFT"])
        );
        assert_eq!(
            sorted(SortKey::PriceChange, true),
            expect(&["MSFT", "TSLA", "AAPL", "NVDA"])
        );
    }

    #[test]
    fn percent_change_sorts_both_directions() {
        assert_eq!(
            sorted(SortKey::PercentChange, false),
            expect(&["NVDA", "AAPL", "TSLA", "MSFT"])
        );
        assert_eq!(
            sorted(SortKey::PercentChange, true),
            expect(&["MSFT", "TSLA", "AAPL", "NVDA"])
        );
    }

    #[test]
    fn market_cap_sorts_both_directions() {
        assert_eq!(
            sorted(SortKey::MarketCap, false),
            expect(&["AAPL", "MSFT", "NVDA", "TSLA"]),
            "missing market cap stays last"
        );
        assert_eq!(
            sorted(SortKey::MarketCap, true),
            expect(&["NVDA", "MSFT", "AAPL", "TSLA"]),
            "missing market cap stays last even ascending"
        );
    }

    #[test]
    fn symbol_sorts_both_directions() {
        assert_eq!(
            sorted(SortKey::Symbol, true),
            expect(&["AAPL", "MSFT", "NVDA", "TSLA"])
        );
        assert_eq!(
            sorted(SortKey::Symbol, false),
            expect(&["TSLA", "NVDA", "MSFT", "AAPL"])
        );
    }

    #[test]
    fn name_sorts_both_directions() {
        assert_eq!(
            sorted(SortKey::Name, true),
            expect(&["AAPL", "MSFT", "NVDA", "TSLA"])
        );
        assert_eq!(
            sorted(SortKey::Name, false),
            expect(&["TSLA", "NVDA", "MSFT", "AAPL"])
        );
    }

    #[test]
    fn missing_values_sort_last_in_both_directions() {
        let mut symbols = manual();
        symbols.push("AMD".to_string()); // no snapshot at all
        let snaps = snapshots();

        for key in [
            SortKey::PriceChange,
            SortKey::PercentChange,
            SortKey::MarketCap,
            SortKey::Name,
        ] {
            for ascending in [true, false] {
                let out = sort_symbols(&symbols, SortState { key, ascending }, &snaps);
                assert_eq!(out.len(), symbols.len(), "{key:?} keeps every row");
                assert_eq!(
                    out.last().map(String::as_str),
                    Some("AMD"),
                    "{key:?} ascending={ascending}: missing quote goes last"
                );
            }
        }

        // A known symbol with a missing field also goes last for that key.
        let mut snaps = snapshots();
        snaps.insert("AAPL".into(), snap("AAPL", "Apple Inc.", 110.0, 100.0, None));
        let out = sort_symbols(
            &manual(),
            SortState {
                key: SortKey::MarketCap,
                ascending: true,
            },
            &snaps,
        );
        assert_eq!(out, expect(&["NVDA", "MSFT", "AAPL", "TSLA"]));
    }

    #[test]
    fn zero_previous_close_counts_as_missing_change() {
        let mut snaps = snapshots();
        snaps.insert("TSLA".into(), snap("TSLA", "Tesla", 100.0, 0.0, None));
        for key in [SortKey::PriceChange, SortKey::PercentChange] {
            for ascending in [true, false] {
                let out = sort_symbols(&manual(), SortState { key, ascending }, &snaps);
                assert_eq!(out.last().map(String::as_str), Some("TSLA"), "{key:?}");
            }
        }
    }

    #[test]
    fn equal_values_keep_the_manual_order() {
        let mut snaps = snapshots();
        // Give every symbol the same percentage change.
        for q in snaps.values_mut() {
            q.regular_price = q.regular_prev_close;
        }
        let out = sort_symbols(
            &manual(),
            SortState {
                key: SortKey::PercentChange,
                ascending: false,
            },
            &snaps,
        );
        assert_eq!(out, manual());
    }

    #[test]
    fn text_sorts_are_case_insensitive() {
        let symbols = vec!["b".to_string(), "A".to_string(), "c".to_string()];
        let out = sort_symbols(
            &symbols,
            SortState {
                key: SortKey::Symbol,
                ascending: true,
            },
            &HashMap::new(),
        );
        assert_eq!(out, expect(&["A", "b", "c"]));
    }

    #[test]
    fn key_indices_round_trip_and_fall_back_to_manual() {
        for key in SortKey::ALL {
            assert_eq!(SortKey::from_index(key.index()), key);
        }
        assert_eq!(SortKey::from_index(99), SortKey::Manual);
        assert_eq!(SortKey::default(), SortKey::Manual);
    }

    /// Sorting is display-only: neither the in-memory store nor the saved
    /// watchlists.json may change when rows are sorted.
    #[test]
    fn sorting_never_rewrites_the_persisted_manual_order() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = PathBuf::from(std::env::temp_dir())
            .join(format!("stocks-sort-test-{}-{unique}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let mut store = WatchlistStore::with_path(&path);
        // Make the manual order differ from every sorted order.
        assert!(store.move_symbol(0, 2, 0)); // NVDA first
        store.save().expect("save test watchlist");
        let before = store.current().symbols.clone();
        let on_disk = std::fs::read_to_string(&path).unwrap();

        for key in SortKey::ALL {
            for ascending in [true, false] {
                let out = sort_symbols(&before, SortState { key, ascending }, &snapshots());
                assert_eq!(out.len(), before.len());
                assert_eq!(
                    store.current().symbols, before,
                    "{key:?}: store order must not change"
                );
                assert_eq!(
                    std::fs::read_to_string(&path).unwrap(),
                    on_disk,
                    "{key:?}: persisted order must not change"
                );
            }
        }

        // Manual really restores exactly the saved order.
        assert_eq!(
            sort_symbols(
                &before,
                SortState {
                    key: SortKey::Manual,
                    ascending: false
                },
                &snapshots()
            ),
            before
        );
        let _ = std::fs::remove_file(&path);
    }
}
