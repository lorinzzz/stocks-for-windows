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
use crate::data::search_cache::{self, SearchCache};
use crate::data::session::{self, ChangeMode};
use crate::data::types::{self, ChartRange, MarketSession, QuoteSnapshot};
use crate::data::yahoo::YahooClient;
use crate::sort::{SortKey, SortState, sort_symbols};
use crate::store::{Watchlist, WatchlistStore};
use crate::view_state::TabState;
use crate::{ListCheck, MainWindow, PointData, RowData, StatItem, TabData};
use slint::{
    ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel,
    invoke_from_event_loop,
};
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const REGULAR_REFRESH_MS: u64 = 60_000;
const CLOSED_REFRESH_MS: u64 = 300_000;
const RETRY_REFRESH_MS: u64 = 60_000;
const TIMER_TICK_MS: u64 = 30_000;

/// Upper bound for the snapshot and quote-stats caches. Symbols outside the
/// current watchlist (previews, search results) accumulate forever otherwise.
const CACHE_CAP: usize = 64;
/// Freshness window for quote stats: Preview reuses entries younger than this
/// instead of paying another crumb-authenticated round-trip.
const STATS_TTL: Duration = Duration::from_secs(60);
/// Headlines change slowly; the worker reuses a feed for this long.
const NEWS_TTL: Duration = Duration::from_secs(300);

type Shared<T> = Arc<Mutex<T>>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Request {
    Refresh(Vec<String>),
    /// Ensure the selected preview has a fresh quote and cached stats.
    Preview(String),
    Series(String, ChartRange),
    /// Ticker news (`symbol` non-empty) or the Business News feed (`""`).
    /// `force` bypasses the worker's short-lived news cache on explicit
    /// refreshes.
    News { symbol: String, force: bool },
}

/// What the detail pane is currently showing. The UI updates this
/// synchronously on selection/range/page changes so the worker can drop
/// superseded queued requests before spending a network call on them.
/// `page` is the visible news page (0 ticker feed, 1 Business News, 2 Saved
/// Stories); the thumbnail worker uses it to stop work for a page the user
/// has already left (between item fetches, never mid-request).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DetailFocus {
    symbol: String,
    range: ChartRange,
    page: i32,
}

impl DetailFocus {
    fn matches_symbol(&self, symbol: &str) -> bool {
        self.symbol == symbol
    }

    fn matches_series(&self, symbol: &str, range: ChartRange) -> bool {
        self.symbol == symbol && self.range == range
    }
}

fn is_watchlist_symbol(symbols: &[String], symbol: &str) -> bool {
    symbols.iter().any(|s| s.eq_ignore_ascii_case(symbol))
}

/// Add the currently selected symbol to a refresh batch when it is not
/// already present. This only changes the request-local list: the watchlist
/// store is never modified, so a preview outside the watchlist is refreshed
/// without being added to it.
fn refresh_symbols_with_selected(mut symbols: Vec<String>, selected: &str) -> Vec<String> {
    let selected = selected.trim();
    if !selected.is_empty() && !is_watchlist_symbol(&symbols, selected) {
        symbols.push(selected.to_owned());
    }
    symbols
}

/// A failed refresh no longer fulfils the chart/preview request that
/// coalescing dropped in its favor, so put that detail work back.
fn requeue_focused_detail(tx: &Sender<Request>, focus: &DetailFocus) {
    if focus.symbol.is_empty() {
        return;
    }
    tx.send(Request::Series(focus.symbol.clone(), focus.range)).ok();
    tx.send(Request::Preview(focus.symbol.clone())).ok();
}

/// Collapse a burst of queued worker requests before any network call.
///
/// Keep only the newest request of each independent kind: the latest refresh
/// batch, the latest Business News request (`News("")`), and the latest
/// preview/series/symbol-news request that still matches the current detail
/// focus. Superseded detail requests are dropped so rapid selection changes
/// cannot make the worker fetch old symbols before the latest one.
fn coalesce_requests(pending: Vec<Request>, focus: &DetailFocus) -> Vec<Request> {
    let mut refresh = None;
    let mut business_news = None;
    let mut preview = None;
    let mut series = None;
    let mut symbol_news = None;
    for (index, request) in pending.into_iter().enumerate() {
        match &request {
            Request::Refresh(_) => refresh = Some((index, request)),
            Request::Preview(symbol) => {
                if focus.matches_symbol(symbol) {
                    preview = Some((index, request));
                }
            }
            Request::Series(symbol, range) => {
                if focus.matches_series(symbol, *range) {
                    series = Some((index, request));
                }
            }
            Request::News { symbol, .. } if symbol.is_empty() => {
                business_news = Some((index, request));
            }
            Request::News { symbol, .. } => {
                if focus.matches_symbol(symbol) {
                    symbol_news = Some((index, request));
                }
            }
        }
    }
    // A refresh that includes the selected symbol already fetches its
    // snapshot and stats, and its completion requests a fresh Series for the
    // live ranges (1D/1W), so Preview/Series in the same batch would duplicate
    // that work. Longer ranges are NOT re-requested by a refresh, so their
    // queued Series is kept. A refresh queued before the selection moved on
    // does not include it, so those detail requests are kept too.
    if let Some((_, Request::Refresh(symbols))) = &refresh {
        if is_watchlist_symbol(symbols, &focus.symbol) {
            preview = None;
            if matches!(focus.range, ChartRange::D1 | ChartRange::W1) {
                series = None;
            }
        }
    }
    // Chart work goes first so a stats or news fetch can never delay the
    // chart for the latest selection; stats follow before news.
    let mut kept: Vec<(u8, usize, Request)> = [
        refresh.map(|(i, r)| (0, i, r)),
        series.map(|(i, r)| (1, i, r)),
        preview.map(|(i, r)| (2, i, r)),
        symbol_news.map(|(i, r)| (3, i, r)),
        business_news.map(|(i, r)| (3, i, r)),
    ]
    .into_iter()
    .flatten()
    .collect();
    kept.sort_by_key(|(rank, index, _)| (*rank, *index));
    kept.into_iter().map(|(_, _, request)| request).collect()
}

/// Exchange UTC offset for chart labels: prefer the chart response metadata,
/// then the cached quote's offset, before falling back to UTC.
fn series_display_offset(series_offset: Option<i32>, quote_offset: Option<i32>) -> i32 {
    series_offset.or(quote_offset).unwrap_or(0)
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
    /// Real byline from article metadata when the existing head fetch found
    /// one; never synthesized from the publisher or title.
    author: Option<String>,
    url: String,
    image_url: Option<String>,
    image_path: Option<PathBuf>,
    /// Row in the feed/page model this item applies to. Thumbnail batches
    /// sent later (lazy loading past the first batch) keep their original
    /// indices instead of restarting at zero.
    model_index: usize,
}

/// Thumbnail download job handed to the dedicated thumbnail worker, so slow
/// image hosts never block quote refreshes on the main worker. Feed jobs
/// (ticker feed by symbol, or the Business News feed with an empty symbol)
/// resolve missing artwork and then update the matching feed in place; saved
/// jobs resolve artwork for the Saved Stories rows in bounded batches.
/// `order` is a shared monotonic sequence so the worker can serve the latest
/// work first; `Saved.seq` is the page generation that retires stale jobs.
enum ThumbJob {
    Feed {
        order: u64,
        symbol: String,
        /// Published feed generation this batch belongs to. Lazy batches of
        /// the same feed share it; a newer feed refresh gets a newer one.
        generation: u64,
        items: Vec<NewsPrepared>,
    },
    Saved {
        seq: u64,
        order: u64,
        items: Vec<NewsPrepared>,
    },
}

/// Bounded concurrency for artwork/metadata work of one job order.
const THUMB_CONCURRENCY: usize = 3;
/// Pending lazy artwork rows after the initial batch of one published feed.
/// A generation identifies a feed refresh, while `items` holds the remaining
/// rows with their original model indices (sorted by model index).
struct PendingFeed {
    generation: u64,
    total_rows: usize,
    /// Lazy rows that have not been handed to the thumbnail worker yet,
    /// sorted by their original model index.
    items: VecDeque<NewsPrepared>,
}

/// One batch of lazy feed rows selected by viewport scheduling. The callback
/// assigns its execution order before sending the `ThumbJob`.
struct ScheduledFeedBatch {
    symbol: String,
    generation: u64,
    items: Vec<NewsPrepared>,
}

/// Ownership and lazy-batch state per feed key (`""` is Business News, a
/// non-empty key is the ticker feed for that symbol). Each published feed has
/// its own generation and pending rows, so stale responses/viewport callbacks
/// cannot overwrite or consume another feed's pending work.
#[derive(Default)]
struct FeedArtworkState {
    feeds: HashMap<String, PendingFeed>,
}

impl FeedArtworkState {
    fn publish_feed(
        &mut self,
        symbol: &str,
        generation: u64,
        total_rows: usize,
        pending: Vec<NewsPrepared>,
    ) {
        if symbol.is_empty() {
            self.feeds.remove(symbol);
        } else {
            // Only the selected ticker feed keeps lazy rows in memory; the
            // Business feed ("" key) may stay pending while browsing a ticker.
            self.feeds.retain(|key, _| key.is_empty() || key == symbol);
        }
        self.feeds.insert(
            symbol.to_owned(),
            PendingFeed {
                generation,
                total_rows,
                items: pending.into(),
            },
        );
    }

    fn current_generation(&self, symbol: &str) -> Option<u64> {
        self.feeds.get(symbol).map(|feed| feed.generation)
    }

    fn is_current(&self, symbol: &str, generation: u64) -> bool {
        self.current_generation(symbol) == Some(generation)
    }

    /// Retire lazy rows for ticker feeds other than `keep` (the Business feed
    /// is a separate owner and is preserved).
    fn retire_ticker_except(&mut self, keep: &str) {
        self.feeds.retain(|key, _| {
            key.is_empty() || (!keep.is_empty() && key == keep)
        });
    }

    /// Retire the Business feed's lazy rows when leaving/reopening that page.
    fn retire_business(&mut self) {
        self.feeds.remove("");
    }

    /// Return lazy thumbnail batches for stories visible in the reported
    /// model-index range (plus lookahead). Batches are filled to `batch_size`
    /// from the earliest pending row in view, without touching pending rows
    /// skipped by a jump; rows above/below the viewport stay lazy until the
    /// viewport reaches them. Other feeds' pending rows are never touched.
    fn take_for_viewport(
        &mut self,
        symbol: &str,
        first_visible: usize,
        last_visible: usize,
        batch_size: usize,
    ) -> Vec<ScheduledFeedBatch> {
        let Some(feed) = self.feeds.get_mut(symbol) else {
            return Vec::new();
        };
        if batch_size == 0 || feed.total_rows == 0 || feed.items.is_empty() {
            return Vec::new();
        }
        // A report from a scroll position of a longer previous feed is stale
        // for this generation; let the new model's own report drive it.
        if first_visible >= feed.total_rows {
            return Vec::new();
        }
        let first = first_visible;
        let last = last_visible
            .max(first_visible)
            .min(feed.total_rows - 1)
            .saturating_add(THUMB_VIEWPORT_AHEAD)
            .min(feed.total_rows - 1);
        let mut batches = Vec::new();
        // Pending rows are sorted by model index. Find the first one at or
        // below the visible range so a jump does not drain rows that were
        // skipped above it.
        while let Some(start_pos) = feed
            .items
            .iter()
            .position(|item| item.model_index >= first)
        {
            let start_index = feed.items[start_pos].model_index;
            if start_index > last {
                break;
            }
            // Fill one bounded batch from contiguous model indices starting
            // at the first visible pending row (including nearby lookahead).
            let window_end = start_index
                .saturating_add(batch_size - 1)
                .min(feed.total_rows - 1);
            let mut end_pos = start_pos + 1;
            while end_pos < feed.items.len()
                && end_pos - start_pos < batch_size
                && feed.items[end_pos].model_index <= window_end
            {
                end_pos += 1;
            }
            let items: Vec<NewsPrepared> = feed.items.drain(start_pos..end_pos).collect();
            batches.push(ScheduledFeedBatch {
                symbol: symbol.to_owned(),
                generation: feed.generation,
                items,
            });
        }
        batches
    }
}

/// Stories whose artwork is resolved up front per feed load; the rest are
/// queued in batches as the user scrolls near the bottom, so a 30-story
/// feed does not fetch/decode every image before it is seen.
const THUMB_BATCH: usize = 12;
/// Extra story rows requested ahead of the last visible row so the next lazy
/// artwork batch starts before a story scrolls into view.
const THUMB_VIEWPORT_AHEAD: usize = 4;
/// Fixed artwork worker pool. The extra slot beyond `THUMB_CONCURRENCY` is
/// reserved for newer work: when the user switches symbols, the newest ticker
/// job can start while an older job's blocking requests are still returning.
const THUMB_WORKERS: usize = THUMB_CONCURRENCY + 1;
/// Article-URL -> resolved image-URL index shared with save/open handlers.
const STORY_IMAGE_CAP: usize = 512;
/// Per-worker cache of article metadata so feed refreshes do not refetch HTML.
const THUMB_META_CAP: usize = 256;
const THUMB_MISS_TTL: Duration = Duration::from_secs(120);

/// Shared handles used by the saved-page callbacks to enqueue bounded
/// artwork loads and retire stale ones when the page is left. `focus` also
/// carries the visible news page so feed jobs can stop between item fetches
/// once the user leaves the page; `order_seq` numbers jobs across kinds.
#[derive(Clone)]
struct NewsUi {
    thumb_tx: Sender<ThumbJob>,
    story_images: Shared<StoryImageIndex>,
    saved_seq: Arc<AtomicU64>,
    order_seq: Arc<AtomicU64>,
    focus: Shared<DetailFocus>,
    feed_art: Shared<FeedArtworkState>,
}

/// Bounded article-URL -> image-URL map. Used when a story is saved or opened
/// so the saved row can persist the resolved artwork URL, and persisted to a
/// small JSON index so artwork URLs survive restarts.
#[derive(Default)]
struct StoryImageIndex {
    images: HashMap<String, String>,
    authors: HashMap<String, String>,
    order: VecDeque<String>,
}

impl StoryImageIndex {
    /// Insert or refresh a mapping. Returns whether the stored URL changed.
    fn insert(&mut self, article_url: &str, image_url: &str) -> bool {
        let key = article_url.trim();
        let image = image_url.trim();
        if key.is_empty() || image.is_empty() {
            return false;
        }
        let changed = self.images.get(key).map(String::as_str) != Some(image);
        self.order.retain(|existing| existing != key);
        self.order.push_back(key.to_owned());
        self.images.insert(key.to_owned(), image.to_owned());
        while self.images.len() > STORY_IMAGE_CAP {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.images.remove(&oldest);
            self.authors.remove(&oldest);
        }
        changed
    }

    fn get(&self, article_url: &str) -> Option<String> {
        self.images.get(article_url.trim()).cloned()
    }

    /// Remember a real byline for the current process so saving a story can
    /// persist it; bounded alongside the image index.
    fn insert_author(&mut self, article_url: &str, author: &str) {
        let key = article_url.trim();
        let author = author.trim();
        if key.is_empty() || author.is_empty() {
            return;
        }
        if self.authors.len() >= STORY_IMAGE_CAP && !self.authors.contains_key(key) {
            if let Some(oldest) = self.order.front() {
                self.authors.remove(oldest);
            }
        }
        self.authors.insert(key.to_owned(), author.to_owned());
    }

    fn get_author(&self, article_url: &str) -> Option<String> {
        self.authors.get(article_url.trim()).cloned()
    }

    /// Entries oldest-first, bounded, for persistence.
    fn snapshot(&self) -> Vec<(String, String)> {
        self.order
            .iter()
            .filter_map(|key| self.images.get(key).map(|image| (key.clone(), image.clone())))
            .collect()
    }

    /// Rebuild from persisted entries (oldest-first); the cap keeps the newest.
    fn from_entries(entries: Vec<(String, String)>) -> Self {
        let mut index = Self::default();
        for (article, image) in entries {
            index.insert(&article, &image);
        }
        index
    }
}

/// Drop jobs superseded by a newer generation of the same stream (newer feed
/// refresh for a symbol, or newer Saved Stories generation) and serve the
/// newest work first. Jobs from the same feed generation are kept together so
/// disjoint lazy batches preserve their rows; the scheduler still drops
/// overlapping queued rows in favor of the newer batch.
fn coalesce_thumb_jobs(jobs: Vec<ThumbJob>) -> Vec<ThumbJob> {
    let mut latest_feed: HashMap<String, u64> = HashMap::new();
    let mut latest_saved = 0u64;
    for job in &jobs {
        match job {
            ThumbJob::Feed {
                symbol, generation, ..
            } => {
                let slot = latest_feed.entry(symbol.clone()).or_default();
                *slot = (*slot).max(*generation);
            }
            ThumbJob::Saved { seq, .. } => {
                latest_saved = latest_saved.max(*seq);
            }
        }
    }
    let mut batch: Vec<ThumbJob> = jobs
        .into_iter()
        .filter(|job| match job {
            ThumbJob::Feed {
                symbol, generation, ..
            } => latest_feed.get(symbol) == Some(generation),
            ThumbJob::Saved { seq, .. } => *seq == latest_saved,
        })
        .collect();
    batch.sort_by_key(|job| std::cmp::Reverse(job.order()));
    batch
}

impl ThumbJob {
    fn order(&self) -> u64 {
        match self {
            ThumbJob::Feed { order, .. } | ThumbJob::Saved { order, .. } => *order,
        }
    }

    /// Split one job into schedulable item tasks. Rows seeded from disk cache
    /// (already carrying `image_path`) are not queued.
    fn into_tasks(self) -> Vec<ThumbTask> {
        match self {
            ThumbJob::Feed {
                order,
                symbol,
                generation,
                items,
            } => items
                .into_iter()
                .filter(|item| item.image_path.is_none())
                .map(|item| ThumbTask {
                    order,
                    kind: ThumbTaskKind::Feed {
                        symbol: symbol.clone(),
                        generation,
                    },
                    index: item.model_index,
                    item,
                })
                .collect(),
            ThumbJob::Saved { seq, order, items } => items
                .into_iter()
                .filter(|item| item.image_path.is_none())
                .map(|item| ThumbTask {
                    order,
                    kind: ThumbTaskKind::Saved { seq },
                    index: item.model_index,
                    item,
                })
                .collect(),
        }
    }
}

/// Whether a feed job is still relevant to the visible detail pane: the
/// Business feed only while page 1 is showing, a ticker feed while its symbol
/// is the selected focus (the ticker feed model is kept for return from the
/// full-page feeds).
fn thumb_feed_relevant(focus: &DetailFocus, symbol: &str) -> bool {
    if symbol.is_empty() {
        focus.page == 1
    } else {
        focus.matches_symbol(symbol)
    }
}

/// One item of thumbnail work, schedulable independently of the rest of its
/// job so a newer job never waits for a whole older job to finish. `index` is
/// the row in the feed/page model the result applies to.
struct ThumbTask {
    order: u64,
    kind: ThumbTaskKind,
    index: usize,
    item: NewsPrepared,
}

/// Which feed/page a thumbnail task belongs to (also its superseding key).
/// Feed generations distinguish a lazy batch of the current feed (disjoint
/// rows are preserved) from a stale refresh of the same symbol (superseded).
#[derive(Clone, Debug)]
enum ThumbTaskKind {
    /// Ticker feed for `symbol`, or the Business News feed for `""`.
    Feed { symbol: String, generation: u64 },
    /// Saved Stories page generation `seq`.
    Saved { seq: u64 },
}

impl ThumbTaskKind {
    /// Tasks for the same stream can supersede one another when queued.
    fn same_stream(&self, other: &Self) -> bool {
        match (self, other) {
            (
                ThumbTaskKind::Feed { symbol: a, .. },
                ThumbTaskKind::Feed { symbol: b, .. },
            ) => a == b,
            (ThumbTaskKind::Saved { .. }, ThumbTaskKind::Saved { .. }) => true,
            _ => false,
        }
    }

    /// Whether `self` (at `order`/`index`) supersedes an already queued task.
    /// A newer feed generation (or Saved generation) retires every queued row
    /// from the old generation; within one generation only the same row is
    /// replaced so disjoint lazy batches of a feed never cancel each other.
    fn supersedes(&self, order: u64, index: usize, older: &ThumbTask) -> bool {
        if !self.same_stream(&older.kind) {
            return false;
        }
        match (self, &older.kind) {
            (
                ThumbTaskKind::Feed { generation: new_gen, .. },
                ThumbTaskKind::Feed { generation: old_gen, .. },
            ) => {
                if new_gen != old_gen {
                    new_gen > old_gen
                } else {
                    older.index == index && older.order <= order
                }
            }
            (ThumbTaskKind::Saved { seq: new_seq }, ThumbTaskKind::Saved { seq: old_seq }) => {
                if new_seq != old_seq {
                    new_seq > old_seq
                } else {
                    older.index == index && older.order <= order
                }
            }
            _ => false,
        }
    }
}

/// Deterministic-ish priority for a thumbnail task at execution time. This is
/// re-checked before every network attempt (but cannot interrupt a request
/// that is already in flight).
fn thumb_task_relevant(
    kind: &ThumbTaskKind,
    focus: &DetailFocus,
    saved_current: u64,
    feed_art: &FeedArtworkState,
) -> bool {
    match kind {
        ThumbTaskKind::Feed { symbol, generation } => {
            feed_art.is_current(symbol, *generation) && thumb_feed_relevant(focus, symbol)
        }
        ThumbTaskKind::Saved { seq } => *seq == saved_current && focus.page == 2,
    }
}

/// Global item scheduler for the fixed thumbnail worker pool.
///
/// Tasks are served newest `order` first (the ticker the user just switched
/// to), and at most `THUMB_CONCURRENCY` tasks of one order run at a time.
/// With `THUMB_WORKERS = THUMB_CONCURRENCY + 1` threads, one worker is always
/// free to start the latest job even while an older job's blocking requests
/// are still occupying the rest. No new threads or requests are created per
/// switch; queued work for an older job order is skipped by the relevance
/// check when a worker picks it up.
#[derive(Default)]
struct ThumbScheduler {
    queue: Vec<ThumbTask>,
    active: HashMap<u64, usize>,
}

impl ThumbScheduler {
    /// Queue one task. Older queued (not yet started) tasks are dropped only
    /// when superseded: a newer generation retires the same stream's older
    /// queued rows, while within one generation just the replaced row is
    /// dropped. Disjoint batches of the same feed therefore all stay queued.
    fn enqueue(&mut self, task: ThumbTask) {
        let order = task.order;
        let index = task.index;
        let kind = task.kind.clone();
        self.queue
            .retain(|queued| !kind.supersedes(order, index, queued));
        self.queue.push(task);
    }

    /// Take the newest task that may start now, or None when the queue is
    /// empty or only tasks of saturated orders remain.
    fn take_next(&mut self) -> Option<ThumbTask> {
        let index = self
            .queue
            .iter()
            .enumerate()
            .filter(|(_, task)| {
                self.active.get(&task.order).copied().unwrap_or(0) < THUMB_CONCURRENCY
            })
            .max_by_key(|(_, task)| task.order)
            .map(|(index, _)| index)?;
        let task = self.queue.remove(index);
        *self.active.entry(task.order).or_insert(0) += 1;
        Some(task)
    }

    /// A taken task finished or was skipped. Returns whether all work is done
    /// (used to persist the resolved image index once per burst).
    fn finish(&mut self, order: u64) -> bool {
        if let Some(count) = self.active.get_mut(&order) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.active.remove(&order);
            }
        }
        self.queue.is_empty() && self.active.is_empty()
    }
}

/// Bounded article metadata cache on the thumbnail worker. Stores hits and
/// misses (`None`) so repeated refreshes of the same headlines skip HTML.
#[derive(Debug, Clone, Default, PartialEq)]
struct ThumbMeta {
    image: Option<String>,
    author: Option<String>,
}

impl ThumbMeta {
    fn is_miss(&self) -> bool {
        self.image.is_none() && self.author.is_none()
    }
}

#[derive(Default)]
struct ThumbMetaCache {
    entries: HashMap<String, (ThumbMeta, Instant)>,
    order: VecDeque<String>,
}

impl ThumbMetaCache {
    /// `None` = not looked up yet (or an expired miss); otherwise the cached
    /// artwork URL and/or real byline.
    fn get(&self, article_url: &str) -> Option<ThumbMeta> {
        let (meta, checked) = self.entries.get(article_url)?;
        (!meta.is_miss() || checked.elapsed() < THUMB_MISS_TTL).then(|| meta.clone())
    }

    fn insert(&mut self, article_url: &str, image: Option<String>, author: Option<String>) {
        let key = article_url.trim().to_owned();
        if key.is_empty() {
            return;
        }
        self.order.retain(|existing| existing != &key);
        self.order.push_back(key.clone());
        self.entries.insert(key, (ThumbMeta { image, author }, Instant::now()));
        while self.entries.len() > THUMB_META_CAP {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

/// Resolve one story's artwork URL using the metadata cache, then fetch and
/// normalize its thumbnail. Updates `image_url` on the prepared item and the
/// shared story-image index (so later saves persist the URL).
///
/// `alive` is re-checked between attempts (before each image download and
/// before the article metadata request). It cannot interrupt a request already
/// in flight, but once it reports the task is stale the remaining attempts are
/// skipped, no miss is cached, and the resolved mapping is not recorded.
/// Returns whether the shared story-image index changed.
fn fill_story_thumb(
    client: &reqwest::blocking::Client,
    cache: &news::ThumbCache,
    meta: &Shared<ThumbMetaCache>,
    story_images: &Shared<StoryImageIndex>,
    item: &mut NewsPrepared,
    alive: &dyn Fn() -> bool,
) -> bool {
    if !alive() {
        return false;
    }
    let feed_image = item
        .image_url
        .as_deref()
        .map(str::trim)
        .filter(|url| news::is_usable_image_url(url))
        .map(news::preferred_image_url);
    let cached = meta.lock().unwrap().get(&item.url);
    if item.author.is_none() {
        if let Some(author) = cached.as_ref().and_then(|m| m.author.clone()) {
            story_images.lock().unwrap().insert_author(&item.url, &author);
            item.author = Some(author);
        }
    }
    let cached_miss = cached.as_ref().is_some_and(ThumbMeta::is_miss);
    let remembered = story_images.lock().unwrap().get(&item.url);
    let mut attempted = Vec::new();
    let aborted = std::cell::Cell::new(false);
    let mut download = |url: String| {
        if aborted.get() || attempted.contains(&url) {
            return None;
        }
        if !alive() {
            aborted.set(true);
            return None;
        }
        let path = news::fetch_thumb(client, cache, &url);
        attempted.push(url.clone());
        if !alive() {
            aborted.set(true);
            return None;
        }
        path.map(|path| (url, path))
    };
    let mut artwork = cached
        .as_ref()
        .and_then(|m| m.image.clone())
        .into_iter()
        .chain(remembered)
        .chain(feed_image)
        .find_map(&mut download);
    if artwork.is_none() && !aborted.get() && !cached_miss && alive() {
        // Reuse the existing single head fetch for both artwork candidates and
        // a real byline; no extra request is made for the author.
        let metadata = news::article_metadata(client, &item.url);
        if let Some(author) = metadata.author.as_deref() {
            story_images.lock().unwrap().insert_author(&item.url, author);
            item.author = Some(author.to_owned());
        }
        artwork = metadata.image_urls.into_iter().find_map(&mut download);
    }
    if aborted.get() || !alive() {
        // Stale: leave the item unresolved for the next look at this feed and
        // do not poison the metadata cache with a cancellation miss.
        return false;
    }
    if let Some((url, path)) = artwork {
        let changed = story_images.lock().unwrap().insert(&item.url, &url);
        meta.lock()
            .unwrap()
            .insert(&item.url, Some(url.clone()), item.author.clone());
        item.image_url = Some(url);
        item.image_path = Some(path);
        changed
    } else {
        if !cached_miss {
            meta.lock()
                .unwrap()
                .insert(&item.url, None, item.author.clone());
        }
        item.image_url = None;
        item.image_path = None;
        false
    }
}

/// Execute one scheduled thumbnail task on a worker thread. Ends early when
/// the task is no longer relevant (focus/page changed); an in-flight request
/// already started runs to completion but its result is applied only behind
/// the UI-thread guards, and no further attempts are made for the task.
struct ThumbTaskRunner<'a> {
    client: &'a reqwest::blocking::Client,
    cache: &'a news::ThumbCache,
    meta: &'a Shared<ThumbMetaCache>,
    story_images: &'a Shared<StoryImageIndex>,
    thumb_focus: &'a Shared<DetailFocus>,
    saved_seq: &'a Arc<AtomicU64>,
    feed_art: &'a Shared<FeedArtworkState>,
    dirty: &'a Arc<AtomicBool>,
    weak: &'a slint::Weak<MainWindow>,
}

impl ThumbTaskRunner<'_> {
    fn run(&self, task: ThumbTask) {
        let ThumbTask {
            kind, index, mut item, ..
        } = task;
        let alive = || {
            let focus = self.thumb_focus.lock().unwrap().clone();
            let art = self.feed_art.lock().unwrap();
            thumb_task_relevant(&kind, &focus, self.saved_seq.load(Ordering::SeqCst), &art)
        };
        if !alive() {
            return;
        }
        if fill_story_thumb(
            self.client,
            self.cache,
            self.meta,
            self.story_images,
            &mut item,
            &alive,
        ) {
            self.dirty.store(true, Ordering::Relaxed);
        }
        if (item.image_path.is_none() && item.author.is_none()) || !alive() {
            return;
        }
        let weak = self.weak.clone();
        let kind_ui = kind.clone();
        let saved_ui = self.saved_seq.clone();
        let feed_art_ui = self.feed_art.clone();
        let _ = invoke_from_event_loop(move || {
            let Some(app) = weak.upgrade() else { return };
            match kind_ui {
                ThumbTaskKind::Feed { symbol, generation } => {
                    if !feed_art_ui.lock().unwrap().is_current(&symbol, generation) {
                        return;
                    }
                    if symbol.is_empty() {
                        if app.get_news_page() == 1 {
                            apply_story_thumb(&app.get_page_news(), index, &item);
                        }
                    } else if app.get_selected_symbol() == symbol.as_str() {
                        apply_story_thumb(&app.get_detail_news(), index, &item);
                    }
                }
                ThumbTaskKind::Saved { seq } => {
                    if saved_ui.load(Ordering::SeqCst) == seq && app.get_news_page() == 2 {
                        apply_story_thumb(&app.get_page_news(), index, &item);
                    }
                }
            }
        });
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Bounded caches
// ---------------------------------------------------------------------------

fn is_protected(protected: &[String], symbol: &str) -> bool {
    protected
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(symbol))
}

/// Symbols a cache must never evict: the selection plus the current
/// watchlist. Read the store before locking any cache to keep lock order.
fn protected_symbols(store: &Shared<WatchlistStore>, selected: &str) -> Vec<String> {
    let mut symbols = store.lock().unwrap().current().symbols.clone();
    let selected = selected.trim();
    if !selected.is_empty() && !is_watchlist_symbol(&symbols, selected) {
        symbols.push(selected.to_owned());
    }
    symbols
}

/// Snapshot map with a bounded eviction order. Reads go through `Deref` to the
/// plain map so helpers keep their `&HashMap` signatures; inserts record
/// recency (a re-inserted symbol moves to the back).
#[derive(Default)]
struct SnapshotCache {
    map: HashMap<String, QuoteSnapshot>,
    /// Oldest first. Approximates LRU: every network result re-inserts.
    order: VecDeque<String>,
}

impl SnapshotCache {
    fn insert(&mut self, symbol: String, quote: QuoteSnapshot) {
        self.order.retain(|cached| cached != &symbol);
        self.order.push_back(symbol.clone());
        self.map.insert(symbol, quote);
    }

    fn get(&self, symbol: &str) -> Option<&QuoteSnapshot> {
        self.map.get(symbol)
    }

    fn get_mut(&mut self, symbol: &str) -> Option<&mut QuoteSnapshot> {
        self.map.get_mut(symbol)
    }

    fn contains_key(&self, symbol: &str) -> bool {
        self.map.contains_key(symbol)
    }

    fn to_map(&self) -> HashMap<String, QuoteSnapshot> {
        self.map.clone()
    }

    /// Drop the oldest entries until at most `cap` remain. Protected symbols
    /// are never evicted; when only protected ones are left the map may stay
    /// above the cap.
    fn prune(&mut self, cap: usize, protected: impl Fn(&str) -> bool) {
        while self.map.len() > cap {
            let Some(index) = self.order.iter().position(|symbol| !protected(symbol)) else {
                break;
            };
            if let Some(symbol) = self.order.remove(index) {
                self.map.remove(&symbol);
            }
        }
    }
}

impl Deref for SnapshotCache {
    type Target = HashMap<String, QuoteSnapshot>;

    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

/// One cached stats row with the timestamps for the TTL and LRU policies.
struct StatsEntry {
    stats: crate::data::quote::QuoteStats,
    fetched: Instant,
    last_used: Instant,
}

/// Quote-stats map with a short freshness TTL and a bounded LRU cap. Display
/// reads may show stale entries; only `get_fresh` gates refetching.
#[derive(Default)]
struct StatsCache {
    entries: HashMap<String, StatsEntry>,
}

impl StatsCache {
    fn get(&mut self, symbol: &str, now: Instant) -> Option<&crate::data::quote::QuoteStats> {
        let entry = self.entries.get_mut(symbol)?;
        entry.last_used = now;
        Some(&entry.stats)
    }

    /// Cached stats only when younger than [`STATS_TTL`].
    fn get_fresh(
        &mut self,
        symbol: &str,
        now: Instant,
    ) -> Option<&crate::data::quote::QuoteStats> {
        let fresh = self
            .entries
            .get(symbol)
            .is_some_and(|entry| now.saturating_duration_since(entry.fetched) < STATS_TTL);
        if fresh {
            self.get(symbol, now)
        } else {
            None
        }
    }

    fn insert(&mut self, key: &str, stats: crate::data::quote::QuoteStats, now: Instant) {
        self.entries.insert(
            key.to_owned(),
            StatsEntry {
                stats,
                fetched: now,
                last_used: now,
            },
        );
    }

    /// Drop least-recently-used entries above the cap, never protected ones.
    fn prune(&mut self, cap: usize, protected: impl Fn(&str) -> bool) {
        while self.entries.len() > cap {
            let victim = self
                .entries
                .iter()
                .filter(|(symbol, _)| !protected(symbol))
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(symbol, _)| symbol.clone());
            match victim {
                Some(symbol) => {
                    self.entries.remove(&symbol);
                }
                None => break,
            }
        }
    }
}

/// Worker-local headline cache: keyed by symbol (`""` = Business News) and
/// expired on read. Failures come back as empty feeds and are never stored.
#[derive(Default)]
struct NewsCache {
    entries: HashMap<String, (Vec<news::NewsItem>, Instant)>,
}

impl NewsCache {
    fn get(&mut self, key: &str, now: Instant) -> Option<Vec<news::NewsItem>> {
        self.entries
            .retain(|_, (_, fetched)| now.saturating_duration_since(*fetched) < NEWS_TTL);
        self.entries.get(key).map(|(items, _)| items.clone())
    }

    fn insert(&mut self, key: &str, items: &[news::NewsItem], now: Instant) {
        if items.is_empty() {
            return;
        }
        self.entries.insert(key.to_owned(), (items.to_vec(), now));
    }

    fn remove(&mut self, key: &str) {
        self.entries.remove(key);
    }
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
    symbols: &[String],
    snapshots: &HashMap<String, QuoteSnapshot>,
    mode: ChangeMode,
    sort: SortState,
) -> Vec<RowPrepared> {
    sort_symbols(symbols, sort, snapshots)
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
    /// Formatted signed absolute move from the period's previous close to the
    /// last candle (empty on 1D, where the quote's daily change rules).
    period_change: String,
    /// `None` when the period move is unavailable (single/empty series); the
    /// chart then keeps the regular-session trend.
    period_gain: Option<bool>,
    /// The real previous regular close mapped into the path's inverted
    /// 0..100 viewbox Y. `None` means unknown or outside the visible scale.
    baseline_y: Option<f32>,
    /// Highest and lowest price in the selected period (bar highs/lows when
    /// reported, else closes), for the stats grid.
    range_high: Option<f64>,
    range_low: Option<f64>,
}

/// Context needed for the chart, read from the live quote snapshot on the
/// worker: exchange UTC offset for labels and the previous REGULAR close for
/// the 1D dotted baseline. A missing/zero/non-finite close becomes `None`.
fn series_context(
    snapshots: &Shared<SnapshotCache>,
    symbol: &str,
) -> (Option<i32>, Option<f64>) {
    let map = snapshots.lock().unwrap();
    map.get(symbol)
        .map(|q| {
            let prev = q.regular_prev_close;
            (
                Some(q.gmtoffset_sec),
                prev.is_finite().then_some(prev).filter(|p| *p > 0.0),
            )
        })
        .unwrap_or((None, None))
}

/// Map a real previous close into the same padded bounds as `path_commands`
/// (inverted Y: 0 = plot top, 100 = plot bottom). Return `None` when the
/// price is unknown or falls outside the visible scale, so the UI omits the
/// dotted baseline instead of drawing a fake one at the bottom edge.
fn previous_close_y(prices: &[f64], prev_close: Option<f64>) -> Option<f32> {
    let prev = prev_close?;
    if !prev.is_finite() || prev <= 0.0 || prices.is_empty() {
        return None;
    }
    let (low, high) = padded_bounds(prices, DETAIL_TOP_PADDING)?;
    if prev < low || prev > high || high <= low {
        return None;
    }
    let y = 100.0 * (high - prev) / (high - low);
    // Match path_commands' 2-decimal coordinates so the dots align with the
    // drawn line when the previous close equals one of its points.
    let y = (y * 100.0).round() / 100.0;
    (0.0..=100.0).contains(&y).then_some(y as f32)
}

/// Chart trend: 1D follows the quote's regular-session move; longer ranges
/// follow the selected period, falling back to the quote when unavailable.
fn chart_gain(range: ChartRange, period_gain: Option<bool>, regular_gain: bool) -> bool {
    if range == ChartRange::D1 {
        regular_gain
    } else {
        period_gain.unwrap_or(regular_gain)
    }
}

fn prepare_series(
    series: &types::Series,
    offset_sec: i32,
    prev_close: Option<f64>,
) -> SeriesPrepared {
    let prices: Vec<f64> = series.candles.iter().map(|c| c.price).collect();
    // Period move is computed from the selected series, never from the
    // quote's daily change. The baseline is Yahoo's chartPreviousClose (the
    // close before the range's first bar), falling back to the first candle
    // close when the payload did not report one. The header replaces its
    // quote-row change with this absolute move for multi-day ranges; the
    // extended-hours line stays separate below the header.
    let (period_change, period_gain) = if prices.is_empty() || series.range == ChartRange::D1 {
        (String::new(), None)
    } else {
        let baseline = series
            .chart_previous_close
            .filter(|p| p.is_finite() && *p > 0.0)
            .or_else(|| prices.first().copied());
        match (baseline, prices.last().copied()) {
            (Some(start), Some(end)) if start.is_finite() && end.is_finite() => {
                let movement = end - start;
                if movement.is_finite() {
                    (
                        session::format_change_abs(movement, ""),
                        Some(movement > 0.0),
                    )
                } else {
                    (String::new(), None)
                }
            }
            _ => (String::new(), None),
        }
    };
    let baseline_y = if series.range == ChartRange::D1 {
        previous_close_y(&prices, prev_close)
    } else {
        None
    };
    // Hover labels: legacy full readout plus the FW2-B two-line split
    // (bold date line / blue price line).
    let hover_dates: Vec<String> = series
        .candles
        .iter()
        .map(|c| {
            session::format_hover(
                c.t_ms,
                series.range,
                display_offset(series.range, c.t_ms, offset_sec),
            )
        })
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
                // Square root keeps ordinary bars visible next to one huge
                // outlier (linear scaling flattened almost the whole band).
                c.volume
                    .map(|v| if vmax > 0.0 { (v / vmax).sqrt() as f32 } else { 0.0 })
                    .unwrap_or(0.0)
            })
            .collect()
    };
    // Period extremes use each bar's true high/low when reported, falling
    // back to its close. (D1 stats keep the quote's authoritative day range.)
    let (range_high, range_low) = series.candles.iter().fold(
        (None::<f64>, None::<f64>),
        |(high, low), candle| {
            let bar_high = candle.high.filter(|v| v.is_finite()).unwrap_or(candle.price);
            let bar_low = candle.low.filter(|v| v.is_finite()).unwrap_or(candle.price);
            if !bar_high.is_finite() || !bar_low.is_finite() {
                return (high, low);
            }
            (
                Some(high.map_or(bar_high, |h| h.max(bar_high))),
                Some(low.map_or(bar_low, |l| l.min(bar_low))),
            )
        },
    );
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
        period_change,
        period_gain,
        baseline_y,
        range_high,
        range_low,
    }
}

/// Up to 5 x-axis tick labels, left->right, evenly spaced over the candles.
/// Intraday labels follow the viewer's clock (6:30 AM in Pacific for a 9:30 AM
/// Eastern open); daily-and-up labels keep the exchange's trading date.
fn display_offset(range: ChartRange, t_ms: i64, exchange_offset_sec: i32) -> i32 {
    if matches!(range, ChartRange::D1 | ChartRange::W1 | ChartRange::M1) {
        session::viewer_offset_sec(t_ms)
    } else {
        exchange_offset_sec
    }
}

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
            let offset = display_offset(series.range, c.t_ms, offset_sec);
            let dt = chrono::TimeZone::timestamp_millis_opt(
                &chrono::FixedOffset::east_opt(offset.clamp(-86_400, 86_400))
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
    let rows: Vec<RowData> = prepared.into_iter().map(into_row_data).collect();
    let current = app.get_rows();
    if let Some(existing) = current.as_any().downcast_ref::<VecModel<RowData>>() {
        // Quote refreshes usually keep the same rows; updating them in place
        // avoids a model reset (and keeps the ListView's scroll position).
        if existing.row_count() == rows.len() {
            for (i, row) in rows.into_iter().enumerate() {
                existing.set_row_data(i, row);
            }
        } else {
            existing.set_vec(rows);
        }
    } else {
        app.set_rows(ModelRc::new(VecModel::from(rows)));
    }
    app.set_selected_index(selected_index);
}

fn set_search_results(app: &MainWindow, prepared: Vec<RowPrepared>) {
    let model: ModelRc<RowData> =
        ModelRc::new(VecModel::from(prepared.into_iter().map(into_row_data).collect::<Vec<_>>()));
    app.set_search_results(model);
}

fn search_rows(
    results: &[types::SearchResult],
    snapshots: &HashMap<String, QuoteSnapshot>,
    symbols: &[String],
) -> Vec<RowPrepared> {
    results
        .iter()
        .map(|r| {
            let mut row = placeholder_row(&r.symbol);
            row.name.clone_from(&r.name);
            row.exchange.clone_from(&r.exchange);
            row.price.clear();
            row.change.clear();
            row.added = symbols.iter().any(|s| s.eq_ignore_ascii_case(&r.symbol));
            if let Some(q) = snapshots.get(&r.symbol) {
                let display = session::row_display(q, ChangeMode::PriceChange);
                row.price = session::format_price(q.regular_price);
                row.change = display.change;
                row.gain = display.gain;
                row.currency.clone_from(&q.currency);
            }
            row
        })
        .collect()
}

fn local_search(
    query: &str,
    symbols: &[String],
    snapshots: &HashMap<String, QuoteSnapshot>,
) -> Vec<types::SearchResult> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut matches: Vec<_> = symbols
        .iter()
        .filter_map(|symbol| {
            let quote = snapshots.get(symbol);
            let ticker = symbol.to_lowercase();
            let name = quote.map_or("", |q| q.name.as_str());
            let rank = if ticker == query {
                0
            } else if ticker.starts_with(query) {
                1
            } else if ticker.contains(query) || name.to_lowercase().contains(query) {
                2
            } else {
                return None;
            };
            Some((rank, types::SearchResult {
                symbol: symbol.clone(),
                name: name.to_owned(),
                exchange: quote.map_or_else(String::new, |q| q.exchange.clone()),
                quote_type: String::new(),
            }))
        })
        .collect();
    matches.sort_by_key(|(rank, _)| *rank);
    matches.into_iter().take(8).map(|(_, result)| result).collect()
}

/// Muted publisher-tile palette (8 tones), indexed by `news::tile_index`.
const NEWS_TILE_COLORS: [(u8, u8, u8); news::TILE_PALETTE_LEN] = [
    (58, 74, 94),
    (74, 59, 92),
    (47, 90, 82),
    (92, 70, 53),
    (75, 85, 104),
    (90, 63, 74),
    (53, 86, 107),
    (78, 78, 54),
];

fn news_tile_color(publisher: &str) -> slint::Color {
    let index = news::tile_index(publisher).min(NEWS_TILE_COLORS.len() - 1);
    let (r, g, b) = NEWS_TILE_COLORS[index];
    slint::Color::from_rgb_u8(r, g, b)
}

/// Convert one prepared headline to the Slint model type. Runs on the UI
/// thread: `Image` is not `Send`, so thumbnails are decoded here from the
/// paths the thumbnail worker cached (always normalized 160px files; the
/// publisher tile is passed along as the pre-load/missing fallback).
/// Compose the card's meta line: relative time and real byline when present.
/// Never invents a missing half.
fn news_meta(published: &str, author: Option<&str>) -> String {
    let published = published.trim();
    let author = author.map(str::trim).filter(|a| !a.is_empty());
    match (published.is_empty(), author) {
        (true, None) => String::new(),
        (true, Some(author)) => author.to_owned(),
        (false, None) => published.to_owned(),
        (false, Some(author)) => format!("{published} · {author}"),
    }
}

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
        published: news_meta(&item.published, item.author.as_deref()).into(),
        url: item.url.as_str().into(),
        thumb,
        has_thumb,
        tile_initial: news::tile_initial(&item.publisher).as_str().into(),
        tile_color: news_tile_color(&item.publisher),
    }
}

fn apply_news(app: &MainWindow, items: &[NewsPrepared]) {
    let model: Vec<crate::NewsItem> = items.iter().map(into_news_item).collect();
    app.set_detail_news(ModelRc::new(VecModel::from(model)));
}

/// Update only artwork on the matching row, leaving newer text and scroll intact.
fn apply_story_thumb(current: &ModelRc<crate::NewsItem>, index: usize, item: &NewsPrepared) {
    let Some(mut row) = current.row_data(index) else {
        return;
    };
    if row.url.as_str() != item.url {
        return;
    }
    let mut changed = false;
    if !row.has_thumb {
        if let Some(image) = item
            .image_path
            .as_deref()
            .and_then(|path| slint::Image::load_from_path(path).ok())
        {
            row.thumb = image;
            row.has_thumb = true;
            changed = true;
        }
    }
    let meta = news_meta(&item.published, item.author.as_deref());
    if !meta.is_empty() && row.published.as_str() != meta {
        row.published = meta.into();
        changed = true;
    }
    if changed {
        current.set_row_data(index, row);
    }
}

/// Record resolved image URLs for the stories currently on screen so saving
/// or opening a story can attach/persist its artwork URL. Returns whether
/// the shared index changed (so the caller can persist it).
fn remember_news_images(story_images: &Shared<StoryImageIndex>, items: &[NewsPrepared]) {
    let mut index = story_images.lock().unwrap();
    for item in items {
        if !index.images.contains_key(item.url.trim()) {
            if let Some(image_url) = item.image_url.as_deref() {
                index.insert(&item.url, image_url);
            }
        }
        if let Some(author) = item.author.as_deref() {
            if index.get_author(&item.url).as_deref() != Some(author) {
                index.insert_author(&item.url, author);
            }
        }
    }
}

/// Seed already-known artwork on the first `THUMB_BATCH` rows of a prepared
/// feed before the text-first paint: prefer the already-resolved image URL
/// (persisted across launches), else the feed-native image URL, and attach
/// the cached 160px file when it is on disk. Later rows are seeded when
/// their thumbnail batch is queued on scroll. Returns whether any row in
/// the first batch still needs the thumbnail worker.
fn seed_feed_artwork(
    items: &mut [NewsPrepared],
    story_images: &Shared<StoryImageIndex>,
    cache: &news::ThumbCache,
) -> bool {
    for (index, item) in items.iter_mut().enumerate() {
        if index >= THUMB_BATCH {
            break;
        }
        if item.image_path.is_some() {
            continue;
        }
        let resolved = story_images.lock().unwrap().get(&item.url);
        let feed_url = item
            .image_url
            .as_deref()
            .map(str::trim)
            .filter(|url| news::is_usable_image_url(url))
            .map(news::preferred_image_url);
        if let Some((url, path)) = resolved.into_iter().chain(feed_url).find_map(|url| {
            news::cached_normalized_thumb(cache, &url).map(|path| (url, path))
        }) {
            item.image_url = Some(url);
            item.image_path = Some(path);
        }
    }
    items
        .iter()
        .take(THUMB_BATCH)
        .any(|item| item.image_path.is_none())
}

/// Persist the bounded article-to-image index (best effort, off the UI thread).
fn persist_story_images(story_images: &Shared<StoryImageIndex>, path: Option<&Path>) {
    let Some(path) = path else {
        return;
    };
    let entries = story_images.lock().unwrap().snapshot();
    if let Err(error) = news::save_article_images(path, &entries) {
        eprintln!("Couldn't save Stocks news artwork index: {error}");
    }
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
    app.set_detail_currency(q.currency.as_str().into());
    app.set_detail_change(display.change.into());
    app.set_detail_gain(display.gain);
    app.set_detail_secondary(display.secondary.clone().into());
    app.set_detail_secondary_gain(
        q.extended_change_pct()
            .map(|v| v > 0.0)
            .unwrap_or(display.gain),
    );
}

fn apply_detail_series(
    app: &MainWindow,
    symbol: &str,
    range: ChartRange,
    s: &SeriesPrepared,
    quote_stats: &Shared<StatsCache>,
) {
    if app.get_selected_symbol() != symbol || range_at(app.get_selected_range()) != range {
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
    app.set_detail_baseline_y(s.baseline_y.unwrap_or(-1.0));
    app.set_detail_period_change(s.period_change.clone().into());
    app.set_detail_chart_gain(chart_gain(
        range,
        s.period_gain,
        app.get_detail_gain(),
    ));
    // The stats grid is per-symbol quote data, but for multi-day ranges
    // High/Low must describe the visible period. Remember the period extremes;
    // apply_cached_stats applies them after every quote update so a later
    // refresh cannot undo this. 1D keeps the quote's authoritative day range.
    if range != ChartRange::D1 {
        if let (Some(high), Some(low)) = (s.range_high, s.range_low) {
            let high = session::format_price(high);
            let low = session::format_price(low);
            app.set_range_extreme_symbol(symbol.into());
            app.set_range_high_text(high.as_str().into());
            app.set_range_low_text(low.as_str().into());
            let stats = app.get_detail_stats();
            app.set_detail_stats(with_range_extremes(stats, &high, &low));
            return;
        }
    }
    // 1D, or a series with no usable candles: drop the period override and
    // put the quote's own High/Low back immediately.
    clear_range_extremes(app);
    apply_cached_stats(app, symbol, quote_stats);
}

fn clear_range_extremes(app: &MainWindow) {
    app.set_range_extreme_symbol("".into());
    app.set_range_high_text("".into());
    app.set_range_low_text("".into());
}

fn clear_chart(app: &MainWindow) {
    app.set_detail_series_commands("".into());
    app.set_detail_series(ModelRc::default());
    app.set_detail_axis_labels(ModelRc::default());
    app.set_detail_axis_x_labels(ModelRc::default());
    app.set_detail_hover_dates(ModelRc::default());
    app.set_detail_hover_prices(ModelRc::default());
    app.set_detail_volume_bars(ModelRc::default());
    app.set_detail_custom_range_text("".into());
    app.set_detail_baseline_y(-1.0);
    app.set_detail_period_change("".into());
    app.set_detail_chart_gain(app.get_detail_gain());
    // The old period's extremes must not relabel the next symbol's stats.
    clear_range_extremes(app);
}

/// Replace the High/Low cells (row-major 4 and 8) with the chart period's
/// extremes, keeping every other stat from the quote.
fn with_range_extremes(
    model: ModelRc<StatItem>,
    high: &str,
    low: &str,
) -> ModelRc<StatItem> {
    if let Some(rows) = model.as_any().downcast_ref::<VecModel<StatItem>>() {
        for (index, value) in [(4usize, high), (8usize, low)] {
            if value.is_empty() {
                continue;
            }
            if let Some(mut item) = rows.row_data(index) {
                item.value = value.into();
                rows.set_row_data(index, item);
            }
        }
    }
    model
}

fn show_symbol(
    app: &MainWindow,
    snapshots: &Shared<SnapshotCache>,
    quote_stats: &Shared<StatsCache>,
    news_ui: &NewsUi,
    tx: &Sender<Request>,
    symbol: &str,
) {
    let range = range_at(app.get_selected_range());
    {
        let mut current = news_ui.focus.lock().unwrap();
        current.symbol = symbol.to_owned();
        current.range = range;
        current.page = 0;
    }
    app.set_news_page(0);
    // Business News is a separate full-page feed; leaving it for the ticker
    // retires its lazy rows even when the tab/page switch bypasses
    // `open_news_page`.
    news_ui.feed_art.lock().unwrap().retire_business();
    if app.get_selected_symbol() != symbol {
        // Ticker lazy rows belong to the selected symbol only.
        news_ui.feed_art.lock().unwrap().retire_ticker_except(symbol);
        clear_chart(app);
        app.set_detail_news(ModelRc::default());
        app.set_detail_name("".into());
        app.set_detail_exchange("".into());
        app.set_detail_price("".into());
        app.set_detail_currency("".into());
        app.set_detail_change("".into());
        app.set_detail_secondary("".into());
        // The feed's offsets belong to the symbol that just left.
        app.set_pending_news_scroll(-1.0);
        app.set_news_content_y(0.0);
    }
    app.set_selected_symbol(symbol.into());
    if let Some(q) = snapshots.lock().unwrap().get(symbol) {
        update_detail_header(app, q);
    }
    apply_cached_stats(app, symbol, quote_stats);
    let rows = app.get_rows();
    let index = rows.iter().position(|row| row.symbol == symbol);
    app.set_selected_index(index.map_or(-1, |i| i as i32));
    if !symbol.is_empty() {
        tx.send(Request::Preview(symbol.to_owned())).ok();
        tx.send(Request::Series(symbol.to_owned(), range)).ok();
        tx.send(Request::News {
            symbol: symbol.to_owned(),
            force: false,
        })
        .ok();
    }
}

/// The ticker feed offset the active tab should keep right now. An
/// outstanding restoration wins: its value has not landed in the feed yet.
fn ticker_offset(pending: f32, content_y: f32) -> f32 {
    if pending >= 0.0 {
        pending
    } else {
        (-content_y).max(0.0)
    }
}

/// Scroll bookkeeping when the user moves the detail pane between the ticker
/// feed (page 0) and a full-page feed (1 Business News, 2 Saved Stories).
#[derive(Debug, Clone, Copy, PartialEq)]
struct NewsPageScroll {
    /// Offset to store on the active tab before leaving the ticker.
    capture: Option<f32>,
    /// Offset to restore after returning to the ticker.
    restore: Option<f32>,
}

fn news_page_scroll(
    current_page: i32,
    target_page: i32,
    tab_scroll: f32,
    ticker_offset: f32,
) -> NewsPageScroll {
    let none = NewsPageScroll {
        capture: None,
        restore: None,
    };
    if current_page == target_page {
        none
    } else if current_page == 0 {
        NewsPageScroll {
            capture: Some(ticker_offset.max(0.0)),
            restore: None,
        }
    } else if target_page == 0 {
        NewsPageScroll {
            capture: None,
            restore: Some(tab_scroll.max(0.0)),
        }
    } else {
        none
    }
}

/// Hand a tab's ticker offset to the detail feed: it applies
/// `pending-news-scroll` once the feed has content and a measured extent
/// (ui/detail.slint). Reset first so a stale pending value cannot land.
fn restore_news_scroll(app: &MainWindow, scroll: f32) {
    let scroll = scroll.max(0.0);
    app.set_pending_news_scroll(-1.0);
    app.set_news_content_y(0.0);
    if scroll > 0.0 {
        app.set_pending_news_scroll(scroll);
    }
}

/// Store the active tab's view context (news page and, on the ticker page, its
/// feed scroll) before the tab list or the active index changes.
fn save_active_tab(app: &MainWindow, tabs: &Shared<Vec<TabState>>) {
    let active = app.get_active_tab().max(0) as usize;
    let page = app.get_news_page();
    if let Some(tab) = tabs.lock().unwrap().get_mut(active) {
        tab.news_page = page;
        if page == 0 {
            tab.news_scroll =
                ticker_offset(app.get_pending_news_scroll(), app.get_news_content_y());
        }
        // The feed can report a transient out-of-range page or a negative
        // scroll while it settles; never persist that.
        tab.normalize();
    }
}

/// Rebuild the tab strip from the tab states.
fn sync_tabs(app: &MainWindow, tabs: &Shared<Vec<TabState>>, active: i32) {
    let model: ModelRc<TabData> = ModelRc::new(VecModel::from(
        tabs.lock()
            .unwrap()
            .iter()
            .map(|tab| TabData {
                symbol: tab.symbol.as_str().into(),
            })
            .collect::<Vec<_>>(),
    ));
    app.set_tabs(model);
    app.set_active_tab(active);
}

/// Update the ACTIVE tab's symbol (row/search selection follows the tab).
/// Returns whether the symbol changed: a tab's news context belongs to the
/// old symbol, so its saved news scroll is dropped with it.
fn update_active_tab(app: &MainWindow, tabs: &Shared<Vec<TabState>>, symbol: &str) -> bool {
    let (active, changed) = {
        let mut t = tabs.lock().unwrap();
        let active = (app.get_active_tab().max(0) as usize).min(t.len().saturating_sub(1));
        let changed = match t.get_mut(active) {
            Some(tab) if tab.symbol != symbol => {
                tab.symbol = symbol.to_string();
                tab.news_scroll = 0.0;
                true
            }
            _ => false,
        };
        (active, changed)
    };
    if changed {
        sync_tabs(app, tabs, active as i32);
    }
    changed
}

/// Load a tab's symbol and restore its news page/scroll.
fn activate_tab(
    app: &MainWindow,
    tabs: &Shared<Vec<TabState>>,
    index: usize,
    snapshots: &Shared<SnapshotCache>,
    quote_stats: &Shared<StatsCache>,
    news_ui: &NewsUi,
    tx: &Sender<Request>,
) {
    let (active, tab) = {
        let t = tabs.lock().unwrap();
        let active = index.min(t.len().saturating_sub(1));
        (active, t.get(active).cloned().unwrap_or_default())
    };
    show_symbol(app, snapshots, quote_stats, news_ui, tx, &tab.symbol);
    sync_tabs(app, tabs, active as i32);
    if tab.news_page == 0 {
        restore_news_scroll(app, tab.news_scroll);
    } else {
        // The ticker feed is not showing; keep nothing pending for it.
        app.set_pending_news_scroll(-1.0);
        app.set_news_content_y(0.0);
        app.invoke_news_page_requested(tab.news_page);
    }
}

/// Switch the detail pane to a full-page feed and load its content. Scroll
/// bookkeeping stays with the caller: user navigation goes through
/// `news-page-navigated`, tab restoration through `activate_tab`.
fn open_news_page(
    app: &MainWindow,
    page: i32,
    tx: &Sender<Request>,
    saved: &Shared<crate::data::saved::SavedStories>,
    saved_path: Option<&Path>,
    news_ui: &NewsUi,
) {
    // Leaving the current page retires its thumbnail jobs between batches.
    news_ui.saved_seq.fetch_add(1, Ordering::SeqCst);
    app.set_news_page(page);
    // Publish the visible page so the thumbnail worker stops work for the
    // page the user just left (between item fetches; in-flight HTTP is not
    // interrupted). Update focus before retiring lazy rows so an in-flight
    // response cannot republish pending rows after they are retired.
    news_ui.focus.lock().unwrap().page = page;
    // Business News is always reloaded explicitly; retire its old lazy rows
    // so stale work cannot become relevant again when the page is reopened.
    news_ui.feed_art.lock().unwrap().retire_business();
    if page == 1 {
        app.set_page_news(ModelRc::default());
        // Reopening the page is an explicit refresh: bypass the cache.
        tx.send(Request::News {
            symbol: String::new(),
            force: true,
        })
        .ok();
    } else if page == 2 {
        // Another window may have saved or removed a story meanwhile.
        if let Some(path) = saved_path {
            *saved.lock().unwrap() = crate::data::saved::SavedStories::load(path);
        }
        show_saved_stories(app, &saved.lock().unwrap(), news_ui);
    }
}

/// Stats grid labels, row-major (docs/reference-notes.md §4): the model is
/// 4 columns x 3 visual rows; items 0-3 = row 1, 4-7 = row 2, 8-11 = row 3.
const STATS_LABELS: [&str; 12] = [
    "Open", "Vol", "52W H", "Yield", "High", "P/E", "52W L", "Beta", "Low", "Mkt Cap", "Avg Vol",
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
            .map(|v| format!("{v:.2}%"))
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
    stats: &Shared<StatsCache>,
) {
    let (model, earnings) = {
        let mut map = stats.lock().unwrap();
        let entry = map.get(symbol, Instant::now());
        let earnings = entry
            .and_then(|q| q.earnings_date.as_deref())
            .map(str::to_owned);
        (stats_model(entry), earnings)
    };
    let model = if app.get_range_extreme_symbol().as_str() == symbol {
        let high = app.get_range_high_text();
        let low = app.get_range_low_text();
        with_range_extremes(model, high.as_str(), low.as_str())
    } else {
        model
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
///
/// Everything needed is copied under the individual locks and built after
/// they are released, so a slow row build never blocks the quote worker.
fn rebuild_rows(
    app: &MainWindow,
    store: &Shared<WatchlistStore>,
    snapshots: &Shared<SnapshotCache>,
    change_mode: &Shared<ChangeMode>,
    sort: &Shared<SortState>,
) {
    let (name, symbols) = {
        let st = store.lock().unwrap();
        (st.current().name.clone(), st.current().symbols.clone())
    };
    let map = snapshots.lock().unwrap().to_map();
    let mode = *change_mode.lock().unwrap();
    let sort_state = *sort.lock().unwrap();
    let prepared = build_rows(&symbols, &map, mode, sort_state);
    app.set_watchlist_name(name.into());
    set_rows(app, prepared);
}

/// Index of the Manage dialog's selected list after its model was rebuilt.
/// Selection follows the list NAME, so an insert/delete above it cannot make
/// a later rename or delete hit a different list.
fn manage_selection_by_name(names: &[SharedString], selected: Option<&str>) -> i32 {
    selected
        .and_then(|name| names.iter().position(|entry| entry.as_str() == name))
        .unwrap_or(0) as i32
}

/// Pick up watchlist edits another window persisted, then repaint if needed.
fn reload_watchlist(
    app: &MainWindow,
    store: &Shared<WatchlistStore>,
    snapshots: &Shared<SnapshotCache>,
    change_mode: &Shared<ChangeMode>,
    sort: &Shared<SortState>,
) {
    // The Manage dialog's index must survive a reload by identity: another
    // window may have inserted or deleted a list above the selected one.
    let selected_name = if app.get_manage_open() {
        app.get_manageable_list_names()
            .row_data(app.get_managed_selected_index().max(0) as usize)
            .map(|name| name.to_string())
    } else {
        None
    };
    let changed = store.lock().unwrap().reload();
    if !changed {
        return;
    }
    rebuild_rows(app, store, snapshots, change_mode, sort);
    if app.get_manage_open() {
        let names: Vec<SharedString> = store
            .lock()
            .unwrap()
            .lists()
            .iter()
            .skip(1)
            .map(|list| list.name.as_str().into())
            .collect();
        let selected = manage_selection_by_name(&names, selected_name.as_deref());
        app.set_manageable_list_names(ModelRc::new(VecModel::from(names)));
        app.set_managed_selected_index(selected);
    }
    if app.get_add_symbol_open() {
        let target = app.get_add_symbol_target();
        sync_membership_checks(app, store, &target);
    }
}

/// Checkbox state for the membership dialog: a list is checked when it actually
/// contains `symbol`, independent of which list is currently selected (that is
/// what `list_checks` is for). Matching is case-insensitive, mirroring the
/// search-row "added" flag.
fn membership_checks(lists: &[Watchlist], symbol: &str) -> Vec<ListCheck> {
    lists
        .iter()
        .map(|l| ListCheck {
            name: l.name.clone().into(),
            checked: l.symbols.iter().any(|s| s.eq_ignore_ascii_case(symbol)),
        })
        .collect()
}

/// Refresh the dialog's check model from the store so toggles apply live.
fn sync_membership_checks(app: &MainWindow, store: &Shared<WatchlistStore>, symbol: &str) {
    let checks = {
        let st = store.lock().unwrap();
        membership_checks(st.lists(), symbol)
    };
    app.set_add_symbol_checks(ModelRc::new(VecModel::from(checks)));
}

/// Unchecking "My Symbols" removes the symbol from every list, so it needs the
/// same global remove confirmation as the row action, no matter which list is
/// currently selected.
fn needs_global_remove_confirmation(list_idx: usize, turning_on: bool) -> bool {
    !turning_on && list_idx == 0
}

// ---------------------------------------------------------------------------
// App entry
// ---------------------------------------------------------------------------

type WindowGeometry = ((f32, f32), (i32, i32)); // Logical size, physical position.

/// New logical size and physical window origin after dragging one edge or
/// corner by `(dx, dy)` logical pixels. `dir` bits: 1 right, 2 bottom,
/// 4 left, 8 top. Resizing from the left/top moves the origin so the opposite
/// edge stays put, and a clamped size keeps that opposite edge exact.
fn resized_geometry(
    dir: i32,
    (dx, dy): (f32, f32),
    ((width, height), (x, y)): WindowGeometry,
    scale: f32,
) -> WindowGeometry {
    use crate::view_state::{
        MAX_WINDOW_HEIGHT, MAX_WINDOW_WIDTH, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH,
    };

    let mut new_width = width;
    let mut new_height = height;
    if dir & 1 != 0 {
        new_width += dx;
    }
    if dir & 4 != 0 {
        new_width -= dx;
    }
    if dir & 2 != 0 {
        new_height += dy;
    }
    if dir & 8 != 0 {
        new_height -= dy;
    }
    new_width = new_width.clamp(MIN_WINDOW_WIDTH, MAX_WINDOW_WIDTH);
    new_height = new_height.clamp(MIN_WINDOW_HEIGHT, MAX_WINDOW_HEIGHT);

    let new_x = if dir & 4 != 0 {
        x + ((width - new_width) * scale).round() as i32
    } else {
        x
    };
    let new_y = if dir & 8 != 0 {
        y + ((height - new_height) * scale).round() as i32
    } else {
        y
    };
    ((new_width, new_height), (new_x, new_y))
}

pub fn run(launch: LaunchArgs) -> Result<(), slint::PlatformError> {
    let app = MainWindow::new()?;
    let session_path = WatchlistStore::path().with_file_name("view-state.json");
    let session_owner = launch.symbol.is_none()
        .then(|| crate::view_state::claim(&session_path)).flatten();
    let mut session = crate::view_state::ViewState::load(&session_path);
    if session_owner.is_none() {
        // Other windows inherit the watchlist display preferences without
        // restoring or overwriting the primary window's tabs and geometry.
        session = crate::view_state::ViewState {
            sort_key: session.sort_key,
            sort_ascending: session.sort_ascending,
            change_mode: session.change_mode,
            range: session.range,
            show_currency: session.show_currency,
            // Pane sizes are window layout, not window geometry: secondary
            // windows inherit them but never write them back.
            sidebar_width: session.sidebar_width,
            chart_height: session.chart_height,
            ..Default::default()
        };
    }
    if let Some((w, h)) = session.size {
        app.window().set_size(slint::LogicalSize::new(w, h));
    }
    if let Some((x, y)) = session.position {
        if crate::view_state::position_is_visible(x, y) {
            app.window().set_position(slint::PhysicalPosition::new(x, y));
        }
    }
    if session.maximized {
        // Restore the normal geometry first, so unmaximizing returns to it.
        app.window().set_maximized(true);
    }
    // Last non-maximized size and position, kept so maximizing does not
    // overwrite them in the saved session.
    let normal_geometry: Shared<Option<WindowGeometry>> =
        Arc::new(Mutex::new(session.size.zip(session.position)));
    app.set_selected_range(range_at(session.range as i32).index() as i32);
    app.set_show_currency(session.show_currency);
    // The watchlist never takes the space the detail pane needs: apply the
    // same 200..460 / 450px-for-detail limit the divider enforces while
    // dragging, using the restored window width.
    let restored_width = session.size.map_or(1000.0, |(width, _)| width);
    app.set_sidebar_width(
        session
            .sidebar_width
            .min((restored_width - 6.0 - 450.0).clamp(200.0, 460.0)),
    );
    app.set_chart_height(session.chart_height);

    let store: Shared<WatchlistStore> = Arc::new(Mutex::new(WatchlistStore::load()));
    // Which list a pending "Remove Symbol" confirmation will remove from. The
    // row action targets the current list; unchecking My Symbols in the
    // membership dialog targets list 0 (the global union) instead.
    let pending_removal_list: Shared<usize> = Arc::new(Mutex::new(0));
    let client = Arc::new(YahooClient::new());
    let snapshots: Shared<SnapshotCache> = Arc::new(Mutex::new(SnapshotCache::default()));
    // Per-symbol quote stats (crumb endpoint) for the detail stats grid.
    let quote_stats: Shared<StatsCache> = Arc::new(Mutex::new(StatsCache::default()));
    // Global watchlist change display mode (FW2-D: cycles on badge click).
    let change_mode: Shared<ChangeMode> = Arc::new(Mutex::new(session.change_mode));
    // Display sort for the current watchlist ("View > Sort Watchlist By").
    // Sort preference is stored separately from the manual watchlist order.
    let sort: Shared<SortState> = Arc::new(Mutex::new(SortState {
        key: SortKey::from_index(session.sort_key),
        ascending: session.sort_ascending.unwrap_or(true),
    }));
    app.set_sort_key(sort.lock().unwrap().key.index() as i32);
    app.set_sort_ascending(sort.lock().unwrap().ascending);
    // WP7: per-tab view context ("" = a fresh, symbol-less tab).
    let tabs: Shared<Vec<TabState>> = Arc::new(Mutex::new(vec![TabState::default()]));
    let persist_view = {
        let writable = session_owner.is_some();
        let tabs = tabs.clone();
        let sort = sort.clone();
        let change_mode = change_mode.clone();
        let normal_geometry = normal_geometry.clone();
        move |app: &MainWindow| {
            if !writable {
                return;
            }
            // The active tab's page/scroll live in the UI until now.
            save_active_tab(app, &tabs);
            let sort = *sort.lock().unwrap();
            let window = app.window();
            let maximized = window.is_maximized();
            // A maximized or minimized window's live rect is not the geometry
            // to restore; keep the last normal one (if known).
            let geometry = if maximized || window.is_minimized() {
                *normal_geometry.lock().unwrap()
            } else {
                let size = window.size().to_logical(window.scale_factor());
                let position = window.position();
                let geometry = Some(((size.width, size.height), (position.x, position.y)));
                *normal_geometry.lock().unwrap() = geometry;
                geometry
            };
            let state = crate::view_state::ViewState {
                tabs: tabs.lock().unwrap().clone(),
                active_tab: app.get_active_tab().max(0) as usize,
                sort_key: sort.key.index(),
                sort_ascending: Some(sort.ascending),
                change_mode: *change_mode.lock().unwrap(),
                range: app.get_selected_range().max(0) as usize,
                show_currency: app.get_show_currency(),
                size: geometry.map(|g| g.0),
                position: geometry.map(|g| g.1),
                maximized,
                sidebar_width: app.get_sidebar_width(),
                chart_height: app.get_chart_height(),
            };
            if let Err(error) = state.save(&session_path) {
                eprintln!("Couldn't save Stocks view state: {error}");
            }
        }
    };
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
    let (search_quotes_tx, search_quotes_rx) = mpsc::channel::<(u64, Vec<String>)>();
    // Recent queries survive restarts: the snapshot sits next to
    // watchlists.json and is seeded before the first keystroke arrives.
    let search_cache_path = WatchlistStore::path().with_file_name(search_cache::FILE_NAME);
    let search_cache = Arc::new(Mutex::new(SearchCache::load(search_cache_path)));
    // Shared by the chart, quote, and artwork workers to retire old requests.
    let focus: Shared<DetailFocus> = Arc::new(Mutex::new(DetailFocus::default()));
    let (thumb_tx, thumb_rx) = mpsc::channel::<ThumbJob>();
    // Bounded article-URL -> image-URL index, persisted across launches so a
    // saved story or a later feed load can reuse the resolved artwork URL
    // without fetching article metadata again.
    let article_images_path = news::default_article_images_path();
    let story_images: Shared<StoryImageIndex> = Arc::new(Mutex::new(
        article_images_path
            .as_deref()
            .map(|path| StoryImageIndex::from_entries(news::load_article_images(path)))
            .unwrap_or_default(),
    ));
    let saved_seq = Arc::new(AtomicU64::new(0));
    let order_seq = Arc::new(AtomicU64::new(0));
    let feed_seq = Arc::new(AtomicU64::new(0));
    let feed_art: Shared<FeedArtworkState> = Arc::new(Mutex::new(FeedArtworkState::default()));
    let news_ui = NewsUi {
        thumb_tx: thumb_tx.clone(),
        story_images: story_images.clone(),
        saved_seq: saved_seq.clone(),
        order_seq: order_seq.clone(),
        focus: focus.clone(),
        feed_art: feed_art.clone(),
    };
    // One ThumbCache instance shared by the quote worker (warm seeding) and
    // the artwork worker; its in-memory directory index must not diverge.
    let thumb_cache_dir = news::default_thumb_cache_dir()
        .unwrap_or_else(|| std::env::temp_dir().join("stocks").join("news-thumbs"));
    let thumb_cache = news::ThumbCache::new(thumb_cache_dir);

    // Dedicated thumbnail workers: metadata checks, artwork downloads, the
    // byte/pixel caps and the local 160px normalization all run here, off
    // both the UI thread and the quote worker (a slow image host must never
    // delay quotes). Results are applied back on the UI thread via
    // invoke_from_event_loop, in place, behind stale-feed/page guards.
    //
    // A fixed pool (`THUMB_WORKERS`) serves a shared item scheduler
    // (`ThumbScheduler`): newest work first, at most `THUMB_CONCURRENCY`
    // items of one job order in flight, so the newest ticker keeps a free
    // worker while an older job's blocking HTTP requests are still returning.
    // In-flight requests are never claimed to be cancelled; relevance is
    // re-checked before each item and between metadata/image attempts.
    {
        let weak = app.as_weak();
        let cache = thumb_cache.clone();
        let story_images_w = story_images.clone();
        let saved_seq_w = saved_seq.clone();
        let thumb_focus = focus.clone();
        let feed_art_w = feed_art.clone();
        let article_images_path_w = article_images_path.clone();
        let meta: Shared<ThumbMetaCache> = Arc::new(Mutex::new(ThumbMetaCache::default()));
        let dirty = Arc::new(AtomicBool::new(false));
        let scheduler = Arc::new((Mutex::new(ThumbScheduler::default()), Condvar::new()));
        // One shared client (one connection pool) for all artwork workers;
        // cloning a reqwest Client shares its pool and runtime.
        let thumb_client = news::default_thumb_client().ok();

        for _ in 0..THUMB_WORKERS {
            let scheduler = scheduler.clone();
            let weak = weak.clone();
            let cache = cache.clone();
            let meta = meta.clone();
            let story_images_w = story_images_w.clone();
            let saved_seq_w = saved_seq_w.clone();
            let thumb_focus = thumb_focus.clone();
            let feed_art_w = feed_art_w.clone();
            let article_images_path_w = article_images_path_w.clone();
            let dirty = dirty.clone();
            let client = thumb_client.clone();
            std::thread::spawn(move || {
                let Some(client) = client else {
                    return;
                };
                loop {
                    let task = {
                        let (lock, cv) = &*scheduler;
                        let mut guard = lock.lock().unwrap();
                        loop {
                            if let Some(task) = guard.take_next() {
                                break task;
                            }
                            guard = cv.wait(guard).unwrap();
                        }
                    };
                    let order = task.order;
                    ThumbTaskRunner {
                        client: &client,
                        cache: &cache,
                        meta: &meta,
                        story_images: &story_images_w,
                        thumb_focus: &thumb_focus,
                        saved_seq: &saved_seq_w,
                        feed_art: &feed_art_w,
                        dirty: &dirty,
                        weak: &weak,
                    }
                    .run(task);
                    let idle = {
                        let (lock, cv) = &*scheduler;
                        let idle = lock.lock().unwrap().finish(order);
                        cv.notify_all();
                        idle
                    };
                    if idle && dirty.swap(false, Ordering::Relaxed) {
                        persist_story_images(&story_images_w, article_images_path_w.as_deref());
                    }
                }
            });
        }

        // Dispatcher: coalesce queued jobs, split them into item tasks and
        // enqueue them immediately. It never waits for network work.
        std::thread::spawn(move || {
            while let Ok(first_job) = thumb_rx.recv() {
                let mut jobs = vec![first_job];
                while let Ok(next) = thumb_rx.try_recv() {
                    jobs.push(next);
                }
                let mut tasks = Vec::new();
                for job in coalesce_thumb_jobs(jobs) {
                    tasks.extend(job.into_tasks());
                }
                if tasks.is_empty() {
                    continue;
                }
                let (lock, cv) = &*scheduler;
                {
                    let mut guard = lock.lock().unwrap();
                    for task in tasks {
                        guard.enqueue(task);
                    }
                }
                cv.notify_all();
            }
        });
    }

    // Apply the restored sort to placeholders before quotes arrive. A symbol
    // opened with `--symbol` does not change the persisted list selection.
    {
        let st = store.lock().unwrap();
        app.set_watchlist_name(st.current().name.clone().into());
        if let Some(sym) = st.current().symbols.first() {
            app.set_selected_symbol(sym.as_str().into());
        }
        let prepared = build_rows(
            &st.current().symbols,
            &HashMap::new(),
            session.change_mode,
            *sort.lock().unwrap(),
        );
        set_rows(&app, prepared);
        let initial = launch
            .symbol
            .clone()
            .or_else(|| session.tabs.get(session.active_tab).map(|tab| tab.symbol.clone()))
            .or_else(|| st.current().symbols.first().cloned());
        if let Some(sym) = initial {
            app.set_selected_symbol(sym.as_str().into());
            // Highlight the matching row; a symbol outside this watchlist
            // still opens in the detail pane, just without a row highlight.
            let index = app
                .get_rows()
                .iter()
                .position(|row| row.symbol.eq_ignore_ascii_case(&sym));
            app.set_selected_index(index.map(|i| i as i32).unwrap_or(-1));
        }
    }

    // ---- UI callbacks ----------------------------------------------------

    // Seed the initial tab with the preselected symbol.
    let initial_active = {
        let mut t = tabs.lock().unwrap();
        *t = if session.tabs.is_empty() {
            vec![TabState::new(app.get_selected_symbol().to_string())]
        } else {
            std::mem::take(&mut session.tabs)
        };
        (session.active_tab.min(t.len().saturating_sub(1))) as i32
    };
    sync_tabs(&app, &tabs, initial_active);

    *focus.lock().unwrap() = DetailFocus {
        symbol: app.get_selected_symbol().to_string(),
        range: range_at(app.get_selected_range()),
        page: 0,
    };

    {
        let snapshots = snapshots.clone();
        let quote_stats = quote_stats.clone();
        let news_ui = news_ui.clone();
        let tabs = tabs.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_row_selected(move |i, from_search| {
            let app = weak.unwrap();
            let rows = if from_search { app.get_search_results() } else { app.get_rows() };
            let Ok(index) = usize::try_from(i) else { return };
            let Some(row) = rows.row_data(index) else { return };
            let symbol = row.symbol.as_str();
            if update_active_tab(&app, &tabs, symbol) {
                // A restoration queued for the previous symbol must not land
                // on the new feed.
                app.set_pending_news_scroll(-1.0);
            }
            show_symbol(&app, &snapshots, &quote_stats, &news_ui, &tx, symbol);
            if from_search && app.get_detail_price().is_empty() {
                app.set_detail_name(row.name);
                app.set_detail_price(row.price);
                app.set_detail_currency(row.currency);
                app.set_detail_change(row.change);
                app.set_detail_gain(row.gain);
            }
        });
    }

    {
        let weak = app.as_weak();
        app.on_remove_requested(move |i| {
            let app = weak.unwrap();
            if let Ok(index) = usize::try_from(i) {
                if let Some(row) = app.get_rows().row_data(index) {
                    app.invoke_remove_symbol_requested(row.symbol);
                }
            }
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
                let active_name = st.current().name.clone();
                let _ = st.transact(|latest| {
                    if latest.list_index_by_name(&active_name).is_none() {
                        return false;
                    }
                    let list = latest.current_index();
                    latest.move_symbol_to(list, symbol.as_str(), &target_symbol)
                });
            }
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
        });
    }

    {
        let focus = focus.clone();
        let quote_stats = quote_stats.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_range_selected(move |i| {
            let app = weak.unwrap();
            let symbol = app.get_selected_symbol().to_string();
            if symbol.is_empty() {
                return;
            }
            let range = range_at(i);
            {
                let mut current = focus.lock().unwrap();
                current.symbol = symbol.clone();
                current.range = range;
            }
            clear_chart(&app);
            // Show the quote's own High/Low while the new period loads (and if
            // it fails), instead of the previous range's numbers.
            apply_cached_stats(&app, &symbol, &quote_stats);
            tx.send(Request::Series(symbol, range)).ok();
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
        let copy = last_story.clone();
        let story_images_ui = story_images.clone();
        app.on_news_opened(move |url, title, publisher| {
            let url = url.to_string();
            let (image_url, author) = {
                let index = story_images_ui.lock().unwrap();
                (index.get(&url), index.get_author(&url))
            };
            *copy.lock().unwrap() = Some(crate::data::saved::SavedStory {
                title: title.to_string(),
                url: url.clone(),
                publisher: publisher.to_string(),
                saved_at: now_ms(),
                image_url,
                author,
            });
            open_web_url(&url);
        });
    }

    {
        let weak = app.as_weak();
        app.on_open_quote(move |symbol| {
            if !symbol.is_empty() {
                open_web_url(&quote_url(&symbol));
            }
        });
        app.on_more_data(move || {
            let symbol = weak.unwrap().get_selected_symbol();
            if !symbol.is_empty() {
                open_web_url(&quote_url(&symbol));
            }
        });
    }
    {
        // Queue lazy thumbnail batches for the visible story range (plus a
        // small lookahead) whenever the feed reports its viewport: initial
        // layout, resize/column changes, restored scroll and jumps included.
        let weak = app.as_weak();
        let feed_art = feed_art.clone();
        let thumb_tx = thumb_tx.clone();
        let order_seq = order_seq.clone();
        app.on_news_viewport(move |key, first, last| {
            let Some(app) = weak.upgrade() else { return };
            let wanted = match app.get_news_page() {
                0 => app.get_selected_symbol().to_string(),
                1 => String::new(),
                _ => return,
            };
            if (wanted.is_empty() && app.get_news_page() == 0)
                || key.as_str() != wanted
                || first < 0
                || last < first
            {
                return;
            }
            let batches = feed_art.lock().unwrap().take_for_viewport(
                &wanted,
                first as usize,
                last as usize,
                THUMB_BATCH,
            );
            for batch in batches {
                thumb_tx
                    .send(ThumbJob::Feed {
                        order: order_seq.fetch_add(1, Ordering::SeqCst) + 1,
                        symbol: batch.symbol,
                        generation: batch.generation,
                        items: batch.items,
                    })
                    .ok();
            }
        });
    }
    {
        let weak = app.as_weak();
        let stats = quote_stats.clone();
        app.on_add_earnings_event(move || {
            let symbol = weak.unwrap().get_selected_symbol();
            let Some(symbol) = crate::cli::normalize_symbol(&symbol) else { return };
            let now = chrono::Utc::now();
            let date = stats
                .lock()
                .unwrap()
                .get(&symbol, Instant::now())
                .and_then(|quote| quote.earnings_date.as_deref())
                .and_then(|date| crate::data::quote::upcoming_earnings_date(date.trim(), now.date_naive()));
            let Some(date) = date else { return };
            let day = date.format("%Y%m%d");
            let stamp = now.format("%Y%m%dT%H%M%SZ");
            let calendar = format!(
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Stocks//Earnings//EN\r\n\
                 BEGIN:VEVENT\r\nUID:{symbol}-{day}@stocks-desktop\r\nDTSTAMP:{stamp}\r\n\
                 DTSTART;VALUE=DATE:{day}\r\nSUMMARY:{symbol} Earnings Report\r\n\
                 END:VEVENT\r\nEND:VCALENDAR\r\n"
            );
            let file = std::env::temp_dir().join(format!("stocks-{symbol}-{day}.ics"));
            if std::fs::write(&file, calendar).is_ok() {
                let _ = Command::new("rundll32.exe").args(["url.dll,FileProtocolHandler"])
                    .arg(file).spawn();
            }
        });
    }
    {
        let weak = app.as_weak();
        let tx = tx.clone();
        let saved = saved.clone();
        let saved_path = saved_path.clone();
        let news_ui = news_ui.clone();
        // Programmatic page changes (tab restoration, startup): no scroll
        // bookkeeping, so they cannot overwrite the incoming tab's context.
        app.on_news_page_requested(move |page| {
            let app = weak.unwrap();
            open_news_page(&app, page, &tx, &saved, saved_path.as_deref(), &news_ui);
        });
    }
    {
        let weak = app.as_weak();
        let tx = tx.clone();
        let saved = saved.clone();
        let saved_path = saved_path.clone();
        let tabs = tabs.clone();
        let news_ui = news_ui.clone();
        // User navigation between the ticker feed and the full-page feeds:
        // remember the ticker's offset on the way out, restore the tab's on
        // the way back.
        app.on_news_page_navigated(move |page| {
            let app = weak.unwrap();
            let active = app.get_active_tab().max(0) as usize;
            let tab_scroll = tabs
                .lock()
                .unwrap()
                .get(active)
                .map_or(0.0, |tab| tab.news_scroll);
            let scroll = news_page_scroll(
                app.get_news_page(),
                page,
                tab_scroll,
                ticker_offset(app.get_pending_news_scroll(), app.get_news_content_y()),
            );
            if let Some(offset) = scroll.capture {
                if let Some(tab) = tabs.lock().unwrap().get_mut(active) {
                    tab.news_scroll = offset;
                }
                // The ticker is going away: nothing may restore into it later.
                app.set_pending_news_scroll(-1.0);
            }
            open_news_page(&app, page, &tx, &saved, saved_path.as_deref(), &news_ui);
            if let Some(offset) = scroll.restore {
                restore_news_scroll(&app, offset);
            }
        });
    }
    {
        let weak = app.as_weak();
        let saved = saved.clone();
        let path = saved_path.clone();
        let story_images_ui = story_images.clone();
        let news_ui = news_ui.clone();
        app.on_story_action(move |url, title, publisher, save| {
            if !save {
                copy_to_clipboard(&url);
                return;
            }
            let (image_url, author) = {
                let index = story_images_ui.lock().unwrap();
                (index.get(&url), index.get_author(&url))
            };
            toggle_saved_story(&saved, path.as_deref(), crate::data::saved::SavedStory {
                title: title.to_string(),
                url: url.to_string(),
                publisher: publisher.to_string(),
                saved_at: now_ms(),
                image_url,
                author,
            });
            let app = weak.unwrap();
            if app.get_news_page() == 2 {
                show_saved_stories(&app, &saved.lock().unwrap(), &news_ui);
            }
        });
    }
    {
        let saved = saved.clone();
        let last_story = last_story.clone();
        let weak = app.as_weak();
        let news_ui = news_ui.clone();
        app.on_save_story_requested(move || {
            let story = { last_story.lock().unwrap().clone() };
            if let Some(story) = story {
                toggle_saved_story(&saved, saved_path.as_deref(), story);
                let app = weak.unwrap();
                if app.get_news_page() == 2 {
                    show_saved_stories(&app, &saved.lock().unwrap(), &news_ui);
                }
            }
        });
    }

    {
        app.on_new_window_requested(move || {
            if let Ok(exe) = std::env::current_exe() {
                let _ = Command::new(exe).env("STOCKS_SECONDARY_WINDOW", "1").spawn();
            }
        });
    }

    {
        #[derive(Clone, Copy)]
        struct DragStart {
            cursor: (i32, i32),
            position: (i32, i32),
        }

        let weak = app.as_weak();
        let drag: Shared<Option<DragStart>> = Arc::new(Mutex::new(None));
        app.on_drag_window(move |phase| {
            let cursor = cursor_position();
            let mut state = drag.lock().unwrap();
            match phase {
                0 => {
                    let app = weak.unwrap();
                    let position = app.window().position();
                    *state = Some(DragStart {
                        cursor,
                        position: (position.x, position.y),
                    });
                }
                1 => {
                    if let Some(DragStart {
                        cursor: (cx, cy),
                        position: (wx, wy),
                    }) = *state
                    {
                        let position = slint::PhysicalPosition::new(
                            wx + cursor.0 - cx,
                            wy + cursor.1 - cy,
                        );
                        weak.unwrap().window().set_position(position);
                    }
                }
                _ => *state = None,
            }
        });
    }

    {
        #[derive(Clone, Copy)]
        struct ResizeStart {
            screen_pointer: (f32, f32), // Logical pixels.
            geometry: WindowGeometry,
        }

        let weak = app.as_weak();
        let resize: Shared<Option<ResizeStart>> = Arc::new(Mutex::new(None));
        app.on_resize_window(move |dir, phase, x, y| {
            let mut state = resize.lock().unwrap();
            match phase {
                0 => {
                    let app = weak.unwrap();
                    // Resizing a maximized (or minimized) window from a grip
                    // would unmaximize it while keeping the other axis at the
                    // screen size, leaving the window off-screen and persisted
                    // that way. Restore it first instead.
                    if app.window().is_maximized() || app.window().is_minimized() {
                        *state = None;
                        return;
                    }
                    let scale = app.window().scale_factor().max(0.1);
                    let size = app.window().size().to_logical(scale);
                    let position = app.window().position();
                    // The UI reports pointer positions inside the window; add
                    // the window origin so the math follows the screen pointer
                    // even while a left/top drag moves the window.
                    *state = Some(ResizeStart {
                        screen_pointer: (
                            x + position.x as f32 / scale,
                            y + position.y as f32 / scale,
                        ),
                        geometry: ((size.width, size.height), (position.x, position.y)),
                    });
                }
                1 => {
                    if let Some(ResizeStart {
                        screen_pointer: (cx, cy),
                        geometry,
                    }) = *state
                    {
                        let app = weak.unwrap();
                        let scale = app.window().scale_factor().max(0.1);
                        let position = app.window().position();
                        let dx = x + position.x as f32 / scale - cx;
                        let dy = y + position.y as f32 / scale - cy;
                        let ((width, height), (nx, ny)) =
                            resized_geometry(dir, (dx, dy), geometry, scale);
                        app.window().set_size(slint::LogicalSize::new(width, height));
                        let (_, (px, py)) = geometry;
                        if nx != px || ny != py {
                            app.window().set_position(slint::PhysicalPosition::new(nx, ny));
                        }
                    }
                }
                _ => *state = None,
            }
        });
    }

    {
        let weak = app.as_weak();
        app.on_minimize_window_requested(move || {
            weak.unwrap().window().set_minimized(true);
        });
    }

    {
        let weak = app.as_weak();
        let normal_geometry = normal_geometry.clone();
        let persist_view = persist_view.clone();
        app.on_maximize_window_requested(move || {
            let app = weak.unwrap();
            let window = app.window();
            let maximizing = !window.is_maximized();
            if maximizing {
                let size = window.size().to_logical(window.scale_factor());
                let position = window.position();
                *normal_geometry.lock().unwrap() =
                    Some(((size.width, size.height), (position.x, position.y)));
            }
            window.set_maximized(maximizing);
            persist_view(&app);
        });
    }

    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let weak = app.as_weak();
        app.on_manage_requested(move || {
            let app = weak.unwrap();
            // Another window may have changed the lists since the last tick.
            reload_watchlist(&app, &store, &snapshots, &change_mode, &sort);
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
            let active_name = st.current().name.clone();
            let _ = st.transact(|latest| {
                if latest.list_index_by_name(&active_name).is_none() {
                    return false;
                }
                let idx = latest.current_index();
                latest.toggle_favorite(idx)
            });
        });
    }

    {
        app.on_close_window_requested(move || {
            // Ends the event loop; view state is saved after run() returns.
            let _ = slint::quit_event_loop();
        });
    }

    {
        app.on_open_symbol_in_new_window(move |symbol| {
            // A separate process is enough: pass the clicked symbol as a
            // launch argument and let the new instance preselect it.
            if let Ok(exe) = std::env::current_exe() {
                let mut cmd = Command::new(exe);
                cmd.env("STOCKS_SECONDARY_WINDOW", "1");
                if let Some(sym) = crate::cli::normalize_symbol(symbol.as_str()) {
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
            app.set_add_symbol_target(sym.as_str().into());
            sync_membership_checks(&app, &store, &sym);
            app.set_add_symbol_open(true);
        });
    }

    {
        let search_tx = search_tx.clone();
        let quotes_tx = search_quotes_tx.clone();
        let search_seq = search_seq.clone();
        let search_cache = search_cache.clone();
        let store = store.clone();
        let snapshots = snapshots.clone();
        let weak = app.as_weak();
        app.on_search_query_changed(move |q| {
            let app = weak.unwrap();
            let seq = search_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let query = q.trim().to_lowercase();
            app.set_search_has_query(!query.is_empty());
            app.set_search_error("".into());
            if query.is_empty() {
                set_search_results(&app, Vec::new());
                app.set_search_status("".into());
                return;
            }
            let cached = search_cache.lock().unwrap().get(&query);
            let symbols = store_ref_symbols(&store);
            let map = snapshots.lock().unwrap();
            if let Some(results) = cached {
                app.set_search_status("No matching symbols.".into());
                set_search_results(&app, search_rows(&results, &map, &symbols));
                if !results.is_empty() {
                    quotes_tx.send((seq, results.into_iter().map(|r| r.symbol).collect())).ok();
                }
            } else {
                app.set_search_status("Searching…".into());
                let results = local_search(&query, &symbols, &map);
                set_search_results(&app, search_rows(&results, &map, &symbols));
                search_tx.send(SearchRequest { query, seq }).ok();
            }
        });
    }

    {
        let store = store.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_search_add_requested(move |symbol| {
            let sym = symbol.to_string();
            if sym.is_empty() {
                return;
            }
            let app = weak.unwrap();
            let (added, symbols) = {
                let mut st = store.lock().unwrap();
                let active_name = st.current().name.clone();
                let added = match st.transact(|latest| {
                    if latest.list_index_by_name(&active_name).is_none() {
                        return false;
                    }
                    let idx = latest.current_index();
                    latest.add_symbol(idx, &sym)
                }) {
                    Ok(added) => added,
                    Err(_) => {
                        // The file is unreadable or corrupt; it was left
                        // untouched, so tell the user instead of doing nothing.
                        app.set_search_error("Couldn't update the watchlist file.".into());
                        return;
                    }
                };
                (added, st.current().symbols.clone())
            };
            if !added {
                return;
            }
            let rows = app.get_search_results();
            if let Some((i, mut row)) = rows.iter().enumerate().find(|(_, row)| row.symbol == symbol) {
                row.added = true;
                rows.set_row_data(i, row);
            }
            let symbols = refresh_symbols_with_selected(symbols, &app.get_selected_symbol());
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
            app.set_add_symbol_target(sym.as_str().into());
            // Check the lists that actually contain the symbol, not the active one.
            sync_membership_checks(&app, &store, &sym);
            app.set_add_symbol_open(true);
        });
    }

    {
        let store = store.clone();
        let pending_removal_list = pending_removal_list.clone();
        let weak = app.as_weak();
        app.on_remove_symbol_requested(move |symbol| {
            let app = weak.unwrap();
            let list = store.lock().unwrap().current_index();
            // Both confirm and immediate paths must agree on the target list.
            *pending_removal_list.lock().unwrap() = list;
            if list == 0 {
                app.set_pending_removal(symbol);
            } else {
                app.invoke_remove_confirmed(symbol);
            }
        });
    }
    {
        let store = store.clone();
        let pending_removal_list = pending_removal_list.clone();
        let snapshots = snapshots.clone();
        let quote_stats = quote_stats.clone();
        let news_ui = news_ui.clone();
        let tabs = tabs.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_remove_confirmed(move |symbol| {
            let app = weak.unwrap();
            let previous_index = app.get_selected_index().max(0) as usize;
            let symbols = {
                let mut st = store.lock().unwrap();
                // Row removals target the current list; a confirmation raised
                // from the membership dialog unchecking My Symbols targets 0
                // (the global union) even when another list is selected.
                let target_list = *pending_removal_list.lock().unwrap();
                let target_name = st.lists().get(target_list).map(|list| list.name.clone());
                let _ = st.transact(|latest| {
                    let Some(list) = target_name
                        .as_deref()
                        .and_then(|name| latest.list_index_by_name(name))
                    else {
                        return false;
                    };
                    latest.remove_symbol(list, &symbol)
                });
                st.current().symbols.clone()
            };
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
            if app.get_selected_symbol() == symbol {
                let rows = app.get_rows();
                let next = rows.row_data(previous_index.min(rows.row_count().saturating_sub(1)))
                    .map_or_else(String::new, |row| row.symbol.to_string());
                update_active_tab(&app, &tabs, &next);
                show_symbol(&app, &snapshots, &quote_stats, &news_ui, &tx, &next);
            }
            // Keep the membership dialog honest if it is still open behind the
            // confirmation (a global removal unchecks every list).
            if app.get_add_symbol_target() == symbol {
                sync_membership_checks(&app, &store, &symbol);
            }
            let symbols = refresh_symbols_with_selected(symbols, &app.get_selected_symbol());
            tx.send(Request::Refresh(symbols)).ok();
        });
    }

    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let weak = app.as_weak();
        let tx = tx.clone();
        app.on_refresh(move || {
            let Some(app) = weak.upgrade() else { return };
            let selected = app.get_selected_symbol();
            reload_watchlist(&app, &store, &snapshots, &change_mode, &sort);
            let symbols = refresh_symbols_with_selected(store_ref_symbols(&store), &selected);
            tx.send(Request::Refresh(symbols)).ok();
        });
    }

    {
        let tabs = tabs.clone();
        let snapshots = snapshots.clone();
        let quote_stats = quote_stats.clone();
        let news_ui = news_ui.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_open_symbol_in_new_tab(move |symbol| {
            let app = weak.unwrap();
            save_active_tab(&app, &tabs);
            let active = {
                let mut t = tabs.lock().unwrap();
                t.push(TabState::new(symbol.to_string()));
                t.len() - 1
            };
            activate_tab(
                &app, &tabs, active, &snapshots, &quote_stats, &news_ui, &tx,
            );
        });
    }

    // ---- WP7 tab handlers ---------------------------------------------------

    {
        let tabs = tabs.clone();
        let snapshots = snapshots.clone();
        let quote_stats = quote_stats.clone();
        let news_ui = news_ui.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_tab_selected(move |i| {
            let app = weak.unwrap();
            save_active_tab(&app, &tabs);
            activate_tab(
                &app, &tabs, i.max(0) as usize, &snapshots, &quote_stats, &news_ui, &tx,
            );
        });
    }

    {
        let tabs = tabs.clone();
        let snapshots = snapshots.clone();
        let quote_stats = quote_stats.clone();
        let news_ui = news_ui.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_new_tab_opened(move || {
            let app = weak.unwrap();
            save_active_tab(&app, &tabs);
            let active = {
                let mut t = tabs.lock().unwrap();
                t.push(TabState::default());
                t.len() - 1
            };
            activate_tab(
                &app, &tabs, active, &snapshots, &quote_stats, &news_ui, &tx,
            );
        });
    }

    {
        let tabs = tabs.clone();
        let snapshots = snapshots.clone();
        let quote_stats = quote_stats.clone();
        let news_ui = news_ui.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_tab_closed(move |i| {
            let app = weak.unwrap();
            let Ok(idx) = usize::try_from(i) else { return };
            if idx >= tabs.lock().unwrap().len() {
                return;
            }
            if tabs.lock().unwrap().len() <= 1 {
                // Never close the last tab: it becomes an empty one.
                tabs.lock().unwrap()[0] = TabState::default();
                activate_tab(
                    &app, &tabs, 0, &snapshots, &quote_stats, &news_ui, &tx,
                );
                return;
            }
            let previous_active = app.get_active_tab().max(0) as usize;
            save_active_tab(&app, &tabs);
            let (active, closed_active) = {
                let mut t = tabs.lock().unwrap();
                t.remove(idx);
                let active =
                    (previous_active - usize::from(idx < previous_active)).min(t.len() - 1);
                (active, idx == previous_active)
            };
            if closed_active {
                activate_tab(
                    &app, &tabs, active, &snapshots, &quote_stats, &news_ui, &tx,
                );
            } else {
                // The displayed tab did not change; only its index did.
                sync_tabs(&app, &tabs, active as i32);
            }
        });
    }

    {
        let tabs = tabs.clone();
        let snapshots = snapshots.clone();
        let quote_stats = quote_stats.clone();
        let news_ui = news_ui.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_tab_cycle_requested(move |backward| {
            let app = weak.unwrap();
            let len = tabs.lock().unwrap().len();
            if len <= 1 {
                return;
            }
            let active = (app.get_active_tab().max(0) as usize) % len;
            let step = if backward { -1 } else { 1 };
            let next = ((active as i32 + step + len as i32) % len as i32) as usize;
            save_active_tab(&app, &tabs);
            activate_tab(
                &app, &tabs, next, &snapshots, &quote_stats, &news_ui, &tx,
            );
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
                // The favorite flag has no other surface yet; the star makes
                // "Add to Favorite Watchlist" visibly do something.
                name: if l.favorite {
                    format!("★ {}", l.name).into()
                } else {
                    l.name.clone().into()
                },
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
        let persist_view = persist_view.clone();
        app.on_change_mode_clicked(move || {
            let app = weak.unwrap();
            {
                let mut mode = change_mode.lock().unwrap();
                *mode = mode.next();
            }
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
            persist_view(&app);
        });
    }

    {
        let weak = app.as_weak();
        let persist_view = persist_view.clone();
        app.on_currency_display_changed(move || persist_view(&weak.unwrap()));
    }

    // A pane divider finished a drag (or was double-clicked to reset): the
    // Slint properties already hold the new sizes, so one save per gesture.
    {
        let weak = app.as_weak();
        let persist_view = persist_view.clone();
        app.on_layout_changed(move || persist_view(&weak.unwrap()));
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
        let persist_view = persist_view.clone();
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
            persist_view(&app);
        });
    }

    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let weak = app.as_weak();
        let persist_view = persist_view.clone();
        app.on_sort_direction_selected(move |ascending| {
            let app = weak.unwrap();
            sort.lock().unwrap().ascending = ascending;
            app.set_sort_ascending(ascending);
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
            persist_view(&app);
        });
    }

    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let weak = app.as_weak();
        app.on_watchlist_menu_clicked(move || {
            let app = weak.unwrap();
            // Pick up lists created in another window before showing them.
            reload_watchlist(&app, &store, &snapshots, &change_mode, &sort);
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
            let selected_name = {
                let st = store.lock().unwrap();
                st.lists()
                    .get(i.max(0) as usize)
                    .map(|list| list.name.clone())
            };
            let symbols = {
                let mut st = store.lock().unwrap();
                let _ = st.transact(|latest| {
                    let Some(idx) = selected_name
                        .as_deref()
                        .and_then(|name| latest.list_index_by_name(name))
                    else {
                        return false;
                    };
                    latest.set_current(idx)
                });
                st.current().symbols.clone()
            };
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
            let symbols = refresh_symbols_with_selected(symbols, &app.get_selected_symbol());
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
                let created = st.transact(|latest| {
                    let created = latest.new_list(&name);
                    if created {
                        // Switch to the newly created (last user) list only when
                        // creation actually succeeded (empty/duplicate names fail).
                        let new_idx = latest.lists().len().saturating_sub(1);
                        latest.set_current(new_idx);
                    }
                    created
                });
                (created, st.current().symbols.clone())
            };
            let created = match created {
                Ok(true) => true,
                Ok(false) => {
                    app.set_new_list_error("A watchlist with that name already exists.".into());
                    false
                }
                Err(_) => {
                    app.set_new_list_error("Couldn't update the watchlist file.".into());
                    false
                }
            };
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
            if created {
                app.set_new_list_open(false);
                app.set_new_list_error("".into());
                // A Manage or Add-to-Watchlist dialog may still be open behind
                // the New Watchlist sheet; show the new list there too.
                if app.get_manage_open() {
                    let names: ModelRc<SharedString> = ModelRc::new(VecModel::from(
                        manageable_names(&store).iter().map(Into::into).collect::<Vec<_>>(),
                    ));
                    app.set_manageable_list_names(names);
                }
                if app.get_add_symbol_open() {
                    let target = app.get_add_symbol_target();
                    sync_membership_checks(&app, &store, &target);
                }
                let symbols = refresh_symbols_with_selected(symbols, &app.get_selected_symbol());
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
            let target_name = {
                let st = store.lock().unwrap();
                st.lists().get(store_idx).map(|list| list.name.clone())
            };
            {
                let mut st = store.lock().unwrap();
                let _ = st.transact(|latest| {
                    let Some(idx) = target_name
                        .as_deref()
                        .and_then(|name| latest.list_index_by_name(name))
                    else {
                        return false;
                    };
                    latest.rename_list(idx, &name)
                });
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
            let target_name = {
                let st = store.lock().unwrap();
                st.lists().get(store_idx).map(|list| list.name.clone())
            };
            let symbols = {
                let mut st = store.lock().unwrap();
                let _ = st.transact(|latest| {
                    let Some(idx) = target_name
                        .as_deref()
                        .and_then(|name| latest.list_index_by_name(name))
                    else {
                        return false;
                    };
                    latest.remove_list(idx)
                });
                st.current().symbols.clone()
            };
            let names: ModelRc<SharedString> = ModelRc::new(VecModel::from(
                manageable_names(&store).iter().map(Into::into).collect::<Vec<_>>(),
            ));
            app.set_manageable_list_names(names);
            app.set_managed_selected_index(0);
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
            tx.send(Request::Refresh(refresh_symbols_with_selected(
                symbols,
                &app.get_selected_symbol(),
            ))).ok();
        });
    }

    {
        let store = store.clone();
        let weak = app.as_weak();
        app.on_list_moved(move |from, to| {
            let app = weak.unwrap();
            let from_idx = from.max(0) as usize + 1;
            let to_idx = to.max(0) as usize + 1;
            let (from_name, to_name) = {
                let st = store.lock().unwrap();
                (
                    st.lists().get(from_idx).map(|list| list.name.clone()),
                    st.lists().get(to_idx).map(|list| list.name.clone()),
                )
            };
            {
                let mut st = store.lock().unwrap();
                let _ = st.transact(|latest| {
                    let Some(from_cur) = from_name
                        .as_deref()
                        .and_then(|name| latest.list_index_by_name(name))
                    else {
                        return false;
                    };
                    let to_cur = to_name
                        .as_deref()
                        .and_then(|name| latest.list_index_by_name(name))
                        .unwrap_or_else(|| to_idx.min(latest.lists().len().saturating_sub(1)));
                    latest.move_list(from_cur, to_cur)
                });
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
        let pending_removal_list = pending_removal_list.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_membership_toggled(move |list_idx, symbol, on| {
            let app = weak.unwrap();
            let idx = list_idx.max(0) as usize;
            if needs_global_remove_confirmation(idx, on) {
                // Unchecking My Symbols removes the symbol everywhere: reuse
                // the existing global remove confirmation rather than deleting
                // outright, even when a user list is currently selected.
                *pending_removal_list.lock().unwrap() = 0;
                app.set_pending_removal(symbol.clone());
                // Nothing changed yet; re-deriving from the store puts the
                // checkbox back so a cancellation leaves the state intact.
                sync_membership_checks(&app, &store, &symbol);
                return;
            }
            let target_name = {
                let st = store.lock().unwrap();
                st.lists().get(idx).map(|list| list.name.clone())
            };
            let symbols = {
                let mut st = store.lock().unwrap();
                let _ = st.transact(|latest| {
                    let Some(idx) = target_name
                        .as_deref()
                        .and_then(|name| latest.list_index_by_name(name))
                    else {
                        return false;
                    };
                    if on {
                        latest.add_symbol(idx, &symbol)
                    } else {
                        latest.remove_symbol(idx, &symbol)
                    }
                });
                st.current().symbols.clone()
            };
            // Toggles apply live: re-derive every checkbox from real membership.
            sync_membership_checks(&app, &store, &symbol);
            rebuild_rows(&app, &store, &snapshots, &change_mode, &sort);
            tx.send(Request::Refresh(refresh_symbols_with_selected(
                symbols,
                &app.get_selected_symbol(),
            ))).ok();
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
    let focus_w = focus.clone();
    let story_images_qw = story_images.clone();
    let thumb_cache_qw = thumb_cache.clone();
    let order_seq_qw = order_seq.clone();
    let feed_seq_qw = feed_seq.clone();
    let feed_art_qw = feed_art.clone();
    std::thread::spawn(move || {
        let search_client = search::default_client();
        let mut news_cache = NewsCache::default();
        while let Ok(req) = rx.recv() {
            // Drain everything already queued and drop superseded detail work
            // before spending any network calls on it.
            let mut pending = vec![req];
            while let Ok(next) = rx.try_recv() {
                pending.push(next);
            }
            let current_focus = focus_w.lock().unwrap().clone();
            let batch = coalesce_requests(pending, &current_focus);
            for req in batch {
                match req {
                    Request::Refresh(symbols) => {
                        // Keep the selected preview in the refresh batch even
                        // if selection changed while this request was queued.
                        let selected = focus_w.lock().unwrap().symbol.clone();
                        let symbols = refresh_symbols_with_selected(symbols, &selected);
                        client.set_protected_symbols(&protected_symbols(&store_w, &selected));
                        let (snaps, _failed) = match client.fetch_snapshots(&symbols) {
                            Ok(fetched) => fetched,
                            // A network failure says nothing about the market
                            // session; keep the last known status and retry soon
                            // instead of showing "Market Closed" for five minutes.
                            Err(_) => {
                                *last_refresh_w.lock().unwrap() = (now_ms(), RETRY_REFRESH_MS);
                                let focus = focus_w.lock().unwrap().clone();
                                requeue_focused_detail(&tx_w, &focus);
                                continue;
                            }
                        };
                        if snaps.is_empty() && !symbols.is_empty() {
                            // Empty data is throttling, not a closed market.
                            *last_refresh_w.lock().unwrap() = (now_ms(), RETRY_REFRESH_MS);
                            let focus = focus_w.lock().unwrap().clone();
                            requeue_focused_detail(&tx_w, &focus);
                            continue;
                        }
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
                        let weak_stats = weak.clone();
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
                        // Publish quotes, rows and the chart FIRST: the stats
                        // call below needs crumb auth and must never delay them.
                        let _ = invoke_from_event_loop(move || {
                            let app = weak.unwrap();
                            app.set_market_status(market_status.into());
                            let protected =
                                protected_symbols(&store_c, &app.get_selected_symbol());
                            {
                                let mut map = snapshots_c.lock().unwrap();
                                for s in &snaps {
                                    map.insert(s.symbol.clone(), s.clone());
                                }
                                map.prune(CACHE_CAP, |symbol| is_protected(&protected, symbol));
                            }
                            // Rows follow the DISPLAY order (manual order plus the
                            // active sort); selection is re-derived by symbol.
                            rebuild_rows(&app, &store_c, &snapshots_c, &mode_c, &sort_c);
                            let selected = app.get_selected_symbol().to_string();
                            if !selected.is_empty() {
                                if let Some(q) =
                                    snapshots_c.lock().unwrap().get(&selected).cloned()
                                {
                                    update_detail_header(&app, &q);
                                }
                                apply_cached_stats(&app, &selected, &quote_stats_c);
                                let range = range_at(app.get_selected_range());
                                // Keep the live ranges in step with the quotes;
                                // longer ranges reload on selection/range change.
                                if matches!(range, ChartRange::D1 | ChartRange::W1) {
                                    tx_c.send(Request::Series(selected, range)).ok();
                                }
                            }
                        });

                        // One batched crumb-auth quote call per refresh feeds the
                        // stats grid (FW2-F). Failures are non-fatal and run after
                        // the rows are already on screen.
                        if let Ok(stats) =
                            crate::data::quote::fetch_quote_stats(&search_client, &symbols)
                        {
                            let now = Instant::now();
                            let market_caps: Vec<(String, Option<f64>)> = stats
                                .iter()
                                .map(|s| (s.symbol.clone(), s.market_cap))
                                .collect();
                            let weak = weak_stats.clone();
                            let snapshots_c = snapshots_w.clone();
                            let store_c = store_w.clone();
                            let mode_c = mode_w.clone();
                            let sort_c = sort_w.clone();
                            let quote_stats_c = quote_stats_w.clone();
                            let _ = invoke_from_event_loop(move || {
                                let app = weak.unwrap();
                                let protected =
                                    protected_symbols(&store_c, &app.get_selected_symbol());
                                {
                                    let mut map = quote_stats_c.lock().unwrap();
                                    for s in stats {
                                        let symbol = s.symbol.clone();
                                        map.insert(&symbol, s, now);
                                    }
                                    map.prune(CACHE_CAP, |symbol| {
                                        is_protected(&protected, symbol)
                                    });
                                }
                                // Market cap also feeds the column and its sort:
                                // fold it into the cached snapshots, then repaint.
                                {
                                    let mut map = snapshots_c.lock().unwrap();
                                    for (symbol, market_cap) in &market_caps {
                                        if let Some(snapshot) = map.get_mut(symbol) {
                                            snapshot.market_cap = *market_cap;
                                        }
                                    }
                                }
                                rebuild_rows(&app, &store_c, &snapshots_c, &mode_c, &sort_c);
                                let selected = app.get_selected_symbol().to_string();
                                if !selected.is_empty()
                                    && market_caps
                                        .iter()
                                        .any(|(s, _)| s.eq_ignore_ascii_case(&selected))
                                {
                                    apply_cached_stats(&app, &selected, &quote_stats_c);
                                }
                            });
                        }
                    }
                    Request::Preview(symbol) => {
                        if !focus_w.lock().unwrap().matches_symbol(&symbol) {
                            continue;
                        }
                        // Reuse recent stats instead of refetching on every
                        // preview; the periodic refresh keeps the selected
                        // symbol's entry current. Only a stale/missing entry
                        // costs a crumb-authenticated request.
                        let now = Instant::now();
                        let mut stats = quote_stats_w
                            .lock()
                            .unwrap()
                            .get_fresh(&symbol, now)
                            .cloned();
                        if stats.is_none() {
                            if let Ok(fetched) = crate::data::quote::fetch_quote_stats(
                                &search_client,
                                std::slice::from_ref(&symbol),
                            ) {
                                if let Some(q) = fetched
                                    .into_iter()
                                    .find(|q| q.symbol.eq_ignore_ascii_case(&symbol))
                                {
                                    let now = Instant::now();
                                    // Protect the CURRENT selection: it may have
                                    // moved on while the request was in flight.
                                    let selected = focus_w.lock().unwrap().symbol.clone();
                                    let protected = protected_symbols(&store_w, &selected);
                                    let mut map = quote_stats_w.lock().unwrap();
                                    map.insert(&q.symbol, q.clone(), now);
                                    if q.symbol != symbol {
                                        map.insert(&symbol, q.clone(), now);
                                    }
                                    map.prune(CACHE_CAP, |cached| {
                                        is_protected(&protected, cached)
                                    });
                                    drop(map);
                                    stats = Some(q);
                                }
                            }
                        }
                        // Selection moved on while stats were in flight: don't
                        // spend another request on an obsolete preview.
                        if !focus_w.lock().unwrap().matches_symbol(&symbol) {
                            continue;
                        }
                        // Reuse a cached snapshot when present (periodic refresh
                        // keeps the selected preview current); fetch once otherwise.
                        let mut quote = snapshots_w.lock().unwrap().get(&symbol).cloned();
                        if quote.is_none() {
                            client.set_protected_symbols(&protected_symbols(&store_w, &symbol));
                            if let Ok((quotes, _)) =
                                client.fetch_snapshots(std::slice::from_ref(&symbol))
                            {
                                quote = quotes.into_iter().next();
                            }
                        }
                        if let Some(q) = quote.as_mut() {
                            if let Some(s) = stats.as_ref() {
                                if s.market_cap.is_some() {
                                    q.market_cap = s.market_cap;
                                }
                            }
                            let protected = protected_symbols(&store_w, &symbol);
                            let mut map = snapshots_w.lock().unwrap();
                            map.insert(symbol.clone(), q.clone());
                            map.prune(CACHE_CAP, |cached| is_protected(&protected, cached));
                        }
                        let quote_for_ui = quote.clone();
                        let weak_p = weak.clone();
                        let symbol_p = symbol.clone();
                        let quote_stats_c = quote_stats_w.clone();
                        let _ = invoke_from_event_loop(move || {
                            let app = weak_p.unwrap();
                            if app.get_selected_symbol() == symbol_p.as_str() {
                                if let Some(q) = &quote_for_ui {
                                    update_detail_header(&app, q);
                                }
                                apply_cached_stats(&app, &symbol_p, &quote_stats_c);
                            }
                        });
                    }
                    Request::Series(symbol, range) => {
                        if !focus_w.lock().unwrap().matches_series(&symbol, range) {
                            continue;
                        }
                        if let Ok((series, series_offset)) =
                            client.fetch_series_with_offset(&symbol, range)
                        {
                            // Selection or range moved on while the request was
                            // in flight: don't prepare stale labels.
                            if !focus_w.lock().unwrap().matches_series(&symbol, range) {
                                continue;
                            }
                            let (quote_offset, prev_close) =
                                series_context(&snapshots_w, &symbol);
                            let offset = series_display_offset(series_offset, quote_offset);
                            let prepared = prepare_series(&series, offset, prev_close);
                            let weak_chart = weak.clone();
                            let chart_symbol = symbol.clone();
                            let chart_stats = quote_stats_w.clone();
                            let _ = invoke_from_event_loop(move || {
                                let app = weak_chart.unwrap();
                                apply_detail_series(&app, &chart_symbol, range, &prepared, &chart_stats);
                            });
                        }
                        // A search result need not be in the current watchlist.
                        // Its chart can paint before the quote for its heading.
                        if !focus_w.lock().unwrap().matches_symbol(&symbol) {
                            continue;
                        }
                        if !snapshots_w.lock().unwrap().contains_key(&symbol) {
                            client.set_protected_symbols(&protected_symbols(&store_w, &symbol));
                            if let Ok((quotes, _)) =
                                client.fetch_snapshots(std::slice::from_ref(&symbol))
                            {
                                if let Some(quote) = quotes.into_iter().next() {
                                    let protected = protected_symbols(&store_w, &symbol);
                                    {
                                        let mut map = snapshots_w.lock().unwrap();
                                        map.insert(symbol.clone(), quote.clone());
                                        map.prune(CACHE_CAP, |cached| {
                                            is_protected(&protected, cached)
                                        });
                                    }
                                    let weak = weak.clone();
                                    let ui_symbol = symbol.clone();
                                    let _ = invoke_from_event_loop(move || {
                                        let app = weak.unwrap();
                                        if app.get_selected_symbol() == ui_symbol.as_str() {
                                            update_detail_header(&app, &quote);
                                        }
                                    });
                                    // The chart prepared before this quote had no
                                    // previous close for its 1D baseline; redraw
                                    // once now that the snapshot is cached.
                                    if range == ChartRange::D1 {
                                        tx_w.send(Request::Series(symbol.clone(), range)).ok();
                                    }
                                }
                            }
                        }
                    }
                    Request::News { symbol, force } => {
                        let business = symbol.is_empty();
                        // Ticker news is only relevant while its symbol is
                        // selected; Business News only while page 1 is shown.
                        if !thumb_feed_relevant(&focus_w.lock().unwrap(), &symbol) {
                            continue;
                        }
                        // Explicit refreshes drop the cached feed; otherwise a
                        // recent fetch is reused for a few minutes.
                        let now = Instant::now();
                        if force {
                            news_cache.remove(&symbol);
                        }
                        let items = match news_cache.get(&symbol, now) {
                            Some(items) => items,
                            None => {
                                let items = if business {
                                    news::fetch_business_news(&search_client)
                                } else {
                                    // Company name (when a quote has landed)
                                    // widens the relevance tier beyond the
                                    // bare ticker for feeds like Yahoo's.
                                    let company = snapshots_w
                                        .lock()
                                        .unwrap()
                                        .get(&symbol)
                                        .map(|quote| quote.name.clone());
                                    news::fetch_news(
                                        &search_client,
                                        &symbol,
                                        company.as_deref(),
                                    )
                                };
                                // Empty feeds mean a failure (or no news) and
                                // are never cached, so they are retried.
                                news_cache.insert(&symbol, &items, now);
                                items
                            }
                        };
                        // Drop a response whose feed was left (or whose page
                        // changed) while the request was in flight; it must not
                        // publish pending/lazy state for another feed.
                        if !thumb_feed_relevant(&focus_w.lock().unwrap(), &symbol) {
                            continue;
                        }
                        let mut prepared: Vec<NewsPrepared> = items
                            .into_iter()
                            .enumerate()
                            .map(|(index, n)| NewsPrepared {
                                title: n.title,
                                publisher: n.publisher,
                                published: n.published,
                                author: None,
                                url: n.url,
                                image_url: n.image,
                                image_path: None,
                                model_index: index,
                            })
                            .collect();

                        // Seed already-known artwork (resolved URL first, then
                        // a feed-native image URL) from the shared disk cache;
                        // warm reloads keep showing artwork instead of
                        // flashing publisher tiles.
                        let needs_thumbs =
                            seed_feed_artwork(&mut prepared, &story_images_qw, &thumb_cache_qw);

                        // Feed-native/resolved image URLs are known before the
                        // artwork worker runs; remember them immediately for
                        // early saves and persist the bounded index.
                        remember_news_images(&story_images_qw, &prepared);

                        // Publish this feed generation and its lazy rows
                        // before the UI model changes, so the viewport report
                        // triggered by the new model finds its own pending
                        // batch ready. Check focus and publish under the same
                        // locks the artwork runner uses, so a response for a
                        // feed that was just left cannot republish stale
                        // pending rows after retirement. A newer refresh
                        // replaces the old owner.
                        let generation = feed_seq_qw.fetch_add(1, Ordering::SeqCst) + 1;
                        let total_rows = prepared.len();
                        // The model gets the whole feed; `prepared` keeps only
                        // the eagerly seeded/resolved initial batch.
                        let ui_items = prepared.clone();
                        let pending = if total_rows > THUMB_BATCH {
                            prepared.split_off(THUMB_BATCH)
                        } else {
                            Vec::new()
                        };
                        {
                            let focus = focus_w.lock().unwrap();
                            let mut feed_art = feed_art_qw.lock().unwrap();
                            if !thumb_feed_relevant(&focus, &symbol) {
                                continue;
                            }
                            feed_art.publish_feed(&symbol, generation, total_rows, pending);
                        }

                        // Text first (never waits on thumbnails)...
                        let weak = weak.clone();
                        let ui_symbol = symbol.clone();
                        let feed_art_ui = feed_art_qw.clone();
                        let _ = invoke_from_event_loop(move || {
                            let app = weak.unwrap();
                            // Ignore a stale refresh for a feed generation that
                            // was already superseded before this ran.
                            if !feed_art_ui.lock().unwrap().is_current(&ui_symbol, generation) {
                                return;
                            }
                            if business && app.get_news_page() == 1 {
                                let items = ui_items.iter().map(into_news_item).collect::<Vec<_>>();
                                app.set_page_news(ModelRc::new(VecModel::from(items)));
                            } else if !business && app.get_selected_symbol() == ui_symbol.as_str() {
                                apply_news(&app, &ui_items);
                            }
                        });

                        // ...then let the thumbnail worker resolve og:image /
                        // fetch artwork for the first batch of rows that
                        // still have none, in the background and in place
                        // (bounded concurrency, stale results dropped).
                        // Seeded rows are not queued; rows past the batch
                        // wait in the generation's pending owner for viewport
                        // scheduling instead of fetching/decoding up front.
                        if needs_thumbs {
                            thumb_tx_w
                                .send(ThumbJob::Feed {
                                    order: order_seq_qw.fetch_add(1, Ordering::SeqCst) + 1,
                                    symbol,
                                    generation,
                                    items: prepared,
                                })
                                .ok();
                        }
                    }
                }
            }
        }
    });

    // ---- Search worker -----------------------------------------------------
    //
    // Only uncached remote searches wait for the typing burst to settle.
    // Quote enrichment cannot block this worker or replace its result model.
    {
        let weak = app.as_weak();
        let store_s = store.clone();
        let snapshots_s = snapshots.clone();
        let search_seq_s = search_seq.clone();
        let search_cache_s = search_cache.clone();
        std::thread::spawn(move || {
            let client = search::default_client();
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
                let results = match search::search_symbols(&client, &query) {
                    Ok(results) => results,
                    Err(_) => {
                        let weak = weak.clone();
                        let current_seq = search_seq_s.clone();
                        let _ = invoke_from_event_loop(move || {
                            if current_seq.load(Ordering::SeqCst) == seq {
                                weak.unwrap().set_search_status("Couldn't reach Yahoo Finance. Try again.".into());
                            }
                        });
                        continue;
                    }
                };
                if search_seq_s.load(Ordering::SeqCst) != seq {
                    continue;
                }
                {
                    let mut cache = search_cache_s.lock().unwrap();
                    cache.insert(&query, results.clone());
                    // At most one write per completed fetch, never per keystroke,
                    // and throttled so a burst of fetches writes once.
                    let _ = cache.save_if_dirty_throttled(search_cache::MIN_SAVE_INTERVAL);
                }
                let weak_c = weak.clone();
                let seq_c = search_seq_s.clone();
                let quotes_tx = search_quotes_tx.clone();
                let store = store_s.clone();
                let snapshots = snapshots_s.clone();
                let _ = invoke_from_event_loop(move || {
                    if seq_c.load(Ordering::SeqCst) == seq {
                        let symbols = store_ref_symbols(&store);
                        let base = search_rows(&results, &snapshots.lock().unwrap(), &symbols);
                        let app = weak_c.unwrap();
                        app.set_search_status("No matching symbols.".into());
                        if !base.is_empty() || app.get_search_results().row_count() == 0 {
                            set_search_results(&app, base);
                        }
                        if !results.is_empty() {
                            quotes_tx.send((seq, results.into_iter().map(|r| r.symbol).collect())).ok();
                        }
                    }
                });
            }
        });
    }
    {
        let weak = app.as_weak();
        let search_seq = search_seq.clone();
        let quote_stats = quote_stats.clone();
        let store = store.clone();
        let focus = focus.clone();
        std::thread::spawn(move || {
            let client = search::default_client();
            while let Ok(job) = search_quotes_rx.recv() {
                let (seq, symbols) = search_quotes_rx.try_iter().last().unwrap_or(job);
                if search_seq.load(Ordering::SeqCst) != seq {
                    continue;
                }
                let mut quotes: HashMap<_, _> = {
                    let now = Instant::now();
                    let mut cached = quote_stats.lock().unwrap();
                    symbols.iter().filter_map(|symbol| {
                        cached.get(symbol, now).cloned().map(|q| (symbol.clone(), q))
                    }).collect()
                };
                let missing: Vec<_> = symbols.into_iter().filter(|symbol| !quotes.contains_key(symbol)).collect();
                if !missing.is_empty() {
                    if let Ok(stats) = crate::data::quote::fetch_quote_stats(&client, &missing) {
                        let selected = focus.lock().unwrap().symbol.clone();
                        let protected = protected_symbols(&store, &selected);
                        let now = Instant::now();
                        {
                            let mut cached = quote_stats.lock().unwrap();
                            for q in &stats {
                                cached.insert(&q.symbol, q.clone(), now);
                            }
                            cached.prune(CACHE_CAP, |symbol| is_protected(&protected, symbol));
                        }
                        quotes.extend(stats.into_iter().map(|q| (q.symbol.clone(), q)));
                    }
                }
                let weak = weak.clone();
                let current_seq = search_seq.clone();
                let _ = invoke_from_event_loop(move || {
                    if current_seq.load(Ordering::SeqCst) != seq {
                        return;
                    }
                    let rows = weak.unwrap().get_search_results();
                    for (i, mut row) in rows.iter().enumerate() {
                        let Some(q) = quotes.get(row.symbol.as_str()) else { continue };
                        if let Some(price) = q.price {
                            row.price = session::format_price(price).into();
                        }
                        if let Some(change) = q.change_abs {
                            row.change = session::format_change_abs(change, "").into();
                            row.gain = change > 0.0;
                        }
                        if let Some(currency) = &q.currency {
                            row.currency = currency.as_str().into();
                        }
                        rows.set_row_data(i, row);
                    }
                });
            }
        });
    }

    // ---- Refresh timer -----------------------------------------------------

    let timer = Timer::default();
    {
        let store = store.clone();
        let snapshots = snapshots.clone();
        let change_mode = change_mode.clone();
        let sort = sort.clone();
        let last_refresh = last_refresh.clone();
        let tx = tx.clone();
        let weak = app.as_weak();
        timer.start(
            TimerMode::Repeated,
            Duration::from_millis(TIMER_TICK_MS),
            move || {
                let (last, interval) = *last_refresh.lock().unwrap();
                let now = now_ms();
                if now - last >= interval as i64 {
                    *last_refresh.lock().unwrap() = (now, interval);
                    let Some(app) = weak.upgrade() else { return };
                    reload_watchlist(&app, &store, &snapshots, &change_mode, &sort);
                    let selected = app.get_selected_symbol();
                    let symbols =
                        refresh_symbols_with_selected(store_ref_symbols(&store), &selected);
                    tx.send(Request::Refresh(symbols)).ok();
                }
            },
        );
    }

    // Restore the first tab's page/scroll. The detail feed applies the pending
    // scroll after it has content and an extent; a non-ticker page loads here
    // once.
    {
        let active = app.get_active_tab().max(0) as usize;
        let tab = tabs
            .lock()
            .unwrap()
            .get(active)
            .cloned()
            .unwrap_or_default();
        if tab.news_page == 0 {
            restore_news_scroll(&app, tab.news_scroll);
        } else {
            app.invoke_news_page_requested(tab.news_page);
        }
    }

    // Initial load + initial series for the preselected symbol. A `--symbol`
    // (or restored tab) outside the current watchlist is quoted too, without
    // being persisted or added to the watchlist.
    {
        let symbols = refresh_symbols_with_selected(
            store_ref_symbols(&store),
            &app.get_selected_symbol(),
        );
        tx.send(Request::Refresh(symbols)).ok();
        let selected = app.get_selected_symbol().to_string();
        if !selected.is_empty() {
            tx.send(Request::Series(selected.clone(), range_at(app.get_selected_range()))).ok();
            tx.send(Request::News {
                symbol: selected,
                force: false,
            })
            .ok();
        }
    }

    #[cfg(windows)]
    crate::window_size::install(app.window());
    app.run()?;
    // Flush any cache entry the worker inserted but could not write yet.
    if let Ok(mut cache) = search_cache.lock() {
        let _ = cache.save_if_dirty();
    }
    persist_view(&app);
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

fn cursor_position() -> (i32, i32) {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct Point {
            x: i32,
            y: i32,
        }
        #[link(name = "user32")]
        extern "system" {
            fn GetCursorPos(point: *mut Point) -> i32;
        }
        let mut point = Point { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut point);
        }
        (point.x, point.y)
    }
    #[cfg(not(windows))]
    {
        (0, 0)
    }
}

fn open_web_url(url: &str) {    if url.starts_with("https://") || url.starts_with("http://") {
        let _ = Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn();
    }
}

/// Render the Saved Stories page: every saved row appears immediately with
/// its publisher tile; rows whose artwork (saved `image_url` or the resolved
/// story-image index) is missing are then resolved by the thumbnail worker in
/// bounded batches and updated in place while the page/sequence still match.
fn show_saved_stories(
    app: &MainWindow,
    saved: &crate::data::saved::SavedStories,
    news_ui: &NewsUi,
) {
    let seq = news_ui.saved_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let items: Vec<_> = saved
        .all()
        .iter()
        .map(|story| crate::NewsItem {
            title: story.title.as_str().into(),
            publisher: story.publisher.as_str().into(),
            published: news_meta("", story.author.as_deref()).into(),
            url: story.url.as_str().into(),
            tile_initial: news::tile_initial(&story.publisher).as_str().into(),
            tile_color: news_tile_color(&story.publisher),
            ..Default::default()
        })
        .collect();
    let prepared: Vec<NewsPrepared> = {
        let images = news_ui.story_images.lock().unwrap();
        let mut prepared: Vec<NewsPrepared> = saved
            .all()
            .iter()
            .map(|story| saved_story_prepared(story, &images))
            .collect();
        for (index, item) in prepared.iter_mut().enumerate() {
            item.model_index = index;
        }
        prepared
    };
    // Placeholder rows only (no synchronous disk/network work), then bounded
    // artwork resolution for every row (legacy saves included).
    app.set_page_news(ModelRc::new(VecModel::from(items)));
    if !prepared.is_empty() {
        news_ui
            .thumb_tx
            .send(ThumbJob::Saved {
                seq,
                order: news_ui.order_seq.fetch_add(1, Ordering::SeqCst) + 1,
                items: prepared,
            })
            .ok();
    }
}

/// Build the worker's view of one saved story, falling back to the resolved
/// story-image index when the saved row itself has no `image_url` (legacy
/// rows and rows saved before the artwork URL was known).
fn saved_story_prepared(
    story: &crate::data::saved::SavedStory,
    images: &StoryImageIndex,
) -> NewsPrepared {
    let image_url = story
        .image_url
        .as_deref()
        .map(str::trim)
        .filter(|url| news::is_usable_image_url(url))
        .map(str::to_owned)
        .or_else(|| images.get(&story.url));
    NewsPrepared {
        title: story.title.clone(),
        publisher: story.publisher.clone(),
        published: String::new(),
        author: story.author.clone(),
        url: story.url.clone(),
        image_url,
        image_path: None,
        model_index: 0,
    }
}

/// Toggle a saved story against the latest on-disk file under a
/// cross-process lock. Two windows therefore merge their saves instead of the
/// last writer replacing the other's entries. Returns whether the story is now
/// saved (None when the file could not be updated).
fn toggle_saved_story(
    saved: &Shared<crate::data::saved::SavedStories>,
    path: Option<&Path>,
    story: crate::data::saved::SavedStory,
) -> Option<bool> {
    let Some(path) = path else {
        return Some(saved.lock().unwrap().toggle(story));
    };
    let lock_path = path.with_extension("lock");
    if let Some(dir) = lock_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .ok()?;
    lock.lock().ok()?;
    let mut latest = crate::data::saved::SavedStories::load(path);
    let is_saved = latest.toggle(story);
    let result = match latest.save(path) {
        Ok(()) => {
            // Only publish what reached the disk; otherwise the page shows a
            // story that vanishes on the next reload.
            *saved.lock().unwrap() = latest;
            Some(is_saved)
        }
        Err(error) => {
            eprintln!("Couldn't save Stocks stories: {error}");
            None
        }
    };
    let _ = lock.unlock();
    result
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
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn news(symbol: &str) -> Request {
        Request::News {
            symbol: symbol.into(),
            force: false,
        }
    }

    fn scratch_store(tag: &str) -> (PathBuf, WatchlistStore) {
        let dir = std::env::temp_dir().join(format!(
            "stocks-app-{}-{}-{}",
            tag,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        let store = WatchlistStore::with_path(dir.join("watchlists.json"));
        (dir, store)
    }

    #[test]
    fn membership_checks_follow_actual_lists_not_selection() {
        let (_dir, mut store) = scratch_store("membership");
        assert!(store.new_list("Tech"));
        assert!(store.add_symbol(1, "AMD"));
        // The active list is Tech, but AAPL only lives in My Symbols.
        assert!(store.set_current(1));

        let amd = membership_checks(store.lists(), "AMD");
        assert_eq!(amd.len(), 2);
        assert!(amd[0].checked, "My Symbols is the union");
        assert!(amd[1].checked, "Tech actually holds AMD");

        let aapl = membership_checks(store.lists(), "AAPL");
        assert!(aapl[0].checked, "seeded symbol stays in My Symbols");
        assert!(!aapl[1].checked, "AAPL was never added to Tech");
    }

    #[test]
    fn membership_checks_sync_after_toggles() {
        let (_dir, mut store) = scratch_store("toggles");
        assert!(store.new_list("Tech"));

        // Toggling on in Tech also checks My Symbols (union rule).
        assert!(store.add_symbol(1, "AMD"));
        let checks = membership_checks(store.lists(), "amd");
        assert!(checks.iter().all(|c| c.checked));

        // Toggling off in Tech leaves the symbol in My Symbols.
        assert!(store.remove_symbol(1, "AMD"));
        let checks = membership_checks(store.lists(), "AMD");
        assert!(checks[0].checked);
        assert!(!checks[1].checked);

        // Unchecking My Symbols removes everywhere, so nothing stays checked.
        assert!(store.remove_symbol(0, "AMD"));
        let checks = membership_checks(store.lists(), "AMD");
        assert!(checks.iter().all(|c| !c.checked));
    }

    #[test]
    fn only_my_symbols_uncheck_needs_global_confirmation() {
        assert!(needs_global_remove_confirmation(0, false));
        assert!(!needs_global_remove_confirmation(0, true));
        assert!(!needs_global_remove_confirmation(1, false));
        assert!(!needs_global_remove_confirmation(2, true));
    }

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

    #[test]
    fn detail_padding_stays_13_percent_above_and_8_percent_below() {
        assert!((DETAIL_TOP_PADDING - 0.13).abs() < 1e-12);
        assert!((BASE_PADDING - 0.08).abs() < 1e-12);
        let prices = [100.0, 120.0];
        let (low, high) = padded_bounds(&prices, DETAIL_TOP_PADDING).unwrap();
        assert!((low - 98.4).abs() < 1e-8, "low={low}");
        assert!((high - 122.6).abs() < 1e-8, "high={high}");
    }

    #[test]
    fn previous_close_maps_into_the_visible_scale() {
        let prices = [100.0, 110.0, 120.0];
        // low=98.4, high=122.6, span=24.2 — the same bounds as the path.
        let y = previous_close_y(&prices, Some(115.0)).unwrap();
        assert!((y - 31.40).abs() < 0.01, "y={y}");
        let y = previous_close_y(&prices, Some(110.0)).unwrap();
        assert!((y - 52.07).abs() < 0.01, "y={y}");
        // A value at the visible edge maps to the plot edge, not past it.
        assert_eq!(previous_close_y(&prices, Some(98.4)), Some(100.0));
        assert_eq!(previous_close_y(&prices, Some(122.6)), Some(0.0));
        // Flat series sit centered in their 0.1% fallback pad.
        assert_eq!(previous_close_y(&[50.0, 50.0], Some(50.0)), Some(50.0));
    }

    #[test]
    fn previous_close_is_omitted_when_unknown_or_out_of_scale() {
        let prices = [100.0, 110.0, 120.0];
        assert_eq!(previous_close_y(&prices, None), None);
        assert_eq!(previous_close_y(&prices, Some(0.0)), None);
        assert_eq!(previous_close_y(&prices, Some(f64::NAN)), None);
        assert_eq!(previous_close_y(&prices, Some(f64::INFINITY)), None);
        // Below the 8%-padded low / above the 13%-padded high: no fake baseline.
        assert_eq!(previous_close_y(&prices, Some(98.3)), None);
        assert_eq!(previous_close_y(&prices, Some(122.7)), None);
        assert_eq!(previous_close_y(&[], Some(110.0)), None);
    }

    #[test]
    fn series_context_reads_offset_and_usable_previous_close() {
        let mut snapshots = SnapshotCache::default();
        let mut quote = QuoteSnapshot {
            gmtoffset_sec: -14_400,
            regular_prev_close: 326.57,
            ..Default::default()
        };
        snapshots.insert("AAPL".to_string(), quote.clone());
        let shared: Shared<SnapshotCache> = Arc::new(Mutex::new(snapshots));
        assert_eq!(series_context(&shared, "AAPL"), (Some(-14_400), Some(326.57)));
        assert_eq!(series_context(&shared, "MSFT"), (None, None));
        quote.regular_prev_close = 0.0;
        shared.lock().unwrap().insert("AAPL".to_string(), quote);
        assert_eq!(series_context(&shared, "AAPL"), (Some(-14_400), None));
    }

    #[test]
    fn period_change_uses_the_selected_series_not_the_daily_quote() {
        let candles = vec![
            types::Candle { t_ms: 1, price: 100.0, volume: None, high: None, low: None },
            types::Candle { t_ms: 2, price: 110.0, volume: None, high: None, low: None },
            types::Candle { t_ms: 3, price: 120.0, volume: None, high: None, low: None },
        ];
        let series = types::Series {
            range: ChartRange::M1,
            candles,
            ..Default::default()
        };
        let prepared = prepare_series(&series, 0, Some(115.0));
        assert_eq!(prepared.period_change, "+20.00");
        assert_eq!(prepared.period_gain, Some(true));
        assert_eq!(prepared.baseline_y, None); // no 1D dotted line on long ranges

        let down = types::Series {
            range: ChartRange::Y1,
            candles: vec![
                types::Candle { t_ms: 1, price: 120.0, volume: None, high: None, low: None },
                types::Candle { t_ms: 2, price: 100.0, volume: None, high: None, low: None },
            ],
            ..Default::default()
        };
        let prepared = prepare_series(&down, 0, None);
        assert_eq!(prepared.period_change, "−20.00");
        assert_eq!(prepared.period_gain, Some(false));

        // 1D keeps the quote's daily change: no period text, real baseline.
        let intraday = types::Series { range: ChartRange::D1, ..down };
        let prepared = prepare_series(&intraday, 0, Some(110.0));
        assert_eq!(prepared.period_change, "");
        assert_eq!(prepared.period_gain, None);
        assert!(prepared.baseline_y.is_some());
    }

    #[test]
    fn period_change_prefers_chart_previous_close_as_baseline() {
        let candles = vec![
            types::Candle { t_ms: 1, price: 271.01, volume: None, high: None, low: None },
            types::Candle { t_ms: 2, price: 280.0, volume: None, high: None, low: None },
            types::Candle { t_ms: 3, price: 300.0, volume: None, high: None, low: None },
        ];
        let ytd = types::Series {
            range: ChartRange::Ytd,
            candles,
            chart_previous_close: Some(271.86),
            ..Default::default()
        };
        let prepared = prepare_series(&ytd, 0, None);
        // 300.00 - 271.86 = +28.14, not last - first candle close (+28.99).
        assert_eq!(prepared.period_change, "+28.14");
        assert_eq!(prepared.period_gain, Some(true));

        // Invalid/zero baseline falls back to the first candle close.
        let fallback = types::Series {
            chart_previous_close: Some(0.0),
            ..ytd.clone()
        };
        let prepared = prepare_series(&fallback, 0, None);
        assert_eq!(prepared.period_change, "+28.99");

        // A one-bar range still reports its move from chartPreviousClose.
        let one_bar = types::Series {
            candles: vec![types::Candle {
                t_ms: 1,
                price: 300.0,
                volume: None,
                high: None,
                low: None,
            }],
            ..ytd.clone()
        };
        let prepared = prepare_series(&one_bar, 0, None);
        assert_eq!(prepared.period_change, "+28.14");
        assert_eq!(prepared.period_gain, Some(true));
    }

    #[test]
    fn period_extremes_use_bar_highs_and_lows_when_present() {
        let series = types::Series {
            range: ChartRange::M3,
            candles: vec![
                types::Candle { t_ms: 1, price: 100.0, volume: None, high: Some(104.0), low: Some(98.0) },
                types::Candle { t_ms: 2, price: 102.0, volume: None, high: Some(101.0), low: Some(99.0) },
                types::Candle { t_ms: 3, price: 101.0, volume: None, high: Some(103.0), low: Some(97.5) },
            ],
            ..Default::default()
        };
        let prepared = prepare_series(&series, 0, None);
        // High is the true bar high (104.0), low the true bar low (97.5).
        assert_eq!(prepared.range_high, Some(104.0));
        assert_eq!(prepared.range_low, Some(97.5));
    }

    #[test]
    fn chart_trend_follows_the_period_only_beyond_one_day() {
        assert!(chart_gain(ChartRange::D1, Some(false), true));
        assert!(!chart_gain(ChartRange::W1, Some(false), true));
        assert!(chart_gain(ChartRange::M1, Some(true), false));
        // Missing period data falls back to the regular-session trend.
        assert!(!chart_gain(ChartRange::Y5, None, false));
        assert!(chart_gain(ChartRange::All, None, true));
    }

    #[test]
    fn regular_change_and_extended_line_survive_period_chart() {
        let quote = QuoteSnapshot {
            symbol: "AAPL".into(),
            regular_price: 102.4,
            regular_prev_close: 100.0,
            extended_price: Some(103.0),
            extended_prev_close: Some(102.4),
            session: MarketSession::PostMarket,
            ..Default::default()
        };
        let row = prepare_row(&quote, ChangeMode::default());
        assert_eq!(row.change, "+2.40"); // visible regular-session change
        assert!(row.gain);
        assert_eq!(row.secondary, "After hours +0.59%"); // separate line

        let series = types::Series {
            range: ChartRange::M1,
            candles: vec![
                types::Candle { t_ms: 1, price: 98.0, volume: None, high: None, low: None },
                types::Candle { t_ms: 2, price: 110.0, volume: None, high: None, low: None },
            ],
            ..Default::default()
        };
        let prepared = prepare_series(&series, 0, None);
        assert_eq!(prepared.period_change, "+12.00");
        // Computing period performance never rewrites the quote's numbers.
        assert_eq!(row.change, "+2.40");
        assert_eq!(row.secondary, "After hours +0.59%");
    }

    fn syms(symbols: &[&str]) -> Vec<String> {
        symbols.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn refresh_includes_selected_preview_without_duplicating_watchlist_symbols() {
        let watchlist = syms(&["AAPL", "MSFT"]);
        assert_eq!(
            refresh_symbols_with_selected(watchlist.clone(), "NVDA"),
            syms(&["AAPL", "MSFT", "NVDA"])
        );
        // Case-insensitive dedupe leaves the watchlist order untouched.
        assert_eq!(
            refresh_symbols_with_selected(watchlist.clone(), "msft"),
            watchlist
        );
        // Empty selection adds nothing.
        assert_eq!(
            refresh_symbols_with_selected(watchlist.clone(), "  "),
            watchlist
        );
        // Trims the selected symbol before appending it.
        assert_eq!(
            refresh_symbols_with_selected(watchlist, " NVDA "),
            syms(&["AAPL", "MSFT", "NVDA"])
        );
    }

    #[test]
    fn coalesce_keeps_latest_focused_detail_requests() {
        let focus = DetailFocus {
            symbol: "NVDA".into(),
            range: ChartRange::D1,
            page: 0,
        };
        let pending = vec![
            Request::Preview("AAPL".into()),
            Request::Series("AAPL".into(), ChartRange::D1),
            news("AAPL"),
            Request::Preview("NVDA".into()),
            Request::Series("NVDA".into(), ChartRange::M1),
            news("NVDA"),
            Request::Series("NVDA".into(), ChartRange::D1),
            news(""),
        ];
        let kept = coalesce_requests(pending, &focus);
        assert_eq!(
            kept,
            vec![
                Request::Series("NVDA".into(), ChartRange::D1),
                Request::Preview("NVDA".into()),
                news("NVDA"),
                news(""),
            ]
        );
    }

    #[test]
    fn coalesce_lets_refresh_cover_selected_preview_and_series() {
        let focus = DetailFocus {
            symbol: "NVDA".into(),
            range: ChartRange::D1,
            page: 0,
        };
        let pending = vec![
            Request::Refresh(syms(&["AAPL"])),
            Request::Preview("NVDA".into()),
            Request::Series("NVDA".into(), ChartRange::D1),
            news("NVDA"),
            news(""),
            Request::Refresh(syms(&["MSFT", "NVDA"])),
        ];
        let kept = coalesce_requests(pending, &focus);
        assert_eq!(
            kept,
            vec![
                Request::Refresh(syms(&["MSFT", "NVDA"])),
                news("NVDA"),
                news(""),
            ]
        );
    }

    #[test]
    fn coalesce_keeps_detail_when_refresh_lacks_the_selection() {
        let focus = DetailFocus {
            symbol: "NVDA".into(),
            range: ChartRange::D1,
            page: 0,
        };
        let pending = vec![
            Request::Refresh(syms(&["AAPL"])),
            Request::Preview("NVDA".into()),
            Request::Series("NVDA".into(), ChartRange::D1),
            news("NVDA"),
        ];
        let kept = coalesce_requests(pending, &focus);
        assert_eq!(
            kept,
            vec![
                Request::Refresh(syms(&["AAPL"])),
                Request::Series("NVDA".into(), ChartRange::D1),
                Request::Preview("NVDA".into()),
                news("NVDA"),
            ]
        );
    }

    #[test]
    fn coalesce_keeps_long_range_series_next_to_a_refresh() {
        let focus = DetailFocus {
            symbol: "NVDA".into(),
            range: ChartRange::M1,
            page: 0,
        };
        let pending = vec![
            Request::Refresh(syms(&["MSFT", "NVDA"])),
            Request::Series("NVDA".into(), ChartRange::M1),
        ];
        let kept = coalesce_requests(pending, &focus);
        // A refresh only re-requests 1D/1W series, so the long-range chart
        // request must survive (it is the only thing that will load it).
        assert_eq!(
            kept,
            vec![
                Request::Refresh(syms(&["MSFT", "NVDA"])),
                Request::Series("NVDA".into(), ChartRange::M1),
            ]
        );
    }

    #[test]
    fn series_display_offset_prefers_chart_metadata_then_quote() {
        assert_eq!(series_display_offset(Some(-18_000), Some(3_600)), -18_000);
        assert_eq!(series_display_offset(None, Some(-18_000)), -18_000);
        assert_eq!(series_display_offset(None, None), 0);
        // A reported UTC+0 exchange offset must not fall back to the quote.
        assert_eq!(series_display_offset(Some(0), Some(-18_000)), 0);
    }

    #[test]
    fn saved_story_toggles_merge_across_stale_windows() {
        use crate::data::saved::{SavedStories, SavedStory};

        let dir = std::env::temp_dir().join(format!(
            "stocks-saved-merge-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let path = dir.join("stocks").join("saved-stories.json");
        let story = |url: &str, saved_at: i64| SavedStory {
            title: url.to_uppercase(),
            url: url.to_string(),
            publisher: "Test".into(),
            saved_at,
            image_url: None,
            author: None,
        };
        // Two windows each loaded the (empty) file before either saved.
        let window_a: Shared<SavedStories> = Arc::new(Mutex::new(SavedStories::load(&path)));
        let window_b: Shared<SavedStories> = Arc::new(Mutex::new(SavedStories::load(&path)));

        assert_eq!(toggle_saved_story(&window_a, Some(&path), story("https://a", 1)), Some(true));
        assert_eq!(toggle_saved_story(&window_b, Some(&path), story("https://b", 2)), Some(true));
        // Toggling an already-saved URL removes it; the other window's entry stays.
        assert_eq!(toggle_saved_story(&window_b, Some(&path), story("https://a", 1)), Some(false));

        let disk = SavedStories::load(&path);
        assert!(!disk.contains("https://a"));
        assert!(disk.contains("https://b"));
        assert_eq!(window_b.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manage_selection_follows_the_list_name() {
        let names = |values: &[&str]| -> Vec<SharedString> {
            values.iter().map(|name| SharedString::from(*name)).collect()
        };
        assert_eq!(manage_selection_by_name(&names(&["D1", "D2", "D3"]), Some("D2")), 1);
        // D1 was deleted in another window: D2 is now first, not missing.
        assert_eq!(manage_selection_by_name(&names(&["D2", "D3"]), Some("D2")), 0);
        // The selected list disappeared: fall back to the first row.
        assert_eq!(manage_selection_by_name(&names(&["D3"]), Some("D2")), 0);
        assert_eq!(manage_selection_by_name(&names(&["D3"]), None), 0);
    }

    #[test]
    fn saved_story_failure_does_not_publish_in_memory() {
        use crate::data::saved::{SavedStories, SavedStory};

        let dir = std::env::temp_dir().join(format!(
            "stocks-saved-failure-{}-{}",
            std::process::id(),
            now_ms()
        ));
        // A directory at the target path makes the final rename fail.
        let path = dir.join("stories.json");
        std::fs::create_dir_all(&path).unwrap();
        let window: Shared<SavedStories> = Arc::new(Mutex::new(SavedStories::load(&path)));
        let story = SavedStory {
            title: "Story".into(),
            url: "https://example.com/story".into(),
            publisher: "Test".into(),
            saved_at: 1,
            image_url: None,
            author: None,
        };
        assert_eq!(toggle_saved_story(&window, Some(&path), story), None);
        assert!(window.lock().unwrap().is_empty(), "failed save is not published");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn range_extremes_replace_only_high_and_low() {
        let items: Vec<StatItem> = STATS_LABELS
            .iter()
            .map(|label| StatItem {
                label: (*label).into(),
                value: "1".into(),
            })
            .collect();
        let model: ModelRc<StatItem> = ModelRc::new(VecModel::from(items));
        let updated = with_range_extremes(model, "109.90", "98.33");
        assert_eq!(updated.row_data(4).unwrap().value, "109.90");
        assert_eq!(updated.row_data(8).unwrap().value, "98.33");
        assert_eq!(updated.row_data(0).unwrap().value, "1");
        // Empty values leave the quote's own figure alone.
        let untouched = with_range_extremes(updated, "", "");
        assert_eq!(untouched.row_data(4).unwrap().value, "109.90");
    }

    #[test]
    fn prepared_series_reports_period_extremes() {
        let series = types::Series {
            range: ChartRange::M1,
            candles: vec![
                types::Candle { t_ms: 1, price: 100.0, volume: None, high: None, low: None },
                types::Candle { t_ms: 2, price: 120.0, volume: None, high: None, low: None },
                types::Candle { t_ms: 3, price: 90.0, volume: None, high: None, low: None },
            ],
            ..Default::default()
        };
        let prepared = prepare_series(&series, 0, None);
        assert_eq!(prepared.range_high, Some(120.0));
        assert_eq!(prepared.range_low, Some(90.0));
    }

    #[test]
    fn failed_refresh_requeues_the_focused_detail() {
        let (tx, rx) = mpsc::channel();
        let focus = DetailFocus {
            symbol: "AAPL".into(),
            range: ChartRange::M1,
            page: 0,
        };
        requeue_focused_detail(&tx, &focus);
        assert_eq!(rx.try_recv().unwrap(), Request::Series("AAPL".into(), ChartRange::M1));
        assert_eq!(rx.try_recv().unwrap(), Request::Preview("AAPL".into()));
        requeue_focused_detail(&tx, &DetailFocus::default());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn resize_geometry_follows_the_dragged_edge_or_corner() {
        let base = ((1000.0, 700.0), (100, 50));
        let scale = 2.0;
        // Right edge: grow, origin fixed.
        assert_eq!(
            resized_geometry(1, (40.0, 30.0), base, scale),
            ((1040.0, 700.0), (100, 50))
        );
        // Left edge dragged right: shrink, left edge follows the pointer.
        assert_eq!(
            resized_geometry(4, (40.0, 0.0), base, scale),
            ((960.0, 700.0), (180, 50))
        );
        // Left edge dragged left: grow leftwards.
        assert_eq!(
            resized_geometry(4, (-40.0, 0.0), base, scale),
            ((1040.0, 700.0), (20, 50))
        );
        // Bottom-left corner.
        assert_eq!(
            resized_geometry(6, (40.0, 30.0), base, scale),
            ((960.0, 730.0), (180, 50))
        );
        // Top-left corner moves both origins.
        assert_eq!(
            resized_geometry(12, (-40.0, -30.0), base, scale),
            ((1040.0, 730.0), (20, -10))
        );
        // Clamping at the minimum keeps the opposite (right) edge fixed.
        assert_eq!(
            resized_geometry(4, (1000.0, 0.0), base, scale),
            ((700.0, 700.0), (700, 50))
        );
    }

    fn stats_for(symbol: &str, market_cap: f64) -> crate::data::quote::QuoteStats {
        crate::data::quote::QuoteStats {
            symbol: symbol.into(),
            open: None,
            day_high: None,
            day_low: None,
            volume: None,
            pe_ratio: None,
            market_cap: Some(market_cap),
            avg_vol_3m: None,
            fifty_two_week_high: None,
            fifty_two_week_low: None,
            yield_pct: None,
            beta: None,
            eps: None,
            price: None,
            change_abs: None,
            currency: None,
            earnings_date: None,
        }
    }

    fn snapshot(symbol: &str) -> QuoteSnapshot {
        QuoteSnapshot {
            symbol: symbol.into(),
            ..Default::default()
        }
    }

    #[test]
    fn snapshot_cache_prunes_oldest_but_keeps_protected() {
        let mut cache = SnapshotCache::default();
        for symbol in ["A", "B", "C", "D"] {
            cache.insert(symbol.into(), snapshot(symbol));
        }
        let protected = vec!["A".to_string()];
        cache.prune(2, |symbol| is_protected(&protected, symbol));
        assert_eq!(cache.len(), 2);
        assert!(cache.contains_key("A"), "protected symbol survives");
        assert!(cache.contains_key("D"), "newest unprotected survives");
        assert!(!cache.contains_key("B") && !cache.contains_key("C"));

        // A re-insert moves the symbol to the back, so it is no longer oldest.
        cache.insert("B".into(), snapshot("B"));
        cache.prune(2, |symbol| is_protected(&protected, symbol));
        assert!(cache.contains_key("B"));
        assert!(!cache.contains_key("D"));

        // When everything left is protected the cap yields to correctness.
        cache.prune(0, |_| true);
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn stats_cache_reuses_only_fresh_entries_and_prunes_lru() {
        let now = Instant::now();
        let mut cache = StatsCache::default();
        cache.insert("AAPL", stats_for("AAPL", 1.0), now);

        let just_before = now.checked_add(STATS_TTL).unwrap() - Duration::from_secs(1);
        assert!(cache.get_fresh("AAPL", just_before).is_some());
        let at_ttl = now.checked_add(STATS_TTL).unwrap();
        assert!(cache.get_fresh("AAPL", at_ttl).is_none(), "TTL expired");
        assert!(cache.get("AAPL", at_ttl).is_some(), "stale entry still displays");

        // LRU: MSFT was read later than NVDA, so NVDA goes first.
        cache.insert("MSFT", stats_for("MSFT", 2.0), now);
        cache.insert("NVDA", stats_for("NVDA", 3.0), now);
        cache.get("MSFT", now + Duration::from_secs(1));
        cache.prune(2, |symbol| symbol == "AAPL");
        assert!(cache.get("AAPL", now).is_some(), "protected never evicted");
        assert!(cache.get("MSFT", now).is_some());
        assert!(cache.get("NVDA", now).is_none());
    }

    #[test]
    fn news_cache_expires_and_never_stores_failures() {
        let now = Instant::now();
        let item = |title: &str| news::NewsItem {
            title: title.into(),
            publisher: String::new(),
            published: String::new(),
            url: String::new(),
            image: None,
        };
        let mut cache = NewsCache::default();

        // An empty feed is a failure (or no news): not cached.
        cache.insert("AAPL", &[], now);
        assert!(cache.get("AAPL", now).is_none());

        cache.insert("AAPL", &[item("Headline")], now);
        let just_before = now.checked_add(NEWS_TTL).unwrap() - Duration::from_secs(1);
        assert_eq!(cache.get("AAPL", just_before).unwrap().len(), 1);
        let at_ttl = now.checked_add(NEWS_TTL).unwrap();
        assert!(cache.get("AAPL", at_ttl).is_none(), "expired");

        // The business feed uses "" as its key and can be dropped for an
        // explicit refresh.
        cache.insert("", &[item("Market")], now);
        assert!(cache.get("", now).is_some());
        cache.remove("");
        assert!(cache.get("", now).is_none());
    }

    #[test]
    fn leaving_the_ticker_captures_its_offset_first() {
        // content-y is negative while scrolled down; the tab stores the
        // positive offset.
        let business = news_page_scroll(0, 1, 0.0, 240.0);
        assert_eq!(business.capture, Some(240.0));
        assert_eq!(business.restore, None);

        let saved = news_page_scroll(0, 2, 0.0, 240.0);
        assert_eq!(saved.capture, Some(240.0));

        // Leaving at the top still records a clean 0 (never a negative one).
        assert_eq!(news_page_scroll(0, 1, 90.0, 0.0).capture, Some(0.0));
        assert_eq!(news_page_scroll(0, 1, 0.0, 180.0).capture, Some(180.0));
        assert_eq!(news_page_scroll(0, 1, 0.0, -20.0).capture, Some(0.0));
    }

    #[test]
    fn returning_to_the_ticker_restores_only_that_tab() {
        assert_eq!(news_page_scroll(1, 0, 320.0, 0.0).restore, Some(320.0));
        assert_eq!(news_page_scroll(2, 0, 320.0, 0.0).restore, Some(320.0));
        // A stray negative offset restores to the top, never below it.
        assert_eq!(news_page_scroll(1, 0, -50.0, 0.0).restore, Some(0.0));
        // Business <-> saved keeps the tab's ticker offset untouched.
        assert_eq!(
            news_page_scroll(1, 2, 320.0, 0.0),
            NewsPageScroll {
                capture: None,
                restore: None,
            }
        );
        // Same page is a no-op.
        assert_eq!(
            news_page_scroll(0, 0, 320.0, 120.0),
            NewsPageScroll {
                capture: None,
                restore: None,
            }
        );
    }

    #[test]
    fn outstanding_restoration_wins_over_the_unmoved_feed() {
        // Pending has not landed yet: keep the intended offset.
        assert_eq!(ticker_offset(500.0, 0.0), 500.0);
        // Applied (pending cleared): the feed position is authoritative.
        assert_eq!(ticker_offset(-1.0, -320.0), 320.0);
        // Overscroll above the top never becomes a negative offset.
        assert_eq!(ticker_offset(-1.0, 40.0), 0.0);
    }

    #[test]
    fn story_image_index_trims_ignores_blank_and_evicts_oldest() {
        let mut index = StoryImageIndex::default();
        index.insert("  https://example.com/a  ", "  https://img.example.com/a.jpg  ");
        index.insert("https://example.com/blank", "   ");
        index.insert("", "https://img.example.com/orphan.jpg");
        assert_eq!(
            index.get("https://example.com/a").as_deref(),
            Some("https://img.example.com/a.jpg")
        );
        assert_eq!(index.get("https://example.com/blank"), None);
        assert!(index.images.len() == 1);

        for i in 0..STORY_IMAGE_CAP {
            index.insert(
                &format!("https://example.com/{i}"),
                &format!("https://img.example.com/{i}.jpg"),
            );
        }
        assert_eq!(index.images.len(), STORY_IMAGE_CAP);
        assert_eq!(index.get("https://example.com/a"), None, "oldest evicted");
        assert!(index.get("https://example.com/0").is_some());

        // Re-inserting refreshes recency: 0 is no longer the oldest.
        index.insert("https://example.com/0", "https://img.example.com/0.jpg");
        index.insert("https://example.com/new", "https://img.example.com/new.jpg");
        assert!(index.get("https://example.com/0").is_some());
        assert!(index.get("https://example.com/1").is_none(), "next oldest evicted");
    }

    #[test]
    fn thumb_meta_cache_remembers_hits_and_misses_within_cap() {
        let mut meta = ThumbMetaCache::default();
        assert_eq!(meta.get("https://example.com/a"), None, "not looked up");
        meta.insert("https://example.com/a", None, None);
        assert_eq!(
            meta.get("https://example.com/a"),
            Some(ThumbMeta::default()),
            "cached miss avoids refetching HTML"
        );
        meta.entries.get_mut("https://example.com/a").unwrap().1 =
            Instant::now() - THUMB_MISS_TTL;
        assert_eq!(meta.get("https://example.com/a"), None, "expired miss can retry");
        meta.insert(
            "https://example.com/a",
            Some("https://img.example.com/a.jpg".into()),
            Some("Brit Morse".into()),
        );
        assert_eq!(
            meta.get("https://example.com/a"),
            Some(ThumbMeta {
                image: Some("https://img.example.com/a.jpg".into()),
                author: Some("Brit Morse".into()),
            })
        );

        for i in 0..THUMB_META_CAP + 4 {
            meta.insert(
                &format!("https://example.com/{i}"),
                Some(format!("https://img.example.com/{i}.jpg")),
                None,
            );
        }
        assert_eq!(meta.entries.len(), THUMB_META_CAP);
        assert_eq!(meta.get("https://example.com/a"), None, "oldest evicted");
    }

    fn prepared_news(url: &str, image_url: Option<&str>) -> NewsPrepared {
        NewsPrepared {
            title: url.to_string(),
            publisher: "P".into(),
            published: String::new(),
            author: None,
            url: url.to_string(),
            image_url: image_url.map(str::to_owned),
            image_path: None,
            model_index: 0,
        }
    }

    fn prepared_at(index: usize) -> NewsPrepared {
        let mut item = prepared_news(&format!("https://example.com/{index}"), None);
        item.model_index = index;
        item
    }

    fn pending_feed(start: usize, total: usize) -> Vec<NewsPrepared> {
        (start..total).map(prepared_at).collect()
    }

    fn batch_indices(batch: &[ScheduledFeedBatch]) -> Vec<usize> {
        batch
            .iter()
            .flat_map(|job| job.items.iter().map(|item| item.model_index))
            .collect()
    }

    #[test]
    fn coalesce_thumb_jobs_preserves_disjoint_same_feed_batches_and_drops_stale_generations() {
        let feed = |order: u64, symbol: &str, generation: u64, index: usize| ThumbJob::Feed {
            order,
            symbol: symbol.into(),
            generation,
            items: vec![prepared_at(index)],
        };
        // Two disjoint batches of the same current feed generation coexist,
        // while older generations of the same feed are dropped. Business is
        // an independent key and survives. Newest work is served first.
        let batch = coalesce_thumb_jobs(vec![
            feed(1, "AAPL", 10, 0),
            feed(2, "AAPL", 10, 12),
            feed(3, "AAPL", 9, 24),
            feed(4, "", 5, 0),
            feed(6, "", 4, 12),
        ]);
        assert_eq!(
            batch.iter().map(ThumbJob::order).collect::<Vec<_>>(),
            vec![4, 2, 1]
        );
        let bytes = batch
            .iter()
            .filter_map(|job| match job {
                ThumbJob::Feed {
                    symbol,
                    generation,
                    items,
                    ..
                } if symbol == "AAPL" => Some((*generation, items[0].model_index)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(bytes, vec![(10, 12), (10, 0)]);
        assert!(matches!(
            &batch[0],
            ThumbJob::Feed { symbol, generation: 5, .. } if symbol.is_empty()
        ));
        assert!(
            !batch.iter().any(|job| matches!(
                job,
                ThumbJob::Feed { generation: 9 | 4, .. }
            )),
            "older feed generations are stale"
        );

        // A newer Saved job is not starved by an older Feed job; an older
        // Saved generation is dropped.
        let saved_new = ThumbJob::Saved {
            seq: 2,
            order: 8,
            items: vec![],
        };
        let saved_old = ThumbJob::Saved {
            seq: 1,
            order: 7,
            items: vec![],
        };
        let batch = coalesce_thumb_jobs(vec![saved_old, feed(2, "AAPL", 10, 0), saved_new]);
        assert_eq!(
            batch.iter().map(ThumbJob::order).collect::<Vec<_>>(),
            vec![8, 2]
        );
        assert!(matches!(batch[0], ThumbJob::Saved { seq: 2, .. }));
        assert!(matches!(batch[1], ThumbJob::Feed { .. }));
    }

    #[test]
    fn business_feed_is_relevant_only_while_page_one_is_visible() {
        let mut focus = DetailFocus {
            symbol: "AAPL".into(),
            range: ChartRange::D1,
            page: 0,
        };
        assert!(thumb_feed_relevant(&focus, "AAPL"));
        assert!(!thumb_feed_relevant(&focus, "MSFT"));
        assert!(!thumb_feed_relevant(&focus, ""), "Business hidden on the ticker page");
        focus.page = 1;
        assert!(thumb_feed_relevant(&focus, ""), "Business visible on page 1");
        assert!(
            thumb_feed_relevant(&focus, "AAPL"),
            "ticker job is kept for the return"
        );
        focus.page = 2;
        assert!(!thumb_feed_relevant(&focus, ""), "Business hidden on Saved Stories");
        assert!(thumb_feed_relevant(&focus, "AAPL"));
    }

    fn thumb_task(order: u64, symbol: &str, generation: u64, index: usize) -> ThumbTask {
        ThumbTask {
            order,
            kind: ThumbTaskKind::Feed {
                symbol: symbol.into(),
                generation,
            },
            index,
            item: prepared_news(&format!("https://example.com/{symbol}/{index}"), None),
        }
    }

    #[test]
    fn thumb_scheduler_reserves_a_worker_for_the_newest_ticker_job() {
        let mut sched = ThumbScheduler::default();
        for index in 0..5 {
            sched.enqueue(thumb_task(10, "AAPL", 1, index));
        }
        // The old job fills the per-order cap; no fourth old item starts.
        for _ in 0..THUMB_CONCURRENCY {
            assert!(sched.take_next().is_some());
        }
        assert!(
            sched.take_next().is_none(),
            "older job is capped at THUMB_CONCURRENCY"
        );

        // A symbol switch queues the newest ticker job; it starts immediately
        // on the reserved worker even though the old job's requests are still
        // in flight.
        sched.enqueue(thumb_task(11, "NVDA", 2, 0));
        let newest = sched.take_next().expect("reserved slot serves newest job");
        assert_eq!(newest.order, 11);
        assert!(matches!(newest.kind, ThumbTaskKind::Feed { ref symbol, .. } if symbol == "NVDA"));

        // When one old request returns, the old job resumes and its cap still
        // bounds its parallelism.
        assert!(!sched.finish(10));
        assert_eq!(sched.take_next().map(|t| t.order), Some(10));
        assert!(
            sched.take_next().is_none(),
            "old order remains capped and newest order has no queued work"
        );
        // Finishing every started task reports idle for one index persist.
        for _ in 0..THUMB_CONCURRENCY {
            assert!(!sched.finish(10), "one old task remains queued");
        }
        assert!(!sched.finish(11), "queued old task still pending");
        assert!(sched.take_next().is_some(), "one old task remained queued");
        assert!(sched.finish(10), "idle once the final task finishes");
    }

    #[test]
    fn thumb_scheduler_keeps_disjoint_same_feed_batches_and_replaces_old_generations() {
        let mut sched = ThumbScheduler::default();
        sched.enqueue(thumb_task(1, "AAPL", 10, 0));
        sched.enqueue(thumb_task(1, "AAPL", 10, 1));
        sched.enqueue(thumb_task(1, "", 5, 0)); // Business job from the same burst
        sched.enqueue(thumb_task(2, "AAPL", 10, 12)); // next lazy batch, same generation
        assert_eq!(sched.queue.len(), 4, "same-feed disjoint rows stay queued");

        // Within one generation a repeated row replaces only itself.
        sched.enqueue(thumb_task(3, "AAPL", 10, 12));
        assert_eq!(
            sched
                .queue
                .iter()
                .filter(|task| {
                    matches!(&task.kind, ThumbTaskKind::Feed { symbol, generation: 10 } if symbol == "AAPL")
                        && task.index == 12
                })
                .count(),
            1,
            "only the replaced row is dropped"
        );
        assert_eq!(sched.queue.len(), 4);

        // A newer feed generation retires all queued rows from the older
        // generation of that symbol, but leaves Business and other streams.
        sched.enqueue(thumb_task(4, "AAPL", 11, 0));
        let first = sched.take_next().expect("newest ticker generation");
        assert_eq!((first.order, first.index), (4, 0));
        assert!(
            matches!(first.kind, ThumbTaskKind::Feed { generation: 11, .. }),
            "stale generation never starts"
        );
        let mut remaining = Vec::new();
        while let Some(task) = sched.take_next() {
            remaining.push((task.order, task.index, task.kind.clone()));
        }
        assert!(
            remaining.iter().all(|(_, _, kind)| !matches!(kind, ThumbTaskKind::Feed { generation: 10, .. })),
            "older AAPL generation rows were superseded: {remaining:?}"
        );
        assert!(
            remaining.iter().any(|(_, _, kind)| matches!(
                kind,
                ThumbTaskKind::Feed { symbol, generation: 5 } if symbol.is_empty()
            )),
            "Business work is a separate key"
        );
    }

    #[test]
    fn thumb_job_into_tasks_skips_seeded_rows_and_keeps_row_index() {
        let mut items = vec![
            prepared_news("https://example.com/0", None),
            prepared_news("https://example.com/1", None),
            prepared_news("https://example.com/2", None),
        ];
        items[1].image_path = Some(PathBuf::from("cached.png"));
        for (index, item) in items.iter_mut().enumerate() {
            item.model_index = index;
        }
        let job = ThumbJob::Feed {
            order: 5,
            symbol: "AAPL".into(),
            generation: 7,
            items,
        };
        let tasks = job.into_tasks();
        assert_eq!(tasks.len(), 2);
        assert_eq!(
            tasks.iter().map(|task| task.index).collect::<Vec<_>>(),
            vec![0, 2],
            "seeded row 1 is skipped without shifting the remaining row indices"
        );
        assert!(tasks.iter().all(|task| task.order == 5));
        assert!(tasks.iter().all(|task| matches!(
            task.kind,
            ThumbTaskKind::Feed { generation: 7, .. }
        )));
    }

    #[test]
    fn thumb_scheduler_task_relevance_tracks_focus_feed_owner_and_saved_generation() {
        let mut art = FeedArtworkState::default();
        art.publish_feed("AAPL", 7, 20, pending_feed(12, 20));
        art.publish_feed("", 6, 20, pending_feed(12, 20));
        let saved = ThumbTaskKind::Saved { seq: 7 };
        let mut focus = DetailFocus {
            symbol: "AAPL".into(),
            range: ChartRange::D1,
            page: 2,
        };
        assert!(thumb_task_relevant(&saved, &focus, 7, &art));
        assert!(!thumb_task_relevant(&saved, &focus, 8, &art), "page generation changed");
        focus.page = 0;
        assert!(!thumb_task_relevant(&saved, &focus, 7, &art), "Saved page left");

        let ticker = ThumbTaskKind::Feed {
            symbol: "AAPL".into(),
            generation: 7,
        };
        assert!(thumb_task_relevant(&ticker, &focus, 7, &art), "ticker work kept for return");
        assert!(
            !thumb_task_relevant(
                &ThumbTaskKind::Feed {
                    symbol: "AAPL".into(),
                    generation: 6,
                },
                &focus,
                7,
                &art,
            ),
            "old feed generation is stale even for the selected symbol"
        );
        assert!(
            !thumb_task_relevant(
                &ThumbTaskKind::Feed {
                    symbol: "NVDA".into(),
                    generation: 7,
                },
                &focus,
                7,
                &art,
            ),
            "feed with no current owner/ticker mismatch is skipped"
        );
        focus.symbol = "NVDA".into();
        assert!(
            !thumb_task_relevant(&ticker, &focus, 7, &art),
            "retired ticker feed stays irrelevant even if selected"
        );
        focus.symbol = "AAPL".into();
        focus.page = 1;
        assert!(thumb_task_relevant(
            &ThumbTaskKind::Feed {
                symbol: String::new(),
                generation: 6,
            },
            &focus,
            7,
            &art,
        ));
        assert!(
            !thumb_task_relevant(
                &ThumbTaskKind::Feed {
                    symbol: String::new(),
                    generation: 5,
                },
                &focus,
                7,
                &art,
            ),
            "superseded Business generation is skipped"
        );
        focus.page = 2;
        assert!(!thumb_task_relevant(
            &ThumbTaskKind::Feed {
                symbol: String::new(),
                generation: 6,
            },
            &focus,
            7,
            &art,
        ));
    }

    #[test]
    fn feed_artwork_viewport_batches_cover_visible_stories_and_large_viewports() {
        let mut art = FeedArtworkState::default();
        art.publish_feed("AAPL", 5, 30, pending_feed(THUMB_BATCH, 30));
        // 1-column viewport showing 0..11 reaches the next pending row within
        // the lookahead; one full batch is queued, not every remaining row.
        let first = art.take_for_viewport("AAPL", 0, 11, THUMB_BATCH);
        assert_eq!(batch_indices(&first), (12..24).collect::<Vec<_>>());
        assert_eq!(first[0].symbol, "AAPL");
        assert_eq!(first[0].generation, 5);
        assert!(
            art.take_for_viewport("AAPL", 0, 11, THUMB_BATCH).is_empty(),
            "same viewport does not reschedule already queued rows"
        );

        // 2/3-column grids report story indices, not row indices: stories
        // 0..19 in a 3-column layout only reach story 20 + ahead 4 => pending
        // starts at 24, so nothing runs until the visible range reaches it.
        assert!(
            art.take_for_viewport("AAPL", 0, 19, THUMB_BATCH).is_empty(),
            "rows below the lookahead stay lazy"
        );
        assert!(
            art.take_for_viewport("AAPL", 30, 40, THUMB_BATCH).is_empty(),
            "a stale viewport beyond the feed does not drain pending rows"
        );
        let tail = art.take_for_viewport("AAPL", 0, 20, THUMB_BATCH);
        assert_eq!(batch_indices(&tail), (24..30).collect::<Vec<_>>());
        assert!(art.take_for_viewport("AAPL", 0, 29, THUMB_BATCH).is_empty());

        // A viewport spanning more than one batch schedules every visible
        // batch in bounded jobs.
        let mut wide = FeedArtworkState::default();
        wide.publish_feed("AAPL", 6, 30, pending_feed(THUMB_BATCH, 30));
        let all = wide.take_for_viewport("AAPL", 0, 29, THUMB_BATCH);
        assert_eq!(all.len(), 2);
        assert_eq!(batch_indices(&all), (12..30).collect::<Vec<_>>());
        assert!(all.iter().all(|batch| batch.items.len() <= THUMB_BATCH));
    }

    #[test]
    fn feed_artwork_viewport_jump_does_not_drain_skipped_rows() {
        let mut art = FeedArtworkState::default();
        art.publish_feed("AAPL", 9, 60, pending_feed(THUMB_BATCH, 60));
        let jump = art.take_for_viewport("AAPL", 40, 42, THUMB_BATCH);
        assert_eq!(
            batch_indices(&jump),
            (40..52).collect::<Vec<_>>(),
            "a jump loads visible rows and nearby lookahead, not rows 12..39"
        );
        assert_eq!(art.feeds["AAPL"].items.len(), 60 - THUMB_BATCH - 12);
        assert!(art.feeds["AAPL"].items.iter().any(|item| item.model_index == 12));
        assert!(art.feeds["AAPL"].items.iter().any(|item| item.model_index == 39));
        assert!(art
            .take_for_viewport("AAPL", 40, 42, THUMB_BATCH)
            .is_empty());

        // Scrolling back up services the newly visible skipped rows on demand.
        let back = art.take_for_viewport("AAPL", 20, 22, THUMB_BATCH);
        assert_eq!(batch_indices(&back), (20..32).collect::<Vec<_>>());
        assert!(art.feeds["AAPL"].items.iter().any(|item| item.model_index == 12));
        let top = art.take_for_viewport("AAPL", 0, 11, THUMB_BATCH);
        assert_eq!(
            batch_indices(&top),
            (12..20).collect::<Vec<_>>(),
            "pending rows at the top resolve when they actually enter view"
        );
    }

    #[test]
    fn feed_artwork_ownership_isolation_and_generation_replacement() {
        let mut art = FeedArtworkState::default();
        art.publish_feed("AAPL", 1, 30, pending_feed(THUMB_BATCH, 30));
        art.publish_feed("", 2, 30, pending_feed(THUMB_BATCH, 30));

        // A Business viewport consumes only the Business owner's pending rows.
        let business = art.take_for_viewport("", 0, 11, THUMB_BATCH);
        assert_eq!(batch_indices(&business), (12..24).collect::<Vec<_>>());
        assert_eq!((business[0].symbol.as_str(), business[0].generation), ("", 2));
        assert_eq!(
            art.feeds["AAPL"].items.len(),
            30 - THUMB_BATCH,
            "ticker pending rows are untouched by the Business viewport"
        );

        // A newer Business publication owns new generation/pending state.
        art.publish_feed("", 3, 40, pending_feed(THUMB_BATCH, 40));
        assert_eq!(art.current_generation(""), Some(3));
        assert_eq!(art.feeds[""].items.len(), 40 - THUMB_BATCH);
        assert!(!art.is_current("", 2));
        let refreshed = art.take_for_viewport("", 0, 11, THUMB_BATCH);
        assert_eq!(refreshed[0].generation, 3);

        // Publishing a ticker retires other ticker feeds but preserves the
        // Business owner, which is a separate page/feed key.
        art.publish_feed("NVDA", 4, 20, pending_feed(THUMB_BATCH, 20));
        assert_eq!(art.current_generation("AAPL"), None);
        assert_eq!(art.current_generation(""), Some(3));
        assert_eq!(art.current_generation("NVDA"), Some(4));
        assert!(art.take_for_viewport("AAPL", 0, 29, THUMB_BATCH).is_empty());

        art.publish_feed("MSFT", 5, 20, pending_feed(THUMB_BATCH, 20));
        assert_eq!(art.current_generation("NVDA"), None);
        assert_eq!(art.current_generation("MSFT"), Some(5));
        assert_eq!(art.current_generation(""), Some(3));

        art.retire_ticker_except("MSFT");
        assert_eq!(art.current_generation("MSFT"), Some(5));
        assert_eq!(art.current_generation(""), Some(3));
        art.retire_business();
        assert_eq!(art.current_generation(""), None);
        assert_eq!(art.current_generation("MSFT"), Some(5));
    }

    #[test]
    fn seed_feed_artwork_prefers_resolved_url_and_skips_seeded_rows() {
        let dir = std::env::temp_dir().join(format!(
            "stocks-seed-thumb-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = news::ThumbCache::new(dir.clone());
        let resolved_url = "https://img.example.com/resolved.jpg";
        let path = cache
            .store(resolved_url, b"\x89PNG\r\n\x1a\nstub")
            .expect("store stub");
        let images: Shared<StoryImageIndex> = Arc::new(Mutex::new(StoryImageIndex::default()));
        images
            .lock()
            .unwrap()
            .insert("https://example.com/a", resolved_url);

        let mut items = vec![
            // Feed-native image URL differs; the resolved persisted URL wins.
            prepared_news("https://example.com/a", Some("https://img.example.com/feed.jpg")),
            prepared_news("https://example.com/b", None),
        ];
        assert!(
            seed_feed_artwork(&mut items, &images, &cache),
            "row b still needs the worker"
        );
        assert_eq!(items[0].image_path.as_deref(), Some(path.as_path()));
        assert_eq!(items[0].image_url.as_deref(), Some(resolved_url));
        assert!(items[1].image_path.is_none(), "unknown row is not seeded");

        // When every row was seeded, no worker job is needed.
        let mut all = vec![items[0].clone()];
        assert!(!seed_feed_artwork(&mut all, &images, &cache));

        // The worker can look up the remembered URL independently. Seeding
        // must preserve a different feed URL as a fallback.
        images
            .lock()
            .unwrap()
            .insert("https://example.com/c", "https://img.example.com/uncached.jpg");
        let feed_url = "https://img.example.com/feed.jpg";
        let mut uncached = vec![prepared_news("https://example.com/c", Some(feed_url))];
        assert!(seed_feed_artwork(&mut uncached, &images, &cache));
        assert_eq!(uncached[0].image_url.as_deref(), Some(feed_url));
        assert!(uncached[0].image_path.is_none());

        let feed_path = cache.store(feed_url, b"\x89PNG\r\n\x1a\nstub").unwrap();
        assert!(!seed_feed_artwork(&mut uncached, &images, &cache));
        assert_eq!(uncached[0].image_path.as_deref(), Some(feed_path.as_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_story_prepared_recovers_artwork_from_resolved_index() {
        let mut images = StoryImageIndex::default();
        images.insert("https://example.com/legacy", "https://img.example.com/legacy.jpg");
        let legacy = crate::data::saved::SavedStory {
            title: "Legacy".into(),
            url: "https://example.com/legacy".into(),
            publisher: "Reuters".into(),
            saved_at: 1,
            image_url: None,
            author: None,
        };
        let prepared = saved_story_prepared(&legacy, &images);
        assert_eq!(
            prepared.image_url.as_deref(),
            Some("https://img.example.com/legacy.jpg"),
            "legacy row resolves via the persisted index"
        );

        let mut with_saved = legacy.clone();
        with_saved.image_url = Some(" https://img.example.com/saved.jpg ".into());
        let prepared = saved_story_prepared(&with_saved, &images);
        assert_eq!(
            prepared.image_url.as_deref(),
            Some("https://img.example.com/saved.jpg"),
            "the saved row's own image_url wins and is trimmed"
        );
    }

    #[test]
    fn story_image_index_persists_across_launches() {
        let dir = std::env::temp_dir().join(format!(
            "stocks-images-index-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("stocks").join("news-images.json");

        let mut index = StoryImageIndex::default();
        index.insert("https://example.com/a", "https://img.example.com/a.jpg");
        index.insert("https://example.com/b", "https://img.example.com/b.jpg");
        news::save_article_images(&path, &index.snapshot()).expect("save index");

        let loaded = StoryImageIndex::from_entries(news::load_article_images(&path));
        assert_eq!(
            loaded.get("https://example.com/a").as_deref(),
            Some("https://img.example.com/a.jpg")
        );
        assert_eq!(
            loaded.get("https://example.com/b").as_deref(),
            Some("https://img.example.com/b.jpg")
        );

        // Corrupt or missing files degrade to an empty index.
        std::fs::write(&path, b"not json").unwrap();
        assert!(news::load_article_images(&path).is_empty());
        assert!(news::load_article_images(&dir.join("missing.json")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn publisher_tile_color_is_deterministic() {
        assert_eq!(news_tile_color("Reuters"), news_tile_color("  reuters "));
        assert_eq!(news_tile_color(""), news_tile_color(""));
        let colors: std::collections::HashSet<String> = [
            "Yahoo Finance",
            "Reuters",
            "Bloomberg",
            "Barron's",
            "Fortune",
            "MarketWatch",
            "Investor's Business Daily",
            "CNBC",
        ]
        .iter()
        .map(|p| format!("{:?}", news_tile_color(p)))
        .collect();
        assert!(colors.len() >= 3, "palette spreads publishers: {colors:?}");
    }
}
