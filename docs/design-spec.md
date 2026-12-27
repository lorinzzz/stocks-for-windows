# Stocks for Windows — Design Specification

A desktop clone of the macOS Stocks app (macOS 27 "Golden Gate"), **dark mode only**.
Apple's Stocks User Guide is the behavioral reference; this document records what the
Windows app actually ships.

> Status (2026-12-20): **shipped**. Verified against `ui/*.slint` and `src/*.rs` at
> commit `a44a881` on branch `docs/fidelity-sync`. Where the original Apple-derived
> brief and the implementation disagreed, the implementation is documented here.
> All measurements are logical pixels.

---

## 1. Window Layout

Default window **1000 × 680**, resizable, with a **frameless custom title bar**
that draws macOS-style traffic lights (no native caption). The sidebar is a
**260 px** column by default, draggable between 200 and 460 px and persisted in
view-state; the tab strip and detail pane stack to its right.

```
+----------------------------------------------------------------------+
| Native Windows title bar — "Stocks"                                  |
+-----------------------------+----------------------------------------+
| SIDEBAR (260 px, full h)     | TAB STRIP (38 px)                      |
|                             +----------------------------------------+
|                    [⋯⌄]     | DETAIL PANE                            |
| [ Search Stocks       ✕ ]   |  AAPL  Apple Inc.          (↗) (⋯)      |
|                             |  USD · NASDAQ                          |
| Business News               |  231.45  +2.86                         |
| From CNBC                   |  Past Month                            |
| My Symbols           ⌃⌄     |  ------------------------------------  |
| ----------------------      |  [ Earnings Report … ] [Add to Cal.]   |
| AAPL Apple Inc.  ╱╲  231.45 |  1D 1W 1M 3M 6M YTD 1Y 2Y 5Y 10Y ALL     |
|      (+1.25%)               |           CHART + x/y axis + volume    |
|      After hours -0.60%     |  ------------------------------------  |
| ----------------------      |  Open …  Vol …  52W H …  Yield …        |
| NVDA ...                    |  See More Data from Yahoo Finance ›    |
| ...                         |  NEWS FEED (Yahoo RSS for the symbol)   |
| yahoo!finance     Closed    |                                        |
+-----------------------------+----------------------------------------+
```

Region metrics (top → bottom):

| Region | Metric |
| --- | --- |
| Sidebar top row | 38 px; 44 × 24 `⋯⌄` capsule right-aligned (7 px from top) |
| Search row | 56 px; 34 px capsule field (plus `Done` while searching) |
| Search hint | 24 px, search mode only: `Add symbols to "ListName".` |
| Business News entry | 70 px (hidden while searching) |
| Watchlist header | 42 px |
| Watchlist rows | 72 px each in a scrollable list |
| Sidebar footer | 34 px slot with an above fade; no hard divider |
| Detail toolbar | 38 px, detail column only; Share/More right-aligned, level with the sidebar top row |
| Tab strip | 38 px, detail column only, below the toolbar |
| Detail header | Content-sized: about 87 px (about 103 px when an extended-hours line is present) |
| Range strip / hover readout | 40 px |
| Chart | Flexible; min 140 px, preferred 235 px |
| X-axis labels | 30 px |
| Volume band | 18 px |
| Stats grid | 105 px |
| Yahoo link | 28 px |
| News feed | Fills the remainder |

The sidebar is always visible (no show/hide control ships). The sidebar top
row, the empty part of the detail toolbar, and the tab strip's outer padding
drag the frameless window (double-click toggles maximize); the top 6 px of
the window stays the resize grip.

---

## 2. Component Inventory

| Component | Location | Shipped behavior |
| --- | --- | --- |
| **Sidebar** | 260 px column | `#0A0A0B`, 1 px separator on its right edge |
| **Window-options capsule** | Sidebar top row | `⋯⌄` opens the Window menu |
| **Search field** | Under the top row | 34 px capsule; placeholder "Stocks" (idle) / "Search Stocks" (searching); clear `✕` and `Done` while searching; typing enters search mode |
| **Business News entry** | Under search | "Business News" 17/700 + "From CNBC" 12; opens the market-wide feed |
| **Watchlist header** | Above the list | List name 15/700 + stacked `⌃⌄`; opens the watchlist popup |
| **Watchlist row** | List | 90 px; see §5 |
| **Sidebar footer** | Bottom | `yahoo!finance` wordmark left, market status right, 11 px secondary |
| **Tab strip** | Detail column, below the toolbar | 38 px; segmented rounded track, evenly distributed segments, capsule active pill, `+` button; see §2.1 |
| **Detail toolbar** | Detail column top | 38 px; share (28 px circle) and `⋯` (42 × 28 px capsule) right-aligned with the tab strip's 6 px right inset; empty space drags the window |
| **Detail header** | Detail pane | Symbol 40/800, name 19, `EXCHANGE · CURRENCY` 13 uppercase; price 18/700, change 15/600, range caption 12 |
| **Earnings banner** | Above the range strip | 28 px row: bold `Earnings Report Today/Tomorrow/<date>` + pill `Add to Calendar`; shown only within 14 days of the report |
| **Range strip** | Under the header | 11 ranges `1D 1W 1M 3M 6M YTD 1Y 2Y 5Y 10Y ALL`, 14 px, spread edge to edge; selection is global and persisted |
| **Chart** | Main body | 2 px trend-colored line, 22% area gradient, up to 5 × 5 gridlines, dotted baseline on 1D only, volume band, axis labels; 13% headroom above and 8% below the observed span |
| **Hover readout** | Replaces the range strip while hovering | Two lines: date 14/700 + price 14/600 in accent blue |
| **Custom range** | Over the plot during a drag | Date heading and separate absolute/percent changes above the plot; endpoint dots, boundary lines, trend wash and outside dimming over the plot |
| **Stats grid** | Under the volume band | 12 cells in 4 columns × 3 rows, 27 px rows, vertical separators; labels 14 secondary, values 15/600 right-aligned |
| **Yahoo link** | Under the stats | `See More Data from Yahoo Finance ›` opens the Yahoo quote page in the browser |
| **News feed** | Rest of the detail pane | Live per-symbol Yahoo RSS cards; see §2.2 |
| **Business News / Saved Stories pages** | Replace the detail pane | 28/700 page title with a `Back` action; the same news-card feed |

### 2.1 Tab strip

- 38 px tall on the window background with a bottom hairline; sits **only over the detail pane**, below the detail toolbar, not over the sidebar.
- The 38 px strip's padding and gaps around the track drag the frameless window (double-click maximizes); the track owns tab clicks and horizontal scroll drags, and `+` keeps its own button.
- Track: 26 px rounded capsule (`elevated-card` at 55% alpha), 6 px inset, horizontally flickable when tabs overflow.
- Segments are evenly distributed across the track (`content width / tab count`; 112 px minimum per tab when the strip overflows and scrolls).
- Active segment: capsule pill (`elevated-card` brightened 22%) with bold 13 px primary text; inactive tabs are 13 px secondary; hover shows a soft pill.
- Each tab shows its symbol (an empty tab reads "New Tab"), a hover-revealed 16 px close disc, and a hairline divider before the next tab.
- A 26 px circular `+` button at the right end opens an empty tab.

### 2.2 News feed

- Per-symbol headlines come from Yahoo's public RSS feed
  (`feeds.finance.yahoo.com/rss/2.0/headline?s={SYMBOL}&region=US&lang=en-US`).
- The market-wide Business News page uses CNBC's public top-news RSS feed.
- Cards lay out as an adaptive grid: 1 column (<820 px detail width, 140 px artwork), 2 columns (<1240 px, 112 px artwork), 3 columns (≥1240 px, 96 px artwork). Card: `#1C1C1E`, radius 12, 16/14 px padding; publisher 12/700 uppercase with tracking, headline 18/700 (max 3 lines), time/byline meta 12 secondary; cards without usable artwork draw no placeholder; `…` sits below the content and expands `Save / Unsave` and `Copy Link`.
- The whole card opens the story in the default browser.
- Saved stories persist locally (max 100, newest first) and are listed on the Saved Stories page.

---

## 3. Dark-Mode Tokens (dark only)

Shipped values from `ui/theme.slint`:

| Token (Slint name) | Hex | Used for |
| --- | --- | --- |
| `window-bg` | `#000000` | Window and detail-pane background |
| `panel-bg` | `#0A0A0B` | Sidebar and docked panels |
| `elevated-card` | `#1C1C1E` | News cards, rows, search field, popups, hover |
| `separator` | `#262628` | Hairlines, gridlines (often at reduced alpha), tab dividers |
| `text-primary` | `#F5F5F7` | Prices, symbols, headlines, axis labels |
| `text-secondary` | `#98989D` | Names, sources, timestamps, hints |
| `gain` | `#30D158` | Positive change, up line and sparkline |
| `loss` | `#FF453A` | Negative change, down line and sparkline |
| `accent` | `#0A84FF` | Focus, links, crosshair, add controls, insertion line |
| `selection-fill` | `#0E2A45` | Selected watchlist row / highlighted (hovered) search result (accent at 18% over the sidebar) |

Rules: the chart line and sparkline take `gain`/`loss` from the period's sign; flat
or unavailable values use `text-secondary` and the `—` dash. The change badge keeps
near-white text on the gain/loss fill. There is no light theme.

---

## 4. Typography

**Font:** Segoe UI Variable for everything (the Windows substitute for SF Pro).
Slint cannot select optical sizes or OpenType features, so Display/Text instances
and `tnum` tabular numerals are not selectable; both font tokens resolve to the
same family.

| Element | Size | Weight |
| --- | --- | --- |
| Detail symbol | 40 px | 800 |
| Detail company name | 19 px | Regular |
| Exchange · currency | 13 px | Regular, uppercase |
| Detail price | 18 px | 700 |
| Detail change | 15 px | 600 |
| Range caption / stats labels | 12 px | Regular |
| Range labels | 14 px | Regular (700 when selected) |
| Hover readout | 14 px | 700 date, 600 price |
| Axis labels | 14 px | 600 |
| Stats values | 13 px | 600 |
| News publisher | 11 px | 600, uppercase |
| News headline | 17 px | 700 |
| News meta | 12 px | Regular |
| Sidebar symbol / price | 15 px | 700 |
| Sidebar name / change badge | 12 px | Regular / 700 |
| After-hours line | 11 px | Regular |
| Watchlist header | 15 px | 700 |
| Tab label | 13 px | Regular (bold when active) |
| Footer | 11 px | Regular |

---

## 5. Interaction Spec

**Selection and navigation**

- Click a watchlist row or search result → select the symbol; the active tab's symbol follows and the detail pane, chart and news reload.
- Up/Down arrows move the selection through the visible list while search is closed.
- Tabs: click to switch; hover `✕` or Ctrl+W closes the tab (the last tab never closes — it becomes an empty "New Tab"); `+` opens an empty tab; Ctrl+Tab / Ctrl+Shift+Tab cycle.
- Delete removes the selected symbol: **My Symbols shows a confirmation dialog**; other lists remove immediately.

**Watchlist row**

- Layout: symbol 17/700 + company name 13 on the left; sparkline growing with the sidebar (43–80 px wide) right of the text with a soft area fill and a dashed baseline; price 17/700 right-aligned; change badge (68 × 21 px, radius 4, right-aligned 14/700 text) under it; extended-hours line 13 px right-aligned beneath.
- Clicking the badge cycles **Price Change → Percentage Change → Market Cap** (global mode, regular-session value stays primary).
- Selection: rounded 10 px pill in `#0E2A45`, 12 px inset, no border. Hover: `#1C1C1E` pill. An inset 1 px hairline separates rows (hidden under the selected row).
- Hover `✕` (inside the row pill) removes the symbol.
- Right-click opens the row menu **at the pointer**, clamped inside the window.
- Drag a row by ≥ 6 px to reorder it in Manual sort: the row lifts (elevated fill, accent outline, shadow) and a 2 px accent insertion line with a leading dot marks the drop position. The gesture is ignored under any display sort.

**Menus and dialogs**

- Watchlist popup (`⌃⌄`): all watchlists with the active one checked · Manage Watchlists · New Watchlist · **Sort Watchlist By** (Manual, Price Change, Percentage Change, Market Cap, Symbol, Name) · Ascending / Descending · Show Currency.
- Window menu (`⋯⌄`): New Window · New Tab · New Watchlist · Manage Watchlists · Share… · Add to Watchlist · Add to Favorite Watchlist… · Saved Stories · Close Window.
- Row menu: Open in New Tab · Open in New Window · Share… · Copy Link · Manage Symbol · Add to Watchlist… · Remove from Watchlist.
- Share menu: Copy Link · Open in Browser.
- Manage Watchlists dialog: user lists only (My Symbols excluded), `+` / `−`, inline rename, drag reorder, Done.
- New Watchlist dialog; Add to Watchlist membership dialog (checkbox toggles apply live).
- The favorite flag is persisted per list but has no visible marker in the UI yet.

**Display sorting** (View ▸ Sort Watchlist By, surfaced in the watchlist popup)

- Keys: Manual, Price Change, Percentage Change, Market Cap, Symbol, Name; each with Ascending or Descending.
- Display-only: the persisted manual order is never rewritten; Manual renders the stored order again.
- Rows without a value sort last in both directions; ties keep the manual order; Symbol/Name compare case-insensitively.
- Drag-to-reorder is disabled while a display sort is active.

**Search** (inline in the sidebar, replacing the row list)

- Click the field, press Ctrl+F or just type → search mode; the field gets the accent focus ring and a `Done` button appears.
- Local matches (symbols already in the watchlist) paint instantly, up to 8.
- Uncached queries go to a dedicated search worker after a **160 ms** typing debounce; results are cached for **5 minutes**, up to **32 queries**; superseded requests are dropped.
- Remote results paint first (symbol, name, exchange), then a separate enrichment worker fills price/change in place.
- Result row: circled `+` (turns into a `✓` when added) · symbol 15/700 · `EXCHANGE · CURRENCY` 11 · price/change right · company name 12 below. Clicking a result selects it and previews it in the detail pane.
- `+` adds to the current list **and** My Symbols; the query is not cleared. `✕` clears it; Escape or Done exits search.

**Chart**

- Range is global across symbols and persisted.
- Hover: full-height 2 px accent crosshair through a 21 px accent dot (window-colored ring), with the plot line/area in the accent color; the two-line readout replaces the range strip (date on line 1, blue price on line 2).
- Drag across the plot: during the drag the date heading, absolute and percent changes replace the range strip; the overlay shows endpoint dots, boundary lines, a trend wash and outside dimming.

**Keyboard shortcuts (implemented)**

| Shortcut | Action |
| --- | --- |
| Ctrl+F | Focus search |
| Ctrl+R | Refresh quotes |
| Ctrl+T | New tab |
| Ctrl+W | Close active tab |
| Ctrl+Tab / Ctrl+Shift+Tab | Next / previous tab |
| Ctrl+S | Save/unsave the most recently opened story |
| Up / Down | Move watchlist selection |
| Delete | Remove selected symbol (confirmation in My Symbols) |
| Escape | Exit search; dismiss menus and dialogs |

macOS-only shortcuts from Apple's guide (next/previous watchlist, add to watchlists,
manage/new watchlist, sidebar toggle, back from story, text size and zoom) are **not
mapped** in the shipped app; see §7.

---

## 6. State and Persistence

| State | Shipped behavior |
| --- | --- |
| **Market closed** | Primary number stays the **regular-session** change (price delta by default); footer reads "Market Closed"; any extended-hours move stays on the secondary line |
| **Pre-market** | Primary regular value; secondary `Pre-market +0.31%`; footer "Pre-Market" |
| **Post-market** | Primary regular value; secondary `After hours -0.60%`; footer "Post-Market" |
| **Refresh failure** | Last-known quotes stay on screen; no error strip or last-updated timestamp is rendered; the timer retries (60 s while any symbol trades regularly, otherwise 300 s) |
| **Empty watchlist** | Centered "Add symbols to see stock quotes." plus an `Add Symbol` capsule that enters search |
| **Empty detail** | "Select a symbol to view its chart" |
| **No value available** | `—` dash in the change cell and stats cells |
| **Search feedback** | "Searching…", "No matching symbols." or "Couldn't reach Yahoo Finance. Try again." |

Storage (all local JSON, `%APPDATA%\stocks\` unless `STOCKS_CONFIG_DIR` overrides):

- `watchlists.json` — lists, symbols, manual order, current list, favorite flags.
- `view-state.json` — tabs, active tab, sort key and direction, range, currency display, window size and position. Written on exit by the **primary window only** (a lock file excludes secondary windows); writes are atomic (temp file + rename). Size restores only within 450–3840 × 400–2160 and position only when it lands on a monitor.
- `saved-stories.json` — up to 100 saved stories, newest first.

---

## 7. Platform Deviations and Deferred Work

Deliberate Windows differences:

- Custom frameless window chrome with drawn macOS-style traffic lights; native Windows window management differs from macOS.
- News stories open in the default browser; there is no in-app reader or back stack.
- Local JSON storage instead of iCloud sync.
- Yahoo Finance and CNBC feeds instead of Apple News / News+; there is no paywalled content.
- `Add to Calendar` writes an `.ics` file and hands it to the OS instead of using EventKit.
- Sharing is Copy Link / Open in Browser; there is no system share sheet.

Not shipped (deferred):

- Sidebar show/hide (Ctrl+Shift+S) — the sidebar is always visible.
- Next/previous watchlist, add-to-watchlists, manage/new-watchlist shortcuts.
- Back from story / next-previous story shortcuts (stories leave the app).
- Ctrl+N for a new window (available from the Window menu instead).
- Text-size and zoom shortcuts.
- Tab reordering and a tab overflow menu (the strip scrolls instead).
- A visible marker for favorite watchlists.
- A light theme.

---

## 8. Appendix — References

**Apple Support guide pages used (macOS 27 Golden Gate):**

- Change the ticker symbol display — https://support.apple.com/guide/stocks/change-the-ticker-symbol-display-st7e0b19a267/mac
- Create and manage watchlists — https://support.apple.com/guide/stocks/create-and-manage-watchlists-std47222cd79/mac
- Add, share, sort, and remove ticker symbols — https://support.apple.com/guide/stocks/add-share-sort-and-remove-ticker-symbols-st9b6d0fb213/mac
- Read and share business news — https://support.apple.com/guide/stocks/read-and-share-business-news-st220531654a/mac
- Keyboard shortcuts and gestures — https://support.apple.com/guide/stocks/keyboard-shortcuts-and-gestures-stcdfbb99e90/mac

Reference screenshots used during the build (main window, range selector, hover
point, custom range) were analyzed at `C:\Users\<you>\AppData\Local\Temp\opencode\stocks-refs`.
