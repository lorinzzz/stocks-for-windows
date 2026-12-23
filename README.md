# Stocks

A native Windows clone of the macOS Stocks app: watchlists, live quotes,
charts, stats, news and tabs. Built with Rust and Slint; dark-only and
viewing-only.

## Requirements

- Windows 10/11 (x64).
- Rust with the MSVC toolchain (`rustup default stable-msvc`).
- Visual Studio Build Tools with the **Desktop development with C++** workload
  (the MSVC linker). The Windows SDK's `rc.exe` is used for the icon when present.
- An internet connection for Yahoo Finance quotes, charts and news.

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

## Tabs

Each tab keeps its own symbol, news page and ticker-news scroll position.
The chart range is shared across tabs and symbols. Closing an inactive tab
does not change what is displayed; closing the active tab selects its
neighbour. Existing view-state files with `tabs: ["AAPL", …]` are migrated on
load.

## Test

```powershell
cargo test --locked --bins
```

The live-network probe is ignored by default.

## Package

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package.ps1
```

This builds the release binary, writes `dist\Stocks\` (`stocks.exe`,
`stocks.ico`, `README.txt`) and refreshes the Desktop shortcut
`Stocks.lnk`. Close the running app first: Windows locks the packaged exe.

For quick local testing, use the fast profile (no whole-program LTO, parallel
codegen, incremental):

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package.ps1 -Fast
```

It writes `dist\Stocks-fast\` and leaves the Desktop shortcut and the shipping
package untouched.

For fast compile feedback without linking, `cargo check --locked` is much
quicker than a build. Rust linters available here: `cargo clippy --locked
--bins --all-targets` and `cargo fmt --check`.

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

- `handoff\HANDOFF.md` - project state, gotchas and second-PC setup
- `docs\design-spec.md` - UI layout and behavior specification
- `docs\reference-notes.md` - macOS reference measurements and fidelity notes
