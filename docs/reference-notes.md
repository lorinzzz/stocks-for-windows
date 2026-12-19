# macOS Stocks (desktop) — consolidated fidelity reference

Compiled 2026-12-18 from every official source that exists: the Apple
Stocks User Guide (macOS 27), 19 official screenshots, and the only
desktop tutorial video in existence (macOS 13 Ventura, "How To Create
Stock Watchlists on a Mac", analyzed frame-by-frame). All three vision
analyses are merged below. Light-mode sources: colors need dark-mode
translation per Theme tokens. Documentation callouts in screenshots are
NOT app UI.

Sources: temp refs at `C:\Users\<you>\AppData\Local\Temp\opencode\stocks-refs`
(main-window/range-selector/hover-point/custom-range + watchlists-guide-1..5 +
symbols-guide-1..10), video frames at `...\stocks-video\frames\f001-151.png`.

## 1. Sidebar

- Structure top→bottom: window controls (Windows: adapt) · `⋯⌄` capsule
  (window options) · search capsule (placeholder **"Stocks"**; search mode:
  placeholder "Search Stocks", blue focus ring, `Done` button, ⊗ clear,
  gray hint `Add symbols to "ListName".`, Business News hidden) ·
  **Business News** section header (`Business News` bold + `From  News`
  with News glyph) · **list header**: current watchlist name bold +
  **stacked ⌃⌄ chevron** (opens popup) · rows · footer: `yahoo!finance`
  wordmark left, `Market Closed` / live status right, ~11px gray.
- Rows (macOS 27 ref): pitch ≈ **90px** (Ventura video measured 66px at
  older version — treat 66–90 as the band, target ~90 for current).
  Left→right: **sparkline at the LEFT with a dashed baseline** (absent for
  some symbols — blank area) · two-line right column: bold price ~15px,
  **solid green/red pill badge with WHITE text**, radius ~5px, signed
  value (default mode = **price delta**, e.g. `+145.55`; `–` when hidden).
  Ticker/name block: symbol bold ~15–16px over gray name ~12px.
  **No separators between rows.** Selection = rounded blue-tint pill
  (radius ~10px, inset ~14px), no border.
- Row hover-reveal ✕ exists in macOS 27 assets (gray circle, white ✕);
  the Ventura video showed none — keep ✕ AND the membership dialog.

## 2. Watchlist popup (header name/chevron)

- ~180px wide, dark translucent, ~10px radius, shadow, items ~27px, ~13px.
- Order: current-checked list ✓ + every list (defaults first, user lists
  in creation order) · ~12px GAP (no separator line in video; macOS 27
  stills show a hairline — use hairline) · Manage Watchlists ·
  New Watchlist. Non-checked items align with checked text (✓ gutter ~24px).
- Hover = full-width system-blue selection bar. Fade-out ~120–160ms.

## 3. Search mode (inline, not a full-window overlay)

- Replaces the row list under the persistent list header; hint text under
  field: `Add symbols to "ListName".` Business News hidden. Done exits.
- Result rows ~66px, two lines: line 1: **circled + add control** (blue +
  in light circle; blue ✓ circle when already added) · bold ticker ·
  gray small-caps `EXCHANGE · CURRENCY` (can be a country, e.g. `Mexico · MXN`)
  · right-aligned bold price + **plain colored change text (no pill)**;
  line 2: gray company name. Highlighted row = gray rounded rect; the
  detail pane live-shows the highlighted result. Query NOT cleared on
  add; rows append at list bottom in add order. Results lag ~1 frame
  (async fetch), acceptable.
- Cross-list: adding to any list also adds to My Symbols (store already does).

## 4. Detail pane

- Header: **giant ~40px heavy symbol** · inline gray ~20px company name ·
  own line: `EXCHANGE · CURRENCY` ~13px gray (uppercase exchange) ·
  right column: bold ~18px price + signed green/red change BESIDE it
  (~15px semibold) · under price: gray ~12px range sublabel
  (`Past 10 Years` on long ranges; absent on 1D) · full-width hairline ·
  top-right: two circular ~40px bordered buttons (share, `⋯⌄`).
- Range selector: 11 options spread edge-to-edge; selected = **light-gray
  filled pill, bold black text** (no accent color); unselected plain.
- Chart: 1.5–2px line, NO markers · **area gradient fill** under line
  (green ~20–25% fading to transparent) · horizontal gridlines at every
  y-tick + vertical at x-ticks (light gray) · y-labels RIGHT, outside
  plot, bold ~14px, data-derived "nice" values, uneven count · x-labels
  below plot, bold ~14px (years on long ranges, day-of-month numbers on
  1D) · baseline thin gray, **dotted in 1D** · volume band BELOW x-labels:
  ~18px, 1–2px gray bars, plot-width aligned, no axis.
- Hover: **full-height accent-blue crosshair** (~2-3px, top border to
  baseline, through the dot; dot ~21-26px with a bg-colored ring) ·
  two-line readout centered ABOVE the point: bold date / **blue price**
  · the line itself may recolor blue on hover (verify live).
  (CORRECTED 2026-12-18 by pixel-level re-analysis: the earlier "gray
  1px dot-to-baseline" deep-mine reading was wrong — the hover line is
  blue, full height, through the dot.)
- Custom range (v2): opacity emphasis — saturated inside span, faded
  outside; green 1px boundary lines + ~16px dots; readout: date span en-dash
  + green `+delta` + `+pct`.
- Stats grid below volume band: **12 fields, 4 cols × 3 rows,
  column-major**: col1 Open/High/Low · col2 Vol/P-E/Mkt Cap ·
  col3 52W H/52W L/Avg Vol · col4 Yield/Beta/EPS. Gray ~14px labels
  left-aligned per column; black semibold tabular values RIGHT-aligned to
  per-column right edge; 1px vertical separator between columns; en dash
  for missing; row pitch ~27px; NO card/header/rules. Formats: comma
  thousands, 2dp prices/ratios, K/M/B volumes/cap, `%` yield.
  Under it: `See More Data from Yahoo Finance ›` blue link (v2).
- News (v1 placeholder styling target): white rounded card ~12px radius,
  News+ masthead red, publisher bold small-caps ~11px, 1–2-line bold
  headline ~17px, **thumbnail right ~150px rounded ~10px**, footer gray
  `1h ago · Author`, ellipsis bottom-right.

## 5. Watchlist management (video-verified)

- **Manage Watchlists dialog**: centered on the DETAIL pane (~400px, radius
  ~12, dimmed backdrop ~35–40%, no blur). Title centered bold; subtitle
  left gray: `Create, rename, reorder, and delete watchlists.`; bordered
  inset list (~6px radius) with ONLY user lists (My Symbols excluded);
  blue selection bar; bottom-left `+`/`−` (~22px rounded squares);
  bottom-right gray `Done`. **Inline rename**: click selected row → edit
  field in place, Enter commits. Delete via − (no confirmation observed).
  Reorder promised but not shown — standard lift+gap drag is safe.
- **New Watchlist dialog**: centered on detail pane (~350px), title
  `New Watchlist`, subtitle `Enter a name for this watchlist.`, `Name:`
  label + full-width field (placeholder `New Watchlist`, blue focus ring),
  bottom-right Cancel + Save (**Save disabled until text**, then blue).
  Saving switches the sidebar to the new (empty) list immediately.
- **Empty list state**: centered gray `Add symbols to see stock quotes.`
  + gray rounded `Add Symbol` button (~130px) → enters search mode.
- **Add to Watchlist dialog** (from Manage Symbol): title + copy
  `Choose which watchlists SYMBOL appears in.`; checkbox rows (~28px,
  ~15px rounded-square boxes, blue+white check when on) of every list;
  `New Watchlist` button bottom-right; toggles apply LIVE (row behind
  dialog dims/removes when unchecked from the active list).
- **Row context menu**: `Open in New Tab` · `Open in New Window` · gap ·
  `Share…` · `Copy Link` · gap · `Manage Symbol`. Dark rounded ~8px,
  ~26px items, blue hover, fade-out. No Remove item (removal via
  membership dialog).
- **File menu** (v2, tab/window work): New Window ⌘N · New Tab ⌘T ·
  New Watchlist ⇧⌘N · Manage Watchlists ⇧⌘L · Share… · Add to Watchlist ·
  Add to Favorite Watchlists… · Close ⌘W.

## 6. Menus, dialogs, animation

- Popups/menus: dark translucent, radius 8–10, soft shadow, blue
  selection bars, fade-out 120–160ms (1 frame @ 60fps in video).
- Modals: centered on the detail pane, dimmed backdrop (no blur), radius
  ~12, fade-out 1 frame.
- Focus rings: system blue. Accent: #0A84FF family (selection bars,
  focus, checked boxes, enabled Save).
- The Ventura sidebar showed a red-brown tint — vibrancy/wallpaper
  artifact, NOT an Apple color. Keep neutral dark.

## 7. Icon glossary

⋯/⋯⌄ window options · ⌃⌄ watchlist popup · circled blue + add · blue ✓
circle (already added) · gray ✕ circle (row remove / search clear) ·
gray − bar (placeholder) · share glyph · list glyph (blue pill) ·
trash (red pill) · app icon: dark squircle, white waveform, cyan marker.

## 8. Discrepancies to resolve (user's Mac, when available)

1. Row pitch 66 (Ventura video) vs ~90 (macOS 27 stills) — target ~90.
2. Whether hover ✕ exists on macOS 27 rows (asset says yes, video no).
3. Whether the chart line recolors blue during hover.
4. Dark-mode colors of badges/pills (light refs only).
5. Sort menu location/contents (⌃⌄ header chevron suspected; never shown).
6. Default change mode: price delta (both refs) — v1 currently defaults
   to percentage. FIX: `ChangeMode::default()` → PriceChange.

## 9. Implementation backlog (Fidelity Wave 2, ranked)

- FW2-A Sidebar redesign: 90px rows, sparkline LEFT + dashed baseline,
  price + solid badge (white text, radius 5), no separators, blue-tint
  selection pill, footer attribution + live/closed status, search capsule
  ("Stocks"), Business News section header, ⌃⌄ header. (sidebar.slint +
  common.slint badge contract + bridge)
- FW2-B Detail restyle: 40px symbol header layout, right-aligned price +
  change, range sublabel, gray range pills, chart area-gradient fill +
  gridlines + volume band (candle volumes already in fetch), bold axis
  labels, hover blue-dot + two-line readout, news card restyle.
  (detail.slint + bridge: volume model, gradient)
- FW2-C Search redesign: inline sidebar search mode (Done, hint, add-state
  controls, exchange·currency, plain change, live detail of highlight,
  append-at-bottom). (sidebar/theme/bridge — replaces the overlay)
- FW2-D Change-mode: default PriceChange + badge click cycles
  Price → Percent → MarketCap (needs quote endpoint for cap, see FW2-F).
- FW2-E Watchlist management: popup, Manage dialog (+/−, inline rename,
  reorder, excludes My Symbols), New Watchlist dialog, Add-to-Watchlist
  checkbox dialog, row context menu. (store already supports most ops)
- FW2-F Stats grid: 12-field grid; Open/High/Low/Vol/52W from chart
  meta+candles; P-E/MktCap/AvgVol/Yield/Beta/EPS require the
  crumb/cookie-auth quote endpoint — NEW DATA-LAYER RISK, prototype first.
- v2 (deferred): tabs (white selected pill, + button — design confirmed),
  custom-range drag, See-More-Data link, share flows, File menu,
  Favorite Watchlists, news source/thumbnails.
