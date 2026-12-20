# Stocks for Windows — Design Specification (v1)

A desktop clone of the macOS Stocks app (macOS 27 "Golden Gate"), **dark mode only**.
Authored from Apple's official Stocks User Guide text (macOS 27). Target: a UI-building
agent consuming this directly. All measurements are **logical pixels** (WinUI/WPF DIPs at
100% scaling; declare `PerMonitorV2` DPI awareness so values stay consistent on scaled displays).

> Source-of-truth note: facts marked **[verified]** come from the brief; **[guide]** come
> from the Apple Support pages in the Appendix; **[proposed]** are default values chosen here.

---

## 1. Window Layout

**Proposed defaults [proposed]:** window 1000 × 680; left sidebar 260 px; sidebar row
height 56 px; right pane ≈ 740 px wide; chart occupies ≈ 45% of the right pane's height
with the news feed taking the remainder. These are defaults, not hard constraints — the
window is resizable and the sidebar is hideable (Ctrl+Shift+S, mapped from Control-Command-S).

```
+----------------------------------------------------------------------------------+
|  [ TABS STRIP + plus  — DEFERRED TO v2 (see §7) ]                                |
+----------------------------------------------------------------------------------+
| SIDEBAR (260px)          | RIGHT PANE (~740px)                                    |
|--------------------------+---------------------------------------------------------|
| [Watchlist name  v    ⋯] |  DETAIL HEADER                                          |
|  (popup + More Options)  |   AAPL  Apple Inc.   USD · NASDAQ   [guide]             |
| [ Search field      (x) ]|   231.45          +2.86 (+1.25%)                        |
|--------------------------|  ------------------------------------------------------- |
| > AAPL  Apple Inc.       |  RANGE SELECTOR                                        |
|   ~~~~sparkline~~~~      |   1D 1W 1M 3M 6M YTD 1Y 2Y 5Y 10Y ALL                  |
|   231.45   +1.25%        |  [ Earnings banner — DEFERRED TO v2 ]                   |
|--------------------------|                                                         |
|   NVDA  NVIDIA Corp.     |  CHART (≈45% of right-pane height)                      |
|   ~~~~sparkline~~~~      |   - crosshair + readout above chart on hover           |
|   118.07   +0.84%        |   - gain/loss-colored line                             |
|--------------------------|  ------------------------------------------------------- |
|   MSFT  Microsoft ...    |  NEWS FEED (placeholder cards in v1)                    |
|   ...                    |   [ headline — 13px semibold ]                          |
|                          |     source · relative time — 11px                      |
| [Business News]  [guide] |   [ headline ... / source · time ... ]                  |
+----------------------------------------------------------------------------------+
```

**Vertical rhythm (right pane, top→bottom) [proposed]:** detail header ~92 px, range
selector ~36 px, chart ~280 px (≈45% of 620 px content height), news feed fills rest
with a 1 px separator between each region. Sidebar header ~40 px, search field ~32 px,
rows 56 px each in a scrollable list; a pinned "Business News" entry sits at the bottom
of the sidebar above the list **[guide]**.

---

## 2. Component Inventory

| Component | Layout role | Content / behavior |
| --- | --- | --- |
| **Watchlist header** | Top of sidebar | Current watchlist name with chevron = popup menu (choose watchlist, Manage Watchlists) **[guide]**; "More Options" (⋯) button → New Watchlist **[guide]**. Labels use text-secondary. |
| **Search field** | Below sidebar header | Placeholder "Search for a symbol". Typing shows a results overlay; each result shows symbol + company name + **exchange + currency code** **[guide]**. Add button (＋) adds to current **and** "My Symbols" **[guide]**. Clear (✕) button empties field and returns to list **[guide]**. |
| **Watchlist row** | One per symbol in sidebar | Symbol, company name, price, change value, mini sparkline **[verified]/[guide]**. Change value is clickable: cycling Price Change → Percentage Change → Market Cap **[guide]**; dash "—" when no value **[guide]**. Primary number after close = **regular-session change %** **[verified]**. |
| **Selection highlight** | On active row | Accent-tinted background (#0A84FF at low alpha) + accent left border; drives the detail pane. |
| **Business News entry** | Pinned sidebar item | Switches right pane to the top-news feed **[guide]** (v1: placeholder cards). |
| **Detail header** | Top of right pane | Large price, change (+/- and %) **[verified]**, and always-visible **currency code + exchange** at top of the feed **[guide]**. Optional currency symbol toggle is a global setting **[guide]**. |
| **Earnings banner** | Above chart | DEFERRED — see §7. |
| **Range selector** | Below detail header | Buttons: 1D, 1W, 1M, 3M, 6M, YTD, 1Y, 2Y, 5Y, 10Y, ALL **[verified]**; selection is **global** (applies to all symbols) **[verified]**. Selected = accent text + accent underline/pill. |
| **Chart** | Main right-pane body | Line chart colored by period gain/loss; baseline dotted separator; y-axis price labels in axis-label color **[proposed]**. |
| **Hover readout** | Overlay above chart | 1D/1W: date + time + price; all other ranges: date + price **[verified]**. Crosshair snaps to nearest data point. |
| **News list** | Below chart | Feed of placeholder cards: headline + source + relative time **[verified]/[guide]**. Next/previous story navigation **[guide]**. |
| **Placeholder news card** | News list item | Neutral skeleton card elevated surface; shows headline text, source, timestamp, no real article body in v1. |
| **Refresh** | Toolbar/command | Command-R → Ctrl+R **[guide]** re-fetches values. |
| **Back** | Toolbar | Command-[ → Ctrl+[ returns from a story to headlines **[guide]** (v2 when real news lands). |

---

## 3. Dark-Mode Tokens (dark ONLY)

Seed values are Apple dark-mode system colors. Do not add a light theme.

| Token | Hex | Used for |
| --- | --- | --- |
| `WindowBackground` | `#1E1E20` | App/window background, right-pane base |
| `PanelBackground` | `#232326` | Sidebar and docked panels |
| `ElevatedCard` | `#2A2A2D` | News cards, search-results overlay, popups |
| `Separator` | `#38383A` | 1 px dividers, chart baseline, row separators |
| `TextPrimary` | `#F5F5F7` | Prices, symbols, headlines |
| `TextSecondary` | `#98989D` | Names, sources, timestamps, axis labels |
| `GainGreen` | `#30D158` | Positive change, up chart line & sparkline |
| `LossRed` | `#FF453A` | Negative change, down chart line & sparkline |
| `Accent` | `#0A84FF` | Selection, selected range, focus ring |
| `AxisLabel` | `#98989D` | Chart axis text (same as TextSecondary) |
| `SelectionFill` | `#0A84FF` @ 18% alpha | Selected row / range pill fill |

Rules: chart line and sparkline always take `GainGreen`/`LossRed` based on the period's
sign **[verified]**; flat/unchanged uses `TextSecondary`. No color may encode state without
a text/sign companion (+/−) for accessibility.

---

## 4. Typography

**Font:** Segoe UI Variable — the Windows substitute for SF Pro. Use **Display** optical
size for large numbers, **Text** for labels. Fallback: "Segoe UI", system-ui.

| Element | Size | Weight |
| --- | --- | --- |
| Chart/detail price | ~28 px | Semibold (Display) |
| Detail change value | ~15 px | Regular, gain/loss color |
| Range selector labels | 12 px | Regular / Semibold when selected |
| Row symbol | 15 px | Semibold |
| Row company name | 12 px | Regular, TextSecondary |
| Row price / change | 15 px / 13 px | Regular / Medium |
| News headline | 13 px | Semibold |
| News source / time | 11 px | Regular, TextSecondary |
| Watchlist header | 13 px | Semibold |

Tabular numerals (`FontFeatureSettings="tnum"`) on all price/change fields so digits
align while live values tick.

---

## 5. Interaction Spec

**Selection & navigation**
- Click a watchlist row → select symbol and populate detail pane/chart/news **[verified]**.
- Up/Down Arrow move selection through the watchlist **[guide]**; selection change updates
  detail pane live. Enter opens the selected item's full detail (proposed Windows
  convention — Apple's list has no explicit "Enter opens" entry; opening is via click /
  Command-click). **[proposed, note discrepancy]**
- Tab / Shift-Tab cycle focus between sidebar, news feed, and search field **[guide]**.
- Next/previous watchlist: Ctrl+Shift+Right/Left (mapped from Control-Command-Right/Left Arrow) **[guide]**.

**Hover states**
- Row hover: `ElevatedCard` tint; reveal swipe/context actions (Lists, Share, Remove) **[guide]**.
- Range button hover: `TextPrimary` text.
- Chart hover: vertical crosshair + point marker; readout per the range rules below.

**Chart hover readout [verified]**
- 1D and 1W: show **date + time + price** above the chart.
- All other ranges (1M…ALL): show **date + price**.
- Selected range is global; hovering any symbol uses the active range.

**Search flow**
- Ctrl+Alt+F focuses search (real Mac shortcut is **Option-Command-F**, not plain
  Command-F — mapped Option→Alt, Cmd→Ctrl) **[guide, corrects brief]**.
- Type → results overlay with exchange + currency **[guide]**; ＋ adds to current list
  and My Symbols **[guide]**; ✕ clears and restores the list **[guide]**; Esc dismisses.

**Add / remove / reorder [guide]**
- Add: via search ＋; context menu "Add to Watchlist" with checkboxes.
- Remove: select row + Delete key + confirm Remove **[guide]**; or context/swipe action.
  Removing from "My Symbols" removes everywhere; from a custom list removes only there.
- Reorder: drag rows (manual order) **[guide]**. Sort via menu: Price Change, Percentage
  Change, Market Cap, Symbol, Name; Ascending/Descending; Manual **[guide]**.
- Watchlists: default "My Symbols" is undeletable and auto-contains all symbols **[guide]**;
  New/Rename/Reorder/Delete via name popup + Manage Watchlists **[guide]**.

**Full shortcut map (Mac → Windows)** — Cmd→Ctrl, Option→Alt, Shift→Shift:

| Action | Mac **[guide]** | Windows |
| --- | --- | --- |
| Search for symbols | Option-Command-F | Ctrl+Alt+F |
| Next / previous item | Down / Up Arrow | Down / Up Arrow |
| Remove selected symbol | Delete | Delete |
| Add selected to Watchlists | Shift-Command-L | Ctrl+Shift+L |
| Manage Watchlists | Option-Command-L | Ctrl+Alt+L |
| New Watchlist | Option-Command-N | Ctrl+Alt+N |
| Next / previous watchlist | Control-Command-Right/Left | Ctrl+Shift+Right/Left |
| Refresh | Command-R | Ctrl+R |
| Show/hide sidebar | Control-Command-S | Ctrl+Shift+S |
| Move focus (sidebar/news/search) | Tab / Shift-Tab | Tab / Shift-Tab |
| Back (from story) | Command-[ | Ctrl+[ |
| Next / previous story | Command-Right/Left | Ctrl+Right/Left |
| Close window | Command-W | Ctrl+W |
| New window / tab | Command-N / Command-T | Ctrl+N / Ctrl+T |
| Quit | Command-Q | Alt+F4 (Windows convention) |

Text size (Option-Command-Plus/Minus → Ctrl+Alt+Plus/Minus) and zoom
(Command-Plus/Minus → Ctrl+Plus/Minus) are stretch items, not v1 blockers.

---

## 6. State Spec

| State | Visual & data behavior |
| --- | --- |
| **Market closed** **[verified]** | Row's **primary number stays the REGULAR-SESSION change %**. Freeze that value; dim any live-ticking elements (no pulsing dot). Extended-hours movement is shown separately, smaller/secondary (see next row). |
| **Pre-market / post-market** **[verified]** | Keep regular-session % primary on the row; show extended-hours price and its +/- move as a **secondary, smaller line** beneath, in the gain/loss color. Detail header may label "After hours"/"Pre-market". |
| **Stale data** | Show last-updated timestamp in TextSecondary plus a subtle dot/icon next to the price. Values remain readable; not treated as an error. |
| **Network error** | Keep last-known values on screen (never blank rows); render a dismissible **error strip** above the chart: "Unable to refresh — showing last available data." with a Retry action (Ctrl+R). Distinguish from stale by explicit error wording. |
| **Empty watchlist** | Sidebar shows centered secondary text: "No symbols in this watchlist. Use search to add one." Detail pane shows a neutral placeholder ("Select a symbol to view its chart"). |
| **No value available** **[guide]** | Render "—" in the change cell (Apple's dash convention). |

Change-value cycling (Price Change / Percentage Change / Market Cap) **[guide]** and the
currency-symbol toggle **[guide]** are global view settings that must not alter the
closed-market primary-% rule.

---

## 7. Deferred to v2 (explicitly out of scope for v1)

> UPDATE 2026-12-19: the custom-range drag, earnings-date banner, row context
> menu, live per-symbol news (Yahoo RSS), the share/copy-link button, and a
> distributable package with an app icon are IMPLEMENTED (commit 065ca6b).
> Now also implemented: Window menu (New Window/Tab/Watchlist, Manage,
> Share, Add to Watchlist/Favorite, Close), Apple-style row context menu,
> local saved stories (Ctrl+S replaces Apple News save), and favorite
> watchlists. Hover-row controls follow Apple: only a small ✕ inside the
> row pill — actions are Control-click / right-click; there is no hover ⋯.
> Detail charts reserve 13% of the observed price span above and 8% below.
> Sidebar sparklines keep 8% on both sides; flat series stay centered.

- **Ticker-symbol tabs strip across the top + plus button** **[verified]** — reserve space
  in the layout but render nothing; a later work package owns it.
- **Custom-range drag on the chart** showing start/end price + % change **[verified]**.
- **Earnings-date banner above the chart.** Apple's guide: the date is listed
  "shortly before" the report is expected. Implemented with a 14-day
  look-ahead (`EARNINGS_LOOKAHEAD_DAYS` in `src/data/quote.rs`); past or
  further-out dates stay hidden.
- **Real news content** — v1 uses placeholder cards only; article bodies, share, and save
  are future work.
- **Share menus** (symbol share button top-right **[guide]**, story share button **[guide]**)
  and Save-to-News (Command-S → Ctrl+S **[guide]**).
- Tab/window commands (New tab, Close others, Show all tabs), Command-click-to-open-new-tab,
  and text-size/zoom shortcuts **[guide]** are lower priority.

---

## 8. Appendix — References

**Reference screenshots (downloaded, for visual cross-check):**
- `C:\Users\<you>\AppData\Local\Temp\opencode\stocks-refs\main-window.png`
- `C:\Users\<you>\AppData\Local\Temp\opencode\stocks-refs\range-selector.png`
- `C:\Users\<you>\AppData\Local\Temp\opencode\stocks-refs\hover-point.png`
- `C:\Users\<you>\AppData\Local\Temp\opencode\stocks-refs\custom-range.png`

**Apple Support guide pages used (macOS 27 Golden Gate):**
- Change the ticker symbol display — https://support.apple.com/guide/stocks/change-the-ticker-symbol-display-st7e0b19a267/mac
- Create and manage watchlists — https://support.apple.com/guide/stocks/create-and-manage-watchlists-std47222cd79/mac
- Add, share, sort, and remove ticker symbols — https://support.apple.com/guide/stocks/add-share-sort-and-remove-ticker-symbols-st9b6d0fb213/mac
- Read and share business news — https://support.apple.com/guide/stocks/read-and-share-business-news-st220531654a/mac
- Keyboard shortcuts and gestures — https://support.apple.com/guide/stocks/keyboard-shortcuts-and-gestures-stcdfbb99e90/mac
