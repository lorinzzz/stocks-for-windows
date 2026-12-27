# macOS Stocks (desktop) — consolidated fidelity reference

Compiled 2026-12-18 from the Apple Stocks User Guide (macOS 27), official
screenshots and the macOS 13 Ventura tutorial video. **Updated 2026-12-20:** the
Windows clone has shipped, so this revision records how the open questions were
resolved and what the app actually renders. Checked against `ui/*.slint` and
`src/*.rs` at commit `a44a881` on branch `docs/fidelity-sync`. Where the Mac
reference and the shipped app differ, the shipped behavior is stated.
Documentation callouts in the screenshots are NOT app UI.

Sources: reference stills and video frames analyzed at
`C:\Users\<you>\AppData\Local\Temp\opencode\stocks-refs`.

## 1. Sidebar

- Structure top→bottom: **⋯⌄ capsule row** (38 px; 44 × 24 capsule right-aligned)
  · **search capsule** (34 px field, placeholder **"Stocks"**; search mode:
  placeholder "Search Stocks", accent focus ring, `Done` button, ✕ clear, hint
  `Add symbols to "ListName".`, Business News hidden) · **Business News**
  section (`Business News` 17/700 + `From CNBC` 12 gray) · **list header**
  (current watchlist 15/700 + stacked **⌃⌄** chevron that opens the popup) ·
  rows · **footer** (`yahoo!finance` wordmark left, `Market Closed` / live
  status right, 11 px gray).
- Rows: pitch **90 px** (the Ventura video measured 66 px on an older version;
  the current design settled at 90).
  Left→right: **symbol 17/700 over company name 13 gray** · **sparkline RIGHT
  of the text** (grows with the sidebar from 43 to 80 px, 30 px tall, 1.5 px
  stroke, soft area fill, dashed baseline at 32% of the trend color; blank
  when no series) · right column: **price 17/700** · **change badge**
  (68 × 21 px, radius 4, right-aligned near-white bold 14 text on the solid
  gain/loss fill, signed value; `—` on gray when unavailable; clicking cycles
  Price → Percentage → Market Cap) · optional **extended-hours line**
  (13 px, right-aligned, e.g. `After hours −0.60%`).
- **Inset hairline separators between rows** (16 px inset each side,
  separator at 55% alpha; hidden under the selected row).
- Selection = rounded pill (radius 10, 12 px inset, fill `#0E2A45`, no border).
  Hover = `#1C1C1E` pill. Rows are 90 px with an animated background (120 ms).
- Row hover-reveal **✕** exists inside the row pill (24 px hit target, 16 px
  gray disc with dark ✕). Actions otherwise live in the right-click menu.
- Drag a row ≥ 6 px to reorder in Manual sort: lifted card (elevated fill,
  accent outline, shadow) plus a 2 px accent insertion line with a dot. The
  gesture is ignored while a display sort is active.

## 2. Watchlist popup (header name/chevron)

- 185 px wide, `elevated-card` at 97% with 10 px radius, border and shadow;
  items ~27 px at 13 px.
- Order: every list with a ✓ on the active one · 13 px gap with hairline ·
  Manage Watchlists · New Watchlist · separator · **`Sort Watchlist By`**
  caption + Manual / Price Change / Percentage Change / Market Cap / Symbol /
  Name (checked) · separator · Ascending / Descending · separator ·
  Show Currency.
- Hover = full-width accent selection bar. The popup fades out over 140 ms
  before an action is applied.

## 3. Search mode (inline in the sidebar, NOT a full-window overlay)

- Replaces the row list under the persistent search row; hint text under the
  field: `Add symbols to "ListName".` Business News is hidden; `Done` exits.
- Result rows are 66 px, radius 8: line 1: **circled + add control** (28 px;
  blue + on the card; blue ✓ disc when already added) · bold 15 px ticker ·
  11 px gray `EXCHANGE · CURRENCY` · right-aligned 15 px bold price + plain
  colored 12 px change (no pill); line 2: 12 px gray company name. Hovered
  row = `#0E2A45` fill; clicking a result previews it in the detail pane.
- Query is NOT cleared on add; the row keeps its ✓.
- Adding to any list also adds to My Symbols.
- Latency model: local matches paint instantly (up to 8). Uncached remote
  queries run on a dedicated search worker after a **160 ms** typing debounce
  and are cached for **5 minutes** (32 queries max); superseded requests are
  dropped. Remote rows paint before quotes are enriched in place by a second
  worker, so results never wait on the quote endpoint.

## 4. Detail pane

- Toolbar (38 px, above the tab strip): two 28 px circular bordered buttons
  (share, ⋯ capsule 42 px wide), vertically centered with 5 px top/bottom
  slack and right-aligned 6 px from the edge, level with the sidebar's
  traffic-light row. Empty toolbar space drags the window (double-click
  maximizes).
- Header: **symbol 40 px / weight 800** · inline 19 px gray company name ·
  own line: `EXCHANGE · CURRENCY` 13 px gray uppercase · right column: quote
  block centered on the symbol row · bold 18 px price + 15 px semibold signed
  gain/loss change BESIDE it · 12 px gray range sublabel under the price
  (`Past 10 Years` on long ranges; absent on 1D) · full-width hairline.
  Header height follows its content (about 87 px, about 103 px with an
  extended-hours line).
- Range selector: 11 options spread edge-to-edge (percent positions, 14 px).
  Selected = **28 px rounded pill** (`elevated-card` brightened 55%, bold
  primary text); unselected show a plain hover pill. Selection is global and
  persisted.
- Chart: 2 px trend-colored line with round caps, no markers · **area gradient
  fill** under the line (trend at 22% fading to 0) · up to 5 horizontal + 5 vertical
  gridlines at separator 55% · y-labels RIGHT outside the plot, 16/600 primary,
  clamped inside; x-labels below, 16/600 · baseline **dotted only on 1D** ·
  volume band below the x-labels (18 px, 1 px bars, text-secondary at 40%).
- Headroom: **13% of the observed span above and 8% below** (sidebar
  sparklines keep 8% on both sides; flat series get a 0.1% fallback pad and sit
  centered).
- Hover: **2 px accent crosshair spanning the plot height** through a **21 px
  accent dot** with a window-background ring · two-line readout in the range
  strip slot: date 14/700 primary / price 14/600 accent. The line itself does
  NOT recolor on hover.
- Custom range (drag across the plot): 18% accent wash inside the span, 1 px
  accent boundary lines, floating chip readout `start → end ±%` (prices
  formatted without a currency symbol). The overlay is input-transparent; the
  plot keeps the pointer, and the overlay is visible only while dragging.
- Stats grid below the volume band: **12 fields, 4 columns × 3 rows**, 27 px
  rows, 1 px vertical separators. Reading down the columns: Open/High/Low ·
  Vol/P-E/Mkt Cap · 52W H/52W L/Avg Vol · Yield/Beta/EPS (the bridge fills them
  row-major). Labels 14 px gray left, values 15/600 right-aligned; en dash for
  missing; comma thousands, 2 dp prices/ratios, K/M/B/T compact volumes and
  cap, `%` yield.
- Below the grid: `See More Data from Yahoo Finance ›` (accent 13 px) opens
  the Yahoo quote page in the browser.
- Earnings banner (28 px, accent-tinted) sits directly above the range strip:
  `Earnings Report <date>` + `Add to Calendar` (writes an `.ics` and opens it).
  It appears only from today through 14 days before the report
  (`EARNINGS_LOOKAHEAD_DAYS` in `src/data/quote.rs`); past or farther dates are
  hidden.
- News cards: adaptive grid (1 column <820 px detail width, 2 <1240 px,
  3 ≥1240 px); `#1C1C1E` rounded 12 px; publisher 12/700 uppercase tracked;
  headline 18/700, max 3 lines; time/byline meta 12 secondary; artwork
  140/112/96 px by column count, omitted entirely when no usable image
  exists; `…` expands `Save / Unsave` and `Copy Link`.

## 5. Watchlist management and menus

- **Manage Watchlists dialog**: centered over the DETAIL pane, 400 px, panel
  radius 12, backdrop 40% black (no blur). Title centered bold; subtitle
  `Create, rename, reorder, and delete watchlists.`; bordered inset list of
  ONLY user lists (My Symbols excluded); blue selection bar; `+`/`−` controls;
  bottom-right `Done`. **Inline rename** (click the selected row, Enter
  commits) and drag reorder.
- **New Watchlist dialog**: 350 px, `Name:` field, Cancel + Save (Save enabled
  once text exists). Saving switches to the new list.
- **Add to Watchlist dialog** (360 px, from Manage Symbol / Add to Watchlist /
  the row menu): checkbox rows for every list; toggles apply live.
- **Remove Symbol confirmation** (only when the current list is My Symbols):
  `This removes the symbol from My Symbols and every other watchlist.`
  Cancel / Remove. Other lists remove immediately.
- **Empty list state**: centered gray `Add symbols to see stock quotes.` +
  `Add Symbol` capsule that enters search.
- **Row context menu** (190 px, radius 8, anchored at the pointer and clamped
  inside the window): `Open in New Tab` · `Open in New Window` · gap ·
  `Share…` · `Copy Link` · `Manage Symbol` · gap · `Add to Watchlist…` ·
  `Remove from Watchlist`.
- **Window menu** (230 px, from the sidebar ⋯⌄ or the detail ⋯): New Window ·
  New Tab · New Watchlist · Manage Watchlists · gap · Share… · Add to
  Watchlist · Add to Favorite Watchlist… · gap · Saved Stories · Close
  Window.
- **Share menu**: Copy Link · Open in Browser.
- **Tab strip** (over the detail pane only, 38 px, below the toolbar): rounded
  segmented track (`elevated-card` 55%), evenly distributed segments, capsule
  active pill, hover close disc, circular `+`. Its outer padding drags the
  window.

## 6. Menus, dialogs, animation

- Surfaces: `elevated-card` at 97%, 1 px border (text-primary 14%), radius 8–12,
  soft drop shadow.
- Modals: centered over the detail pane, dimmed backdrop (40% black; the
  remove dialog uses `#00000080`), no blur.
- Motion: watchlist popup fades out 140 ms; hover/pill/background transitions
  120–130 ms; other popups and dialogs dismiss immediately.
- Focus rings and links use the accent `#0A84FF` family.
- The Ventura sidebar's red-brown tint was vibrancy/wallpaper, NOT an Apple
  color. The shipped sidebar is neutral `#0A0A0B`.

## 7. Icon glossary

⋯/⋯⌄ window options · ⌃⌄ watchlist popup · circled + add · ✓ circle (already
added) · gray ✕ disc (row remove / search clear / tab close) · − bar · share
glyph · list glyph · trash · app icon: dark squircle, white waveform, cyan
marker (`assets/stocks.ico`).

## 8. Resolved discrepancies

| # | Old open question | Resolution in the shipped app |
| --- | --- | --- |
| 1 | Row pitch 66 (Ventura) vs ~90 (macOS 27) | 90 px rows |
| 2 | Hover ✕ on rows? | Yes — 16 px disc inside the row pill |
| 3 | Chart line recolors blue on hover? | No; crosshair and dot are accent blue, the line keeps its trend color |
| 4 | Dark-mode badge colors | Solid gain/loss capsule (radius = height/2, not ~5 px), near-white text; rows use inset hairlines, not "no separators" |
| 5 | Sort menu location/contents | Watchlist-name popup → `Sort Watchlist By`: six keys + Ascending/Descending; display-only |
| 6 | Default change mode | `ChangeMode::default()` = PriceChange (both references agreed) |
| 7 | Sparkline side | Right of the symbol/name text in the shipped layout |

## 9. Implementation status

Shipped: sidebar redesign (rows, badge, sparkline, hairlines, footer, search
mode) · detail restyle (header, range pills, gradient chart, gridlines, volume
band, hover readout) · change-mode default and cycling · watchlist popup and
Manage/New/Add/Remove dialogs · row context menu · display sorting · search
worker with debounce/cache/two-phase results · stats grid from the crumb quote
endpoint · earnings banner with calendar export · tabs, window menu, share,
saved stories, favorites flag · view-state persistence · drag reorder.

Remaining or deliberately out of scope: sidebar show/hide · extra Mac shortcut
mappings (see design-spec §5) · light theme · iCloud sync · Apple News+ content
and in-app reader · tab reorder/overflow menu · visible favorite marker.
