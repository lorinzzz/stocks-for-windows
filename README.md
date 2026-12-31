# Stocks for Windows

**A macOS Stocks-style watchlist for Windows.** Watchlists, live quotes,
charts, stats, news and tabs in a native desktop app built with Rust and
[Slint](https://slint.dev/). Dark-only and viewing-only.

![Stocks for Windows](docs/screenshots/stocks-main.png)

> **Disclaimer**
>
> This is an independent, unofficial project. It is **not affiliated with,
> endorsed by, or sponsored by Apple Inc.** "Apple", "macOS" and "Stocks" are
> trademarks of Apple Inc.; they are used here only to describe the style this
> app is inspired by.
>
> Market data, charts and news come from unofficial Yahoo Finance and CNBC
> public feeds. They may be delayed, incomplete, inaccurate, or stop working at
> any time. This app is for personal viewing only — it does not place trades,
> is not financial advice, and comes with **no warranty**. See [LICENSE](LICENSE).
>
> **Built with AI.** This project was heavily built with the help of AI coding
> assistants, under human direction and testing. Review the source before
> relying on it.

## Features

- **Watchlists** — multiple lists, search Yahoo symbols, drag to reorder,
  display sorting, add/remove menus, per-list currencies.
- **Quotes** — live price and change, pre-market and after-hours lines, change
  shown as price or percent.
- **Charts** — detail chart with the macOS-style range selector (1D, 1W, 1M,
  3M, 6M, YTD, 1Y, 2Y, 5Y, 10Y, ALL), custom date range, hover crosshair, and
  high/low statistics for the selected period.
- **News** — Business News (CNBC), per-symbol headlines, story artwork when the
  source provides it, and saved stories.
- **Tabs** — each tab keeps its own symbol, news page and scroll position.
- **Windows** — custom macOS-style window chrome, resizable panes with
  persisted sizes, window bounds remembered across launches.
- **Local-only data** — no account, no telemetry; everything is stored under
  `%APPDATA%\stocks\`.
- **Lightweight** — a single native executable (about 16 MB, no Electron or
  WebView runtime), using about **50 MB of memory** on average.

## How close is it to the macOS Stocks app?

The layout, dark palette, watchlist rows, chart range strip, hover readout,
stats grid, news cards and dialogs were matched closely against Apple's Stocks
app using its official screenshots and user guide. Rather than a made-up
"percent similar", here is what is actually different:

**Deliberate Windows / platform differences**

- Windows-only. The window chrome is a custom frameless frame with drawn
  macOS-style traffic lights; Windows window management applies.
- Dark mode only (no light theme).
- Market data comes from **Yahoo Finance**; news comes from **Yahoo Finance and
  CNBC feeds** (not Apple News / News+), so there is no paywalled content and
  no in-app reader — stories open in your default browser.
- Watchlists and settings are stored locally as JSON (no iCloud sync).
- **Add to Calendar** writes an `.ics` file and hands it to the OS.
- **Share** is Copy Link / Open in Browser (no system share sheet).

**Not implemented (macOS features)**

- Sidebar show/hide (`Ctrl+Shift+S`) — the sidebar is always visible.
- Some macOS shortcuts: next/previous watchlist, add to watchlists,
  manage/new-watchlist, back/next/previous story, text size and zoom.
- `Ctrl+N` for a new window (available from the Window menu instead).
- Tab reordering and a tab overflow menu (the strip scrolls instead).
- A visible favorite-watchlist marker.

**Quality-of-life extras on top of the Mac app**

- **Tabs** — each tab keeps its own symbol, news page and scroll position.
- Drag-to-reorder watchlist rows, display sorting, and persisted pane widths
  and chart height (held at the same graph size across symbols).
- Remembered window size/position, search result cache, saved stories.
- `--symbol AAPL` opens a window straight on a symbol.
- Extended-hours (pre-market / after-hours) lines under quotes in the
  watchlist.

## Download

Prebuilt Windows binaries are attached to the
[latest release](https://github.com/lorinzzz/stocks-for-windows/releases/latest)
(`Stocks-for-Windows-v0.1.0.zip` — unzip and run `stocks.exe`).
Or build it yourself from source below.

## Requirements

To run a release build: **Windows 10/11 (x64)** and an internet connection.

To build from source:

- Rust with the MSVC toolchain (`rustup default stable-msvc`)
- Visual Studio Build Tools with the **Desktop development with C++** workload
  (the MSVC linker). The Windows SDK's `rc.exe` is used for the icon when present.

All commands below run in PowerShell from the repository root.

## Build

```powershell
# Debug build (console stays attached for logs)
cargo build --locked

# Optimized build (GUI subsystem, no console window)
cargo build --release --locked
```

## Run

```powershell
# From source (debug)
cargo run --locked

# The built executables
.\target\debug\stocks.exe
.\target\release\stocks.exe

# Open a window on a specific symbol
.\target\release\stocks.exe --symbol AAPL
.\target\release\stocks.exe --symbol=NVDA
```

`--symbol` only changes what this window shows; it does not add the symbol to a
watchlist or persist it.

## Test

```powershell
cargo test --locked --bins
cargo clippy --locked --bins -- -D warnings
```

The live-network probe is ignored by default.

## Package

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package.ps1
```

This builds the release binary and writes `dist\Stocks\` (`stocks.exe`,
`stocks.ico`, `README.txt`). It does not create a Desktop or Start Menu
shortcut. Close the running app first: Windows locks the packaged exe.

For quick local testing, use the fast profile (no whole-program LTO, parallel
codegen, incremental):

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package.ps1 -Fast
```

It writes `dist\Stocks-fast\` and leaves the shipping package untouched.

## Data and settings

The app stores its files under `%APPDATA%\stocks\`:

- `watchlists.json` - watchlists and the selected list
- `view-state.json` - window size/position, tabs, sort, chart range, currency,
  pane widths, change display
- `saved-stories.json` - saved news stories
- `search-cache.json` - recent search results
- `panic.log` - only written if the app panics

Set `STOCKS_CONFIG_DIR` to an isolated root to run without touching your real
data (the app appends `stocks\` itself):

```powershell
$env:STOCKS_CONFIG_DIR = "$env:LOCALAPPDATA\Temp\stocks-profile"
.\target\debug\stocks.exe
```

## Debugging the UI

Element IDs and debug metadata need a build-time flag; the embedded Slint MCP
server needs a run-time port:

```powershell
$env:SLINT_EMIT_DEBUG_INFO = '1'
cargo build --locked
$env:SLINT_MCP_PORT = '13390'
.\target\debug\stocks.exe
```

Then point an MCP client at `http://127.0.0.1:13390/mcp`. Only one running
instance can own the port.

## Documentation

- [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) - architecture, conventions and tips
- [docs/design-spec.md](docs/design-spec.md) - UI layout and behavior specification
- [docs/reference-notes.md](docs/reference-notes.md) - macOS reference measurements and fidelity notes

## Contributing

Bug reports, issues and pull requests are welcome — see
[CONTRIBUTING.md](CONTRIBUTING.md). For security reports, see
[SECURITY.md](SECURITY.md).

## License

This project is licensed under the **GNU General Public License v3.0**
(GPL-3.0-only) — see [LICENSE](LICENSE).

It depends on Slint, which is available under GPL-3.0 for open-source apps
(and under separate royalty-free or commercial licenses). Any redistribution
of binaries built from this project must comply with both this license and
Slint's licensing terms.
