# Development notes

This is the developer guide for Stocks for Windows. For build and run commands
see the [README](../README.md).

## Architecture

The app is a Rust binary with a Slint UI rendered by winit. There is no web
view and no frontend framework.

| Area | Files |
| --- | --- |
| Entry point, window setup, app state | `src/main.rs`, `src/app.rs`, `src/cli.rs` |
| Data layer | `src/data/` — `yahoo.rs` (quotes, charts, search), `news.rs` (feeds, artwork), `quote.rs`, `search.rs`, `search_cache.rs`, `session.rs`, `types.rs`, `saved.rs` |
| Persistence | `src/store.rs` (watchlists), `src/view_state.rs` (tabs, layout, ranges), `src/window_size.rs` |
| Sorting | `src/sort.rs` |
| UI (Slint) | `ui/` — `main.slint`, `sidebar.slint`, `detail.slint`, `news` cards, `menus.slint`, `tabs.slint`, `theme.slint`, `window-drag.slint` |

### Data flow

- A background worker thread fetches quotes on a timer and keeps a cache per
  symbol. `app.rs` owns the bridge between the worker, the on-disk stores and
  the Slint properties.
- Charts are fetched per range from Yahoo's chart endpoint. Yahoo's reported
  `meta.tradingPeriods` sessions are the source of truth for intraday axes;
  `meta.chartPreviousClose` is the baseline for period changes.
- Daily/weekly/monthly payloads occasionally have a null close on the newest
  bar — `trailing_meta_close` in `src/data/yahoo.rs` fills it only when the bar
  and `meta.regularMarketTime` share the same calendar bucket for the
  payload's `dataGranularity`. Do not widen this rule without tests.
- News thumbnails are fetched and normalized in the background (160 px cache);
  no artwork is shown when the source does not provide a real image.

### Persistence

All state lives under `%APPDATA%\stocks\` (override the root with
`STOCKS_CONFIG_DIR`; the app appends `stocks`). Watchlist writes go through a
locked transaction helper in `src/store.rs` so stale windows cannot clobber
each other.

## Testing

```powershell
cargo test --locked --bins
cargo clippy --locked --bins -- -D warnings
```

The test suite covers the data parsers with recorded Yahoo payloads in
`tests/fixtures/`, plus store, view-state and chart/anchor logic. The
live-network probe is `#[ignore]`d and can be run explicitly with
`cargo test live -- --ignored`.

## Debugging the UI

```powershell
$env:SLINT_EMIT_DEBUG_INFO = '1'   # build-time: adds element IDs to the UI tree
cargo build --locked
$env:SLINT_MCP_PORT = '13390'      # run-time: starts the Slint MCP server
.\target\debug\stocks.exe
```

Point an MCP client at `http://127.0.0.1:13390/mcp`. Only one running instance
can own the port. `get_element_tree` is capped at 1000 elements — large ALL
range charts can truncate the tree before the stats grid; query descendants of
the detail pane if you need everything.

## Conventions

- Keep the UI dark-only and viewing-only; the layout follows the macOS Stocks
  reference notes in `docs/reference-notes.md`.
- Chart sizing is stored in pixels so every symbol shows the same graph size.
- Packaging must not create a Desktop or Start Menu shortcut.
- Never commit `target/`, `dist/`, `%APPDATA%\stocks\` data, or personal
  paths/config.
