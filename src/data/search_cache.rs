//! Persisted search-query cache.
//!
//! The in-memory cache is shared (behind a `Mutex`) by the UI thread, which
//! reads it on every keystroke, and the dedicated search worker, which fills
//! it after a successful fetch. This module adds an on-disk snapshot next to
//! `watchlists.json` so recent searches survive a restart:
//! `%APPDATA%\stocks\search-cache.json` (or `$STOCKS_CONFIG_DIR/stocks/...`).
//!
//! Robustness rules:
//! - `load` never creates directories and never fails: a missing, unreadable,
//!   empty, oversized or corrupt file yields an empty cache.
//! - Entries older than [`TTL`] are pruned on load and on every lookup.
//! - At most [`MAX_QUERIES`] queries with [`MAX_RESULTS_PER_QUERY`] results
//!   each are kept, in memory and on disk.
//! - Saves are atomic (temp file + rename) and only happen when the cache
//!   changed (`save_if_dirty`), so plain keystrokes never touch the disk; the
//!   worker saves at most once per completed fetch.
//! - Keys are normalized (trimmed, lowercased), matching the query the app
//!   sends to the search endpoint.
//!
//! `SearchResult` lives in the orchestrator-owned `types.rs` without serde
//! derives, so this module serializes through a local mirror instead of
//! editing that contract file.

use crate::data::types::SearchResult;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// File name inside the `stocks` config directory (sibling of
/// `watchlists.json`).
pub const FILE_NAME: &str = "search-cache.json";

/// Hard cap on cached queries (mirrors the in-memory limit used since the
/// dedicated search worker landed).
pub const MAX_QUERIES: usize = 32;

/// Hard cap on results per query. The search client already requests
/// [`crate::data::search::MAX_RESULTS`] (8); the cap also protects the cache
/// against hand-edited files.
pub const MAX_RESULTS_PER_QUERY: usize = 8;

/// How long a cached query stays usable.
pub const TTL: Duration = Duration::from_secs(300);

/// Minimum spacing between background snapshot writes. The worker inserts at
/// most one entry per completed fetch; this throttles bursts of fetches while
/// keeping the exit-path flush unthrottled.
pub const MIN_SAVE_INTERVAL: Duration = Duration::from_secs(5);

/// Largest file we are willing to read back. A full cache is ~30 KiB; anything
/// far beyond that is not ours and is ignored rather than parsed.
const MAX_FILE_BYTES: u64 = 256 * 1024;

/// On-disk schema version (reserved for migrations; unknown versions still
/// parse because every field has a default).
const FILE_VERSION: u32 = 1;

/// One cached query: normalized key, when it was fetched, and its results.
type Entry = (String, Instant, Vec<SearchResult>);

/// In-memory search cache with an optional on-disk snapshot.
///
/// Newest entries are at the front (the search worker pushes there), which is
/// also the order written to disk, so a reload preserves recency.
pub struct SearchCache {
    path: PathBuf,
    entries: VecDeque<Entry>,
    /// Set when an insert changed the contents; cleared by a successful save.
    dirty: bool,
    /// When the last successful save happened (throttles background writes).
    last_save: Option<Instant>,
}

impl SearchCache {
    /// Read the snapshot at `path`. Missing, unreadable, oversized or corrupt
    /// files give an empty cache; directories are never created.
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let entries = read_entries(&path);
        SearchCache {
            path,
            entries,
            dirty: false,
            last_save: None,
        }
    }

    /// Cached results for `query`, or `None` when missing or older than
    /// [`TTL`]. Expired entries are dropped while we are here.
    pub fn get(&mut self, query: &str) -> Option<Vec<SearchResult>> {
        let key = normalize(query);
        if key.is_empty() {
            return None;
        }
        self.prune_expired();
        self.entries
            .iter()
            .find(|(cached, _, _)| *cached == key)
            .map(|(_, _, results)| results.clone())
    }

    /// Remember a fetched result set. Re-inserting a query replaces the old
    /// entry and moves it to the front; the cache is capped afterwards.
    pub fn insert(&mut self, query: &str, results: Vec<SearchResult>) {
        let key = normalize(query);
        if key.is_empty() {
            return;
        }
        let mut results = results;
        results.truncate(MAX_RESULTS_PER_QUERY);

        self.entries.retain(|(cached, _, _)| *cached != key);
        self.entries.push_front((key, Instant::now(), results));
        self.entries.truncate(MAX_QUERIES);
        self.dirty = true;
    }

    /// Write the snapshot when the cache changed since the last save.
    /// Returns whether a write happened.
    pub fn save_if_dirty(&mut self) -> io::Result<bool> {
        if !self.dirty {
            return Ok(false);
        }
        self.save()?;
        self.dirty = false;
        self.last_save = Some(Instant::now());
        Ok(true)
    }

    /// Like [`Self::save_if_dirty`], but writes at most once per
    /// `min_interval`. A skipped write keeps the dirty flag, so the
    /// unthrottled call on the exit path still flushes the newest entry.
    pub fn save_if_dirty_throttled(&mut self, min_interval: Duration) -> io::Result<bool> {
        if let Some(last) = self.last_save {
            if last.elapsed() < min_interval {
                return Ok(false);
            }
        }
        self.save_if_dirty()
    }

    /// Write the snapshot atomically, skipping entries that expired meanwhile
    /// and enforcing the same caps as the in-memory cache.
    pub fn save(&self) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            if !dir.as_os_str().is_empty() {
                fs::create_dir_all(dir)?;
            }
        }

        let now_ms = unix_ms_now();
        let entries: Vec<PersistedEntry> = self
            .entries
            .iter()
            .filter(|(_, saved, _)| saved.elapsed() < TTL)
            .take(MAX_QUERIES)
            .map(|(query, saved, results)| PersistedEntry {
                query: query.clone(),
                // In-memory time is monotonic; persist wall-clock age instead.
                saved_ms: now_ms.saturating_sub(saved.elapsed().as_millis() as u64),
                results: results
                    .iter()
                    .take(MAX_RESULTS_PER_QUERY)
                    .map(PersistedResult::from)
                    .collect(),
            })
            .collect();
        let file = PersistedFile {
            version: FILE_VERSION,
            entries,
        };

        let json = serde_json::to_vec(&file).map_err(io::Error::from)?;
        let tmp_path = temp_path_for(&self.path);
        let write_result = (|| -> io::Result<()> {
            let mut file = fs::File::create(&tmp_path)?;
            file.write_all(&json)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        match fs::rename(&tmp_path, &self.path) {
            Ok(()) => Ok(()),
            Err(err) => {
                let _ = fs::remove_file(&tmp_path);
                Err(err)
            }
        }
    }

    /// Drop entries past their TTL (also shrinks the cache after a long idle).
    fn prune_expired(&mut self) {
        self.entries.retain(|(_, saved, _)| saved.elapsed() < TTL);
    }
}

/// Query identity: surrounding whitespace ignored, case-insensitive (the
/// app lowercases before calling, this keeps direct callers consistent).
fn normalize(query: &str) -> String {
    query.trim().to_lowercase()
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Read and normalize the snapshot. Any failure degrades to an empty cache.
fn read_entries(path: &Path) -> VecDeque<Entry> {
    let Ok(meta) = fs::metadata(path) else {
        return VecDeque::new();
    };
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return VecDeque::new();
    }
    let Ok(text) = fs::read_to_string(path) else {
        return VecDeque::new();
    };
    parse_entries(&text, unix_ms_now())
}

/// Parse a snapshot body. TTL is evaluated against `now_ms` so the pruning
/// rule is testable without sleeping; malformed input yields an empty cache.
fn parse_entries(text: &str, now_ms: u64) -> VecDeque<Entry> {
    let Ok(file) = serde_json::from_str::<PersistedFile>(text) else {
        return VecDeque::new();
    };

    let ttl_ms = TTL.as_millis() as u64;
    let now = Instant::now();
    let mut entries: VecDeque<Entry> = VecDeque::new();
    for persisted in file.entries {
        let query = normalize(&persisted.query);
        if query.is_empty() {
            continue;
        }
        // A timestamp in the future (clock went backwards) is treated as
        // fresh rather than overflowing the subtraction.
        let age_ms = now_ms.saturating_sub(persisted.saved_ms);
        if age_ms >= ttl_ms {
            continue;
        }
        if entries.iter().any(|(cached, _, _)| *cached == query) {
            continue; // duplicate: the newest (first) entry wins
        }
        let saved = now
            .checked_sub(Duration::from_millis(age_ms))
            .unwrap_or(now);
        let results = persisted
            .results
            .into_iter()
            .take(MAX_RESULTS_PER_QUERY)
            .map(SearchResult::from)
            .collect();
        entries.push_back((query, saved, results));
        if entries.len() >= MAX_QUERIES {
            break;
        }
    }
    entries
}

/// Sibling temp path so the final rename stays on one volume. The process id
/// plus a per-process counter keeps concurrent writers (worker thread, exit
/// path, another window) from clobbering each other's temp file.
fn temp_path_for(path: &Path) -> PathBuf {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| FILE_NAME.to_string());
    let tmp_name = format!(
        "{name}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

// ---------------------------------------------------------------------------
// On-disk shape (local mirror of SearchResult, which has no serde derives)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    entries: Vec<PersistedEntry>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedEntry {
    #[serde(default)]
    query: String,
    /// Unix epoch milliseconds of the fetch (wall clock survives restarts).
    #[serde(default)]
    saved_ms: u64,
    #[serde(default)]
    results: Vec<PersistedResult>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedResult {
    #[serde(default)]
    symbol: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    exchange: String,
    #[serde(default)]
    quote_type: String,
}

impl From<&SearchResult> for PersistedResult {
    fn from(result: &SearchResult) -> Self {
        PersistedResult {
            symbol: result.symbol.clone(),
            name: result.name.clone(),
            exchange: result.exchange.clone(),
            quote_type: result.quote_type.clone(),
        }
    }
}

impl From<PersistedResult> for SearchResult {
    fn from(result: PersistedResult) -> Self {
        SearchResult {
            symbol: result.symbol,
            name: result.name,
            exchange: result.exchange,
            quote_type: result.quote_type,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    /// Unique scratch directory, removed on drop.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let unique = format!(
                "stocks-search-cache-test-{}-{}-{}",
                tag,
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            );
            let path = std::env::temp_dir().join(unique);
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            TempDir { path }
        }

        fn file(&self) -> PathBuf {
            self.path.join("stocks").join(FILE_NAME)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn result(symbol: &str) -> SearchResult {
        SearchResult {
            symbol: symbol.to_string(),
            name: format!("{symbol} Inc."),
            exchange: "NASDAQ".to_string(),
            quote_type: "EQUITY".to_string(),
        }
    }

    fn seeded(tag: &str) -> (TempDir, SearchCache) {
        let dir = TempDir::new(tag);
        let cache = SearchCache::load(dir.file());
        (dir, cache)
    }

    fn write_file(dir: &TempDir, body: &str) {
        let file = dir.file();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, body).unwrap();
    }

    #[test]
    fn round_trip_preserves_queries_and_results() {
        let (dir, mut cache) = seeded("roundtrip");
        cache.insert("aapl", vec![result("AAPL"), result("AAPU")]);
        cache.insert("msft", vec![result("MSFT")]);
        assert!(cache.save_if_dirty().unwrap(), "first save writes");
        assert!(!cache.save_if_dirty().unwrap(), "clean cache does not rewrite");

        let raw = fs::read_to_string(dir.file()).unwrap();
        assert!(raw.contains("\"query\":\"aapl\""), "raw: {raw}");
        assert!(raw.contains("\"symbol\":\"AAPL\""), "raw: {raw}");
        assert!(raw.contains("\"quote_type\":\"EQUITY\""), "raw: {raw}");

        let mut reloaded = SearchCache::load(dir.file());
        assert_eq!(reloaded.entries.len(), 2);
        assert_eq!(
            reloaded.get("aapl").unwrap()[0].symbol,
            "AAPL",
            "newest query is first"
        );
        assert_eq!(reloaded.get("MSFT").unwrap()[0].name, "MSFT Inc.");
    }

    #[test]
    fn throttled_save_keeps_the_newest_entry_dirty_for_the_exit_flush() {
        let (dir, mut cache) = seeded("throttle");
        cache.insert("aapl", vec![result("AAPL")]);
        assert!(cache
            .save_if_dirty_throttled(MIN_SAVE_INTERVAL)
            .unwrap());

        cache.insert("msft", vec![result("MSFT")]);
        assert!(
            !cache.save_if_dirty_throttled(MIN_SAVE_INTERVAL).unwrap(),
            "second write inside the interval is skipped"
        );
        let on_disk = fs::read_to_string(dir.file()).unwrap();
        assert!(!on_disk.contains("msft"), "throttled entry not on disk yet");

        // The exit path is unthrottled and flushes the pending entry.
        assert!(cache.save_if_dirty().unwrap());
        let on_disk = fs::read_to_string(dir.file()).unwrap();
        assert!(on_disk.contains("msft"));
    }

    #[test]
    fn ttl_prunes_entries_on_load_and_lookup() {
        let dir = TempDir::new("ttl");
        let now_ms = unix_ms_now();
        let ttl_ms = TTL.as_millis() as u64;
        write_file(
            &dir,
            &format!(
                r#"{{"version":1,"entries":[
                    {{"query":"fresh","saved_ms":{},"results":[{{"symbol":"FRESH"}}]}},
                    {{"query":"expired","saved_ms":{},"results":[{{"symbol":"OLD"}}]}},
                    {{"query":"future","saved_ms":{},"results":[{{"symbol":"FUTURE"}}]}},
                    {{"query":"  FRESH  ","saved_ms":{},"results":[{{"symbol":"DUPE"}}]}}
                ]}}"#,
                now_ms.saturating_sub(1_000),
                now_ms.saturating_sub(ttl_ms + 60_000),
                now_ms + 60_000,
                now_ms.saturating_sub(2_000),
            ),
        );

        let mut cache = SearchCache::load(dir.file());
        assert_eq!(cache.entries.len(), 2, "expired entry dropped on load");
        assert!(cache.get("expired").is_none());
        assert_eq!(cache.get("fresh").unwrap()[0].symbol, "FRESH", "newest dupe wins");
        assert!(cache.get("future").is_some(), "future clock stays fresh");

        // An entry that ages out in memory is pruned by the next lookup, and
        // is never written back in the meantime.
        cache.entries.push_back((
            "stale".to_string(),
            Instant::now()
                .checked_sub(TTL + Duration::from_secs(1))
                .unwrap(),
            vec![result("STALE")],
        ));
        cache.dirty = true;
        cache.save().unwrap();
        let raw = fs::read_to_string(dir.file()).unwrap();
        assert!(!raw.contains("stale"), "raw: {raw}");
        assert!(cache.get("stale").is_none());
        assert_eq!(cache.entries.len(), 2, "stale entry removed from memory");
    }

    #[test]
    fn corrupt_or_unreadable_file_loads_empty() {
        let dir = TempDir::new("corrupt");
        let cases: [&[u8]; 9] = [
            b"",
            b"   \n\t ",
            b"{not json at all",
            b"null",
            b"42",
            b"[]",
            br#"{"entries":"nope"}"#,
            br#"{"entries":[{"query":1,"saved_ms":"x","results":7}]}"#,
            b"\xff\xfe\x00binary",
        ];
        for body in cases {
            let file = dir.file();
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, body).unwrap();
            let cache = SearchCache::load(&file);
            assert!(
                cache.entries.is_empty(),
                "garbage must load empty: {:?}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn oversized_file_loads_empty() {
        let dir = TempDir::new("oversized");
        let file = dir.file();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, vec![b' '; MAX_FILE_BYTES as usize + 1]).unwrap();

        let cache = SearchCache::load(&file);
        assert!(cache.entries.is_empty(), "files beyond the budget are ignored");
    }

    #[test]
    fn load_missing_file_creates_no_directories() {
        let dir = TempDir::new("missing");
        let file = dir.path.join("deep").join("nested").join(FILE_NAME);

        let cache = SearchCache::load(&file);

        assert!(cache.entries.is_empty());
        assert_eq!(cache.path, file);
        assert!(!file.parent().unwrap().exists(), "load must not mkdir");
    }

    #[test]
    fn caps_queries_and_results_in_memory_and_on_disk() {
        let (dir, mut cache) = seeded("cap");
        let many: Vec<SearchResult> = (0..MAX_RESULTS_PER_QUERY + 4)
            .map(|i| result(&format!("S{i}")))
            .collect();
        for i in 0..MAX_QUERIES + 5 {
            cache.insert(&format!("q{i}"), many.clone());
        }

        assert_eq!(cache.entries.len(), MAX_QUERIES);
        assert_eq!(
            cache.get(&format!("q{}", MAX_QUERIES + 4)).unwrap().len(),
            MAX_RESULTS_PER_QUERY,
            "per-query results truncated"
        );
        assert!(cache.get("q0").is_none(), "oldest query evicted");

        cache.save().unwrap();
        let raw = fs::read_to_string(dir.file()).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let entries = value["entries"].as_array().unwrap();
        assert_eq!(entries.len(), MAX_QUERIES, "file is capped too");
        assert!(entries
            .iter()
            .all(|e| e["results"].as_array().unwrap().len() <= MAX_RESULTS_PER_QUERY));

        // A hand-edited file beyond the caps is normalized on load.
        let mut entries = Vec::new();
        for i in 0..MAX_QUERIES + 3 {
            let results: Vec<PersistedResult> = (0..MAX_RESULTS_PER_QUERY + 2)
                .map(|j| PersistedResult {
                    symbol: format!("S{i}-{j}"),
                    ..Default::default()
                })
                .collect();
            entries.push(PersistedEntry {
                query: format!("hand{i}"),
                saved_ms: unix_ms_now(),
                results,
            });
        }
        let file = PersistedFile {
            version: 1,
            entries,
        };
        write_file(&dir, &serde_json::to_string(&file).unwrap());
        let mut reloaded = SearchCache::load(dir.file());
        assert_eq!(reloaded.entries.len(), MAX_QUERIES);
        assert_eq!(reloaded.get("hand0").unwrap().len(), MAX_RESULTS_PER_QUERY);
        assert!(reloaded.get(&format!("hand{}", MAX_QUERIES + 2)).is_none());
    }

    #[test]
    fn persisted_hit_is_served_without_network_after_reload() {
        let (dir, mut cache) = seeded("hit");
        cache.insert("nvda", vec![result("NVDA"), result("NVDAX")]);
        cache.save_if_dirty().unwrap();
        drop(cache);

        // No HTTP client is involved anywhere in this test: the hit can only
        // come from the file written above.
        let mut reloaded = SearchCache::load(dir.file());
        let hit = reloaded.get("NVDA").expect("persisted hit served");
        assert_eq!(hit.len(), 2);
        assert_eq!(hit[0].symbol, "NVDA");
    }

    #[test]
    fn reinserting_a_query_moves_it_to_the_front() {
        let (_dir, mut cache) = seeded("reinsert");
        cache.insert("a", vec![result("A1")]);
        cache.insert("b", vec![result("B")]);
        cache.insert("a", vec![result("A2")]);

        assert_eq!(cache.entries.len(), 2, "no duplicate key");
        assert_eq!(cache.entries.front().unwrap().0, "a");
        assert_eq!(cache.get("a").unwrap()[0].symbol, "A2", "newest wins");
    }
}
