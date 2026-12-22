//! WP2-C OWNED FILE (watchlist persistence). Do NOT edit any other file.
//!
//! Contract (orchestrator-fixed):
//!   pub struct Watchlist { pub name: String, pub symbols: Vec<String> }
//!   pub struct WatchlistStore { ... }
//!   impl WatchlistStore {
//!       pub fn load() -> Self;                           // reads config file; falls back to defaults
//!       pub fn path() -> std::path::PathBuf;             // dirs::config_dir()/stocks/watchlists.json
//!       pub fn lists(&self) -> &[Watchlist];
//!       pub fn current(&self) -> &Watchlist;             // "My Symbols" default, index 0, undeletable
//!       pub fn add_symbol(&mut self, list_index: usize, symbol: &str) -> bool;   // also My Symbols per spec
//!       pub fn remove_symbol(&mut self, list_index: usize, symbol: &str) -> bool;
//!       pub fn move_symbol(&mut self, list_index: usize, from: usize, to: usize) -> bool;
//!       pub fn new_list(&mut self, name: &str) -> bool;
//!       pub fn save(&self) -> std::io::Result<()>;       // atomic write: temp file + rename
//!   }
//! - Default state when no file exists: one list named "My Symbols" with
//!   symbols ["AAPL", "MSFT", "NVDA", "TSLA", "^GSPC", "^IXIC"].
//! - "My Symbols" (index 0) is undeletable and auto-contains every symbol
//!   (per the design spec) — add_symbol to ANY list also adds to My Symbols.
//! - serde_json (in Cargo.toml) for serialization; dirs for the config path.
//! - #[cfg(test)] tests using a temp-dir override (WatchlistStore::with_path).
//!
//! Semantics implemented here (design-spec §"Add / remove / reorder"):
//! - `add_symbol(i, s)` adds `s` to list `i` AND to "My Symbols" (dedup, order
//!   preserved). Returns true only when something actually changed.
//! - `remove_symbol(0, s)` removes `s` everywhere ("My Symbols" is the union);
//!   `remove_symbol(i, s)` with i > 0 removes only from that list.
//! - `move_symbol` reorders within one list; it never re-sorts the union, so a
//!   custom list keeps its own manual order.
//! - "My Symbols" cannot be deleted or renamed (index 0 is fixed).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Serializes watchlist writes inside this process. An OS file lock handles
/// other processes; this also covers two `WatchlistStore` instances (or
/// tests) in the same process targeting the same file.
static PROCESS_WRITE_LOCK: Mutex<()> = Mutex::new(());
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Exclusive cross-process lock backed by an OS file lock.
///
/// The OS releases the lock if a process exits or crashes, so there is no
/// stale-lock file to clean up. The lock file itself stays next to the
/// watchlist file and is reopened for each transaction.
struct WatchlistLock {
    file: File,
}

impl Drop for WatchlistLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn acquire_write_lock(path: &Path) -> io::Result<WatchlistLock> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            fs::create_dir_all(dir)?;
        }
    }
    let lock_path = lock_path_for(path);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    file.lock()?;
    Ok(WatchlistLock { file })
}

/// Name of the undeletable default list (always index 0).
pub const DEFAULT_LIST_NAME: &str = "My Symbols";

/// Seed symbols for a fresh install, in display order.
pub const DEFAULT_SYMBOLS: [&str; 6] = ["AAPL", "MSFT", "NVDA", "TSLA", "^GSPC", "^IXIC"];

/// One watchlist: a display name plus symbols in manual (drag) order.
///
/// `favorite` mirrors Apple's File > "Add to Favorite Watchlists…": a
/// per-list flag persisted in watchlists.json. It is `#[serde(default)]` so
/// files written before the flag existed still load (as not favorite).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watchlist {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub symbols: Vec<String>,
    #[serde(default)]
    pub favorite: bool,
}

impl Watchlist {
    pub fn new(name: impl Into<String>) -> Self {
        Watchlist {
            name: name.into(),
            symbols: Vec::new(),
            favorite: false,
        }
    }

    pub fn contains(&self, symbol: &str) -> bool {
        self.symbols.iter().any(|s| s == symbol)
    }

    /// The "My Symbols" list as created on a fresh install.
    pub fn default_my_symbols() -> Self {
        Watchlist {
            name: DEFAULT_LIST_NAME.to_string(),
            symbols: DEFAULT_SYMBOLS.iter().map(|s| s.to_string()).collect(),
            favorite: false,
        }
    }
}

/// On-disk shape. `version` is reserved for future migrations; unknown fields
/// are ignored on load so an older build can still read a newer file.
#[derive(Debug, Serialize)]
struct PersistedFile<'a> {
    version: u32,
    current: usize,
    lists: &'a [Watchlist],
}

const FILE_VERSION: u32 = 1;

/// All watchlists plus the selected index. Index 0 is always "My Symbols".
#[derive(Debug, Clone)]
pub struct WatchlistStore {
    path: PathBuf,
    lists: Vec<Watchlist>,
    current: usize,
    /// Modification time of `path` at the last load/reload/save. The periodic
    /// cross-window reload compares against it and skips unchanged files.
    last_mtime: Option<std::time::SystemTime>,
}

impl WatchlistStore {
    /// Production path: `dirs::config_dir()/stocks/watchlists.json`.
    ///
    /// `STOCKS_CONFIG_DIR` overrides the config root so a run can use an
    /// isolated profile (portable copy, tests, agent runs) without touching
    /// the user's real watchlists.
    pub fn path() -> PathBuf {
        let base = std::env::var_os("STOCKS_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(dirs::config_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("stocks").join("watchlists.json")
    }

    /// Production loader. Never fails: a missing/corrupt file yields defaults.
    pub fn load() -> Self {
        Self::with_path(Self::path())
    }

    /// Test-friendly loader against an explicit file path.
    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let (lists, current) = match read_persisted(&path) {
            Some(loaded) => loaded,
            None => (vec![Watchlist::default_my_symbols()], 0),
        };
        let last_mtime = file_mtime(&path);

        let mut store = WatchlistStore {
            path,
            lists,
            current,
            last_mtime,
        };
        store.normalize();
        store
    }

    /// File this store saves to.
    pub fn path_ref(&self) -> &Path {
        &self.path
    }

    pub fn lists(&self) -> &[Watchlist] {
        &self.lists
    }

    /// The selected list (index `current_index`, defaults to "My Symbols").
    pub fn current(&self) -> &Watchlist {
        self.lists
            .get(self.current)
            .unwrap_or_else(|| &self.lists[0])
    }

    pub fn current_index(&self) -> usize {
        self.current
    }

    /// Look up a list by its unique name (trimmed, ASCII case-insensitive).
    /// Names are the stable identity used when a stale window's index has
    /// shifted underneath it.
    pub fn list_index_by_name(&self, name: &str) -> Option<usize> {
        let name = name.trim();
        self.lists
            .iter()
            .position(|list| list.name.eq_ignore_ascii_case(name))
    }

    /// Select a list by index (sidebar / Ctrl+Shift+Left-Right).
    pub fn set_current(&mut self, index: usize) -> bool {
        if index < self.lists.len() {
            self.current = index;
            true
        } else {
            false
        }
    }

    /// Add `symbol` to `list_index`; also to "My Symbols" unless that is the
    /// target list. Returns true when at least one list gained the symbol.
    pub fn add_symbol(&mut self, list_index: usize, symbol: &str) -> bool {
        if list_index >= self.lists.len() {
            return false;
        }
        let symbol = symbol.trim();
        if symbol.is_empty() {
            return false;
        }

        let mut changed = false;
        if !self.lists[list_index].contains(symbol) {
            self.lists[list_index].symbols.push(symbol.to_string());
            changed = true;
        }
        if list_index != 0 && !self.lists[0].contains(symbol) {
            self.lists[0].symbols.push(symbol.to_string());
            changed = true;
        }
        changed
    }

    /// Remove `symbol` from `list_index`. Index 0 ("My Symbols") is the union
    /// of all symbols, so removing there removes the symbol everywhere.
    pub fn remove_symbol(&mut self, list_index: usize, symbol: &str) -> bool {
        if list_index >= self.lists.len() {
            return false;
        }
        let symbol = symbol.trim();
        if symbol.is_empty() {
            return false;
        }

        if list_index == 0 {
            let mut changed = false;
            for list in &mut self.lists {
                let before = list.symbols.len();
                list.symbols.retain(|s| s != symbol);
                changed |= list.symbols.len() != before;
            }
            changed
        } else {
            let list = &mut self.lists[list_index];
            let before = list.symbols.len();
            list.symbols.retain(|s| s != symbol);
            list.symbols.len() != before
        }
    }

    /// Move the symbol at `from` to position `to` within one list.
    pub fn move_symbol(&mut self, list_index: usize, from: usize, to: usize) -> bool {
        let Some(list) = self.lists.get_mut(list_index) else {
            return false;
        };
        if from == to || from >= list.symbols.len() || to >= list.symbols.len() {
            return false;
        }

        let symbol = list.symbols.remove(from);
        list.symbols.insert(to, symbol);
        true
    }

    /// Move `symbol` to the manual position currently held by `target`.
    ///
    /// Both ends are resolved by NAME, which is what drag-and-drop needs: the
    /// sidebar rows can be display-sorted, so a row index does not identify a
    /// symbol. Returns false when either symbol is missing or the move is a
    /// no-op.
    pub fn move_symbol_to(&mut self, list_index: usize, symbol: &str, target: &str) -> bool {
        let Some(list) = self.lists.get(list_index) else {
            return false;
        };
        let Some(from) = list.symbols.iter().position(|s| s == symbol) else {
            return false;
        };
        let Some(to) = list.symbols.iter().position(|s| s == target) else {
            return false;
        };
        self.move_symbol(list_index, from, to)
    }

    /// Whether a list with this name already exists (case-insensitive,
    /// surrounding whitespace ignored).
    pub fn contains_list(&self, name: &str) -> bool {
        let name = name.trim();
        self.lists.iter().any(|l| l.name.eq_ignore_ascii_case(name))
    }

    /// Create a new (empty) list. Names are unique, case-insensitively.
    ///
    /// Returns `true` only when the list was actually appended. A blank or
    /// duplicate name returns `false` and leaves the store untouched, so
    /// callers can use the result to validate creation directly.
    pub fn new_list(&mut self, name: &str) -> bool {
        let name = name.trim();
        if name.is_empty() || self.contains_list(name) {
            return false;
        }

        self.lists.push(Watchlist::new(name));
        true
    }

    /// Delete a custom list. "My Symbols" (index 0) is undeletable.
    pub fn remove_list(&mut self, index: usize) -> bool {
        if index == 0 || index >= self.lists.len() {
            return false;
        }

        self.lists.remove(index);
        if self.current == index {
            self.current = 0;
        } else if self.current > index {
            self.current -= 1;
        }
        true
    }

    /// Rename a custom list. "My Symbols" keeps its fixed name.
    pub fn rename_list(&mut self, index: usize, name: &str) -> bool {
        if index == 0 || index >= self.lists.len() {
            return false;
        }
        let name = name.trim();
        if name.is_empty()
            || self
                .lists
                .iter()
                .enumerate()
                .any(|(i, l)| i != index && l.name.eq_ignore_ascii_case(name))
        {
            return false;
        }

        self.lists[index].name = name.to_string();
        true
    }

    /// Whether list `index` is marked as a favorite. "My Symbols" (index 0)
    /// is never a favorite, and out-of-range indices report `false`.
    pub fn is_favorite(&self, index: usize) -> bool {
        index != 0 && self.lists.get(index).map(|l| l.favorite).unwrap_or(false)
    }

    /// Flip the favorite flag of list `index` and return the new value.
    /// "My Symbols" (index 0) and out-of-range indices cannot be favorited:
    /// they are a no-op returning `false`.
    pub fn toggle_favorite(&mut self, index: usize) -> bool {
        match self.lists.get_mut(index) {
            Some(list) if index != 0 => {
                list.favorite = !list.favorite;
                list.favorite
            }
            _ => false,
        }
    }

    /// Names of the favorite lists, in sidebar order.
    pub fn favorites(&self) -> Vec<String> {
        self.lists
            .iter()
            .enumerate()
            .filter(|(i, l)| *i != 0 && l.favorite)
            .map(|(_, l)| l.name.clone())
            .collect()
    }

    /// Reorder watchlists (FW2-E Manage dialog). Index 0 ("My Symbols") stays
    /// pinned; `from`/`to` are indices into the full list array. Returns false
    /// on no-ops or out-of-range.
    pub fn move_list(&mut self, from: usize, to: usize) -> bool {
        if from == to || from == 0 || to == 0 || from >= self.lists.len() || to >= self.lists.len()
        {
            return false;
        }
        // Capture the active list's identity BEFORE indices shift: after the
        // remove/insert, `self.lists[self.current]` is a different list.
        let active_name = self.current().name.clone();
        let list = self.lists.remove(from);
        self.lists.insert(to, list);
        // Re-point `current` at the same list (names are unique).
        if let Some(pos) = self.lists.iter().position(|l| l.name == active_name) {
            self.current = pos;
        }
        true
    }

    /// Every symbol across all lists, deduplicated (the "My Symbols" union).
    pub fn all_symbols(&self) -> Vec<String> {
        self.lists[0].symbols.clone()
    }

    /// Run a mutation against the latest on-disk state under the write lock,
    /// then persist atomically and refresh `self` with the result.
    ///
    /// Before reloading, this window's active list is remembered by NAME.
    /// The freshly loaded store's `current` index is re-pointed at that same
    /// list, so a stale index from before another window inserted, deleted,
    /// or reordered lists cannot send the mutation to the wrong list. If the
    /// active list no longer exists, selection falls back to "My Symbols".
    ///
    /// Mutations should target `latest.current_index()` or a list resolved via
    /// [`Self::list_index_by_name`]. The file is written only when the lists
    /// or selection actually changed. On a write error `self` is left in sync
    /// with the latest pre-mutation snapshot rather than keeping unpersisted
    /// changes.
    pub fn transact<T>(&mut self, mutate: impl FnOnce(&mut WatchlistStore) -> T) -> io::Result<T> {
        let _process_guard = PROCESS_WRITE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _lock = acquire_write_lock(&self.path)?;

        let active_name = self.current().name.clone();
        let mut latest = match read_persisted_for_update(&self.path)? {
            Some((lists, current)) => {
                let mut latest = WatchlistStore {
                    path: self.path.clone(),
                    lists,
                    current,
                    last_mtime: file_mtime(&self.path),
                };
                latest.normalize();
                latest
            }
            // Missing (or empty) file: same defaults as a normal load.
            None => WatchlistStore::with_path(self.path.clone()),
        };
        latest.restore_current_identity(Some(&active_name));

        let before_lists = latest.lists.clone();
        let before_current = latest.current;
        let value = mutate(&mut latest);
        let changed = latest.lists != before_lists || latest.current != before_current;
        if changed {
            if let Err(err) = latest.write_unlocked() {
                latest.lists = before_lists;
                latest.current = before_current;
                *self = latest;
                return Err(err);
            }
            // Another window may write between our rename and this metadata
            // read. Forget the mtime so the next reload always re-reads
            // instead of trusting another process's timestamp.
            latest.last_mtime = None;
        }
        *self = latest;
        Ok(value)
    }

    /// Re-read the latest file after another window edited it, keeping this
    /// window's active list by name. Returns true when the lists changed.
    /// A missing or unreadable file leaves the in-memory store untouched.
    ///
    /// The file's modification time is checked first: an untouched file is
    /// skipped without reading or parsing it (the timer calls this every tick).
    pub fn reload(&mut self) -> bool {
        let mtime = file_mtime(&self.path);
        if mtime.is_some() && mtime == self.last_mtime {
            return false;
        }
        let Some((lists, current)) = read_persisted(&self.path) else {
            return false;
        };
        // Record the mtime read BEFORE parsing: if the file changes again
        // meanwhile, the next reload still sees a difference and re-reads.
        self.last_mtime = mtime;
        let active_name = self.current().name.clone();
        let mut latest = WatchlistStore {
            path: self.path.clone(),
            lists,
            current,
            last_mtime: self.last_mtime,
        };
        latest.normalize();
        latest.restore_current_identity(Some(&active_name));
        let changed = latest.lists != self.lists;
        *self = latest;
        changed
    }

    /// Persist atomically: write a temp file in the same directory, then rename
    /// it over the target so a crash never leaves a half-written watchlist.
    ///
    /// Prefer [`Self::transact`] for mutations: a raw `save` persists this
    /// in-memory snapshot as-is and can overwrite another window's edits.
    pub fn save(&self) -> io::Result<()> {
        let _process_guard = PROCESS_WRITE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _lock = acquire_write_lock(&self.path)?;
        self.write_unlocked()
    }

    fn write_unlocked(&self) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            if !dir.as_os_str().is_empty() {
                fs::create_dir_all(dir)?;
            }
        }

        let persisted = PersistedFile {
            version: FILE_VERSION,
            current: self.current.min(self.lists.len().saturating_sub(1)),
            lists: &self.lists,
        };
        let json = serde_json::to_vec_pretty(&persisted).map_err(io::Error::from)?;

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

    /// Point `current` at the list named `name` when it still exists; fall
    /// back to "My Symbols" when the list was deleted elsewhere.
    fn restore_current_identity(&mut self, name: Option<&str>) {
        self.current = name
            .and_then(|name| self.list_index_by_name(name))
            .unwrap_or(0);
    }

    /// Restore the invariants after loading from disk:
    /// non-empty, index 0 is "My Symbols", no duplicates, union complete.
    fn normalize(&mut self) {
        if self.lists.is_empty() {
            self.lists.push(Watchlist::default_my_symbols());
        }
        if self.lists[0].name != DEFAULT_LIST_NAME {
            self.lists.insert(0, Watchlist::new(DEFAULT_LIST_NAME));
        }

        for list in &mut self.lists {
            dedupe(&mut list.symbols);
        }

        // "My Symbols" auto-contains every symbol, in first-seen order.
        let mut union = self.lists[0].symbols.clone();
        for list in self.lists.iter().skip(1) {
            for symbol in &list.symbols {
                if !union.contains(symbol) {
                    union.push(symbol.clone());
                }
            }
        }
        self.lists[0].symbols = union;

        if self.current >= self.lists.len() {
            self.current = 0;
        }
    }
}

impl Default for WatchlistStore {
    fn default() -> Self {
        Self::load()
    }
}

fn dedupe(symbols: &mut Vec<String>) {
    let mut out: Vec<String> = Vec::with_capacity(symbols.len());
    for symbol in symbols.drain(..) {
        let trimmed = symbol.trim();
        if trimmed.is_empty() || out.iter().any(|s| s == trimmed) {
            continue;
        }
        out.push(trimmed.to_string());
    }
    *symbols = out;
}

/// Modification time of the watchlist file, if it exists and the platform
/// reports one. `None` disables the reload shortcut for that call.
fn file_mtime(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
}

fn temp_path_for(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "watchlists.json".to_string());
    let tmp_name = format!(
        "{name}.{}.{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

fn lock_path_for(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "watchlists.json".to_string());
    let lock_name = format!("{name}.lock");
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(lock_name),
        _ => PathBuf::from(lock_name),
    }
}

/// Read `(lists, current)` from disk. `None` for a missing, unreadable, or
/// malformed file — the caller then falls back to defaults.
fn read_persisted(path: &Path) -> Option<(Vec<Watchlist>, usize)> {
    parse_persisted(&fs::read_to_string(path).ok()?)
}

/// Like [`read_persisted`], but a file that exists and cannot be read or
/// parsed is an error instead of "no file". Mutating callers must not
/// overwrite a corrupt watchlist with defaults.
fn read_persisted_for_update(path: &Path) -> io::Result<Option<(Vec<Watchlist>, usize)>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    parse_persisted(&text).map(Some).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "watchlists.json is malformed; refusing to overwrite it",
        )
    })
}

fn parse_persisted(text: &str) -> Option<(Vec<Watchlist>, usize)> {
    if text.trim().is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(text).ok()?;

    match value {
        // Bare array of lists: tolerated for hand-edited files.
        Value::Array(_) => {
            let lists: Vec<Watchlist> = serde_json::from_value(value).ok()?;
            Some((lists, 0))
        }
        Value::Object(mut map) => {
            let lists_value = map.remove("lists")?;
            let lists: Vec<Watchlist> = serde_json::from_value(lists_value).ok()?;
            let current = map
                .get("current")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(usize::MAX as u64) as usize;
            Some((lists, current))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    /// Unique scratch directory, removed on drop.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let unique = format!(
                "stocks-store-test-{}-{}-{}",
                tag,
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            );
            let path = std::env::temp_dir().join(unique);
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            TempDir { path }
        }

        fn watchlist_file(&self) -> PathBuf {
            self.path.join("stocks").join("watchlists.json")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn seeded(tag: &str) -> (TempDir, WatchlistStore) {
        let dir = TempDir::new(tag);
        let store = WatchlistStore::with_path(dir.watchlist_file());
        (dir, store)
    }

    fn names(store: &WatchlistStore) -> Vec<String> {
        store.lists().iter().map(|l| l.name.clone()).collect()
    }

    #[test]
    fn default_state_when_file_is_missing() {
        let (dir, store) = seeded("default");

        assert!(!dir.watchlist_file().exists(), "no file yet");
        assert_eq!(store.lists().len(), 1);
        assert_eq!(store.lists()[0].name, DEFAULT_LIST_NAME);
        assert_eq!(
            store.lists()[0].symbols,
            vec!["AAPL", "MSFT", "NVDA", "TSLA", "^GSPC", "^IXIC"]
        );
        assert_eq!(store.current().name, DEFAULT_LIST_NAME);
        assert_eq!(store.current_index(), 0);
        assert_eq!(store.path_ref(), dir.watchlist_file());
    }

    #[test]
    fn add_symbol_also_lands_in_my_symbols() {
        let (_dir, mut store) = seeded("add");
        assert!(store.new_list("Tech"));
        assert_eq!(names(&store), vec![DEFAULT_LIST_NAME, "Tech"]);

        assert!(store.add_symbol(1, "AMD"), "new symbol changes state");
        assert_eq!(store.lists()[1].symbols, vec!["AMD"]);
        assert!(
            store.lists()[0].contains("AMD"),
            "My Symbols auto-contains every symbol"
        );
        // Order preserved: appended after the seed symbols.
        assert_eq!(store.lists()[0].symbols.last().unwrap(), "AMD");

        assert!(!store.add_symbol(1, "AMD"), "duplicate is a no-op");
        assert_eq!(store.lists()[1].symbols, vec!["AMD"]);
        assert_eq!(
            store.lists()[0].symbols.iter().filter(|s| *s == "AMD").count(),
            1,
            "no duplicate in My Symbols"
        );

        // Adding to My Symbols directly stays there only.
        assert!(store.add_symbol(0, "GOOG"));
        assert_eq!(store.lists()[0].symbols.last().unwrap(), "GOOG");
        assert!(!store.lists()[1].contains("GOOG"));

        // Whitespace and empty input are rejected; bad index is rejected.
        assert!(!store.add_symbol(1, "   "));
        assert!(!store.add_symbol(9, "NFLX"));
        assert!(!store.lists()[0].contains("NFLX"));
        assert!(store.add_symbol(1, "  SHOP  "), "input is trimmed");
        assert!(store.lists()[1].contains("SHOP"));
        assert!(!store.lists()[0].contains("  SHOP  "));
    }

    #[test]
    fn remove_semantics_custom_list_vs_my_symbols() {
        let (_dir, mut store) = seeded("remove");
        assert!(store.new_list("Tech"));
        assert!(store.add_symbol(1, "AMD"));
        assert!(store.add_symbol(1, "NVDA")); // already seeded in My Symbols

        // Removing from a custom list keeps the symbol in My Symbols.
        assert!(store.remove_symbol(1, "AMD"));
        assert!(!store.lists()[1].contains("AMD"));
        assert!(
            store.lists()[0].contains("AMD"),
            "custom-list removal is local"
        );
        assert!(!store.remove_symbol(1, "AMD"), "already gone");

        // Removing from My Symbols removes it everywhere.
        assert!(store.lists()[1].contains("NVDA"));
        assert!(store.remove_symbol(0, "NVDA"));
        assert!(!store.lists()[0].contains("NVDA"));
        assert!(!store.lists()[1].contains("NVDA"));

        assert!(!store.remove_symbol(9, "AAPL"), "bad index");
        assert!(store.lists()[0].contains("AAPL"));
    }

    #[test]
    fn move_symbol_reorders_within_a_list() {
        let (_dir, mut store) = seeded("move");

        // Move NVDA (index 2) to the front of My Symbols.
        assert!(store.move_symbol(0, 2, 0));
        assert_eq!(
            store.lists()[0].symbols,
            vec!["NVDA", "AAPL", "MSFT", "TSLA", "^GSPC", "^IXIC"]
        );

        // Move it back to the end.
        assert!(store.move_symbol(0, 0, 5));
        assert_eq!(
            store.lists()[0].symbols,
            vec!["AAPL", "MSFT", "TSLA", "^GSPC", "^IXIC", "NVDA"]
        );

        assert!(!store.move_symbol(0, 0, 0), "no-op move");
        assert!(!store.move_symbol(0, 99, 0), "from out of range");
        assert!(!store.move_symbol(0, 0, 99), "to out of range");
        assert!(!store.move_symbol(4, 0, 1), "bad list index");
        assert_eq!(store.lists()[0].symbols.len(), 6);

        // Reordering a custom list does not reorder the union.
        assert!(store.new_list("Tech"));
        assert!(store.add_symbol(1, "AMD"));
        assert!(store.add_symbol(1, "ORCL"));
        let union_before = store.lists()[0].symbols.clone();
        assert!(store.move_symbol(1, 1, 0));
        assert_eq!(store.lists()[1].symbols, vec!["ORCL", "AMD"]);
        assert_eq!(store.lists()[0].symbols, union_before);
    }

    /// Drag-and-drop move semantics: up, down, no-op, out-of-range, and the
    /// reordered list surviving a save/load round trip.
    #[test]
    fn move_symbol_up_down_noop_out_of_range_and_persist() {
        let (dir, mut store) = seeded("move-persist");

        // Up: NVDA (2) to 1.
        assert!(store.move_symbol(0, 2, 1));
        assert_eq!(
            store.lists()[0].symbols,
            vec!["AAPL", "NVDA", "MSFT", "TSLA", "^GSPC", "^IXIC"]
        );

        // Down: NVDA (1) past MSFT and TSLA to 3.
        assert!(store.move_symbol(0, 1, 3));
        assert_eq!(
            store.lists()[0].symbols,
            vec!["AAPL", "MSFT", "TSLA", "NVDA", "^GSPC", "^IXIC"]
        );

        // No-op and out-of-range moves leave the order untouched.
        let before = store.lists()[0].symbols.clone();
        assert!(!store.move_symbol(0, 2, 2), "no-op");
        assert!(!store.move_symbol(0, before.len(), 0), "from out of range");
        assert!(!store.move_symbol(0, 0, before.len()), "to out of range");
        assert!(!store.move_symbol(4, 0, 1), "bad list index");
        assert_eq!(store.lists()[0].symbols, before);

        // Persistence round trip: the reloaded list keeps the new order.
        store.save().expect("save must succeed");
        let reloaded = WatchlistStore::with_path(dir.watchlist_file());
        assert_eq!(reloaded.lists()[0].symbols, before);
    }

    /// The drag path resolves both ends by symbol name (row indices shift
    /// under a display sort), so the by-name helper gets its own semantics.
    #[test]
    fn move_symbol_to_resolves_both_ends_by_name() {
        let (_dir, mut store) = seeded("move-by-name");

        // Down: AAPL onto TSLA lands in TSLA's old slot.
        assert!(store.move_symbol_to(0, "AAPL", "TSLA"));
        assert_eq!(
            store.lists()[0].symbols,
            vec!["MSFT", "NVDA", "TSLA", "AAPL", "^GSPC", "^IXIC"]
        );

        // Up: AAPL back onto MSFT (now first) lands above it.
        assert!(store.move_symbol_to(0, "AAPL", "MSFT"));
        assert_eq!(
            store.lists()[0].symbols,
            vec!["AAPL", "MSFT", "NVDA", "TSLA", "^GSPC", "^IXIC"]
        );

        // Unknown names, a self-target and a bad list index are rejected.
        assert!(!store.move_symbol_to(0, "NOPE", "MSFT"));
        assert!(!store.move_symbol_to(0, "AAPL", "NOPE"));
        assert!(!store.move_symbol_to(0, "AAPL", "AAPL"), "no-op");
        assert!(!store.move_symbol_to(9, "AAPL", "MSFT"), "bad list index");
        assert_eq!(store.lists()[0].symbols.len(), 6);
    }

    #[test]
    fn save_then_load_round_trip() {
        let (dir, mut store) = seeded("roundtrip");

        assert!(store.new_list("Tech"));
        assert!(store.add_symbol(1, "AMD"));
        assert!(store.add_symbol(1, "ORCL"));
        assert!(store.new_list("Indices"));
        assert!(store.add_symbol(2, "^DJI"));
        // Move ^DJI to the front of "Indices" (currently a no-op) then add one
        // more so reordering is exercised through the round-trip too.
        assert!(store.add_symbol(2, "^RUT"));
        assert!(store.move_symbol(2, 1, 0));
        assert_eq!(store.lists()[2].symbols, vec!["^RUT", "^DJI"]);
        assert!(store.set_current(1));

        store.save().expect("save must succeed");
        assert!(dir.watchlist_file().exists(), "file written");

        // No temp file left behind.
        let leftovers: Vec<String> = fs::read_dir(dir.watchlist_file().parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");

        let reloaded = WatchlistStore::with_path(dir.watchlist_file());
        assert_eq!(reloaded.lists(), store.lists());
        assert_eq!(reloaded.current_index(), 1);
        assert_eq!(reloaded.current().name, "Tech");

        // Saved JSON is human-readable and versioned.
        let raw = fs::read_to_string(dir.watchlist_file()).unwrap();
        assert!(raw.contains("\"version\": 1"), "raw: {raw}");
        assert!(raw.contains("My Symbols"));
        assert!(raw.contains("\"current\": 1"));
    }

    #[test]
    fn my_symbols_is_undeletable_and_cannot_be_renamed() {
        let (_dir, mut store) = seeded("protected");
        assert!(store.new_list("Tech"));

        assert!(!store.remove_list(0), "My Symbols cannot be deleted");
        assert_eq!(store.lists().len(), 2);
        assert_eq!(store.lists()[0].name, DEFAULT_LIST_NAME);

        assert!(!store.rename_list(0, "Renamed"), "My Symbols keeps its name");
        assert_eq!(store.lists()[0].name, DEFAULT_LIST_NAME);

        // Custom lists can be renamed and deleted.
        assert!(store.rename_list(1, "Technology"));
        assert_eq!(store.lists()[1].name, "Technology");
        assert!(!store.rename_list(1, DEFAULT_LIST_NAME), "reserved name");
        assert!(!store.new_list("technology"), "duplicate name (case-insensitive)");
        assert!(!store.new_list("  "), "empty name");

        assert!(store.remove_list(1));
        assert_eq!(names(&store), vec![DEFAULT_LIST_NAME]);
        assert_eq!(store.current_index(), 0, "selection falls back to My Symbols");
        assert!(!store.remove_list(1), "index now out of range");
    }

    #[test]
    fn loading_a_file_without_my_symbols_repairs_the_union() {
        let dir = TempDir::new("repair");
        let file = dir.watchlist_file();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            r#"{"version":1,"current":0,"lists":[
                 {"name":"Tech","symbols":["AMD","AMD","ORCL"]},
                 {"name":"Energy","symbols":["XOM"]}
               ]}"#,
        )
        .unwrap();

        let store = WatchlistStore::with_path(&file);
        assert_eq!(names(&store), vec![DEFAULT_LIST_NAME, "Tech", "Energy"]);
        assert_eq!(store.lists()[1].symbols, vec!["AMD", "ORCL"], "deduped");
        assert_eq!(store.lists()[0].symbols, vec!["AMD", "ORCL", "XOM"]);
        assert_eq!(store.current_index(), 0);
    }

    #[test]
    fn corrupt_file_falls_back_to_defaults() {
        let dir = TempDir::new("corrupt");
        let file = dir.watchlist_file();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "{not json at all").unwrap();

        let store = WatchlistStore::with_path(&file);
        assert_eq!(names(&store), vec![DEFAULT_LIST_NAME]);
        assert_eq!(store.lists()[0].symbols.len(), DEFAULT_SYMBOLS.len());
    }

    #[test]
    fn move_list_keeps_the_active_list_by_name() {
        let (_dir, mut store) = seeded("move-list-active");
        assert!(store.new_list("Tech"));
        assert!(store.new_list("Energy"));
        assert!(store.set_current(1), "Tech is active");
        assert_eq!(store.current().name, "Tech");

        // Tech moves from 1 to 2: every index in between shifts, but the
        // active list must stay the same one.
        assert!(store.move_list(1, 2));
        assert_eq!(names(&store), vec![DEFAULT_LIST_NAME, "Energy", "Tech"]);
        assert_eq!(store.current().name, "Tech");
        assert_eq!(store.current_index(), 2);

        // And back.
        assert!(store.move_list(2, 1));
        assert_eq!(names(&store), vec![DEFAULT_LIST_NAME, "Tech", "Energy"]);
        assert_eq!(store.current().name, "Tech");
        assert_eq!(store.current_index(), 1);
    }

    #[test]
    fn move_list_of_a_non_active_list_keeps_current_valid() {
        let (_dir, mut store) = seeded("move-list-other");
        assert!(store.new_list("A"));
        assert!(store.new_list("B"));
        assert!(store.new_list("C"));
        assert!(store.set_current(2), "B is active");
        assert_eq!(store.current().name, "B");

        // Move A past the active list: B shifts from 2 down to 1.
        assert!(store.move_list(1, 3));
        assert_eq!(names(&store), vec![DEFAULT_LIST_NAME, "B", "C", "A"]);
        assert_eq!(store.current().name, "B");
        assert_eq!(store.current_index(), 1);

        // Move C in front of the active list: B shifts from 1 up to 2.
        assert!(store.move_list(2, 1));
        assert_eq!(names(&store), vec![DEFAULT_LIST_NAME, "C", "B", "A"]);
        assert_eq!(store.current().name, "B");
        assert_eq!(store.current_index(), 2);
        assert!(store.current_index() < store.lists().len());

        // A move entirely after the active list leaves the index untouched.
        assert!(store.set_current(1)); // C
        assert!(store.move_list(2, 3)); // B <-> A, both after C
        assert_eq!(names(&store), vec![DEFAULT_LIST_NAME, "C", "A", "B"]);
        assert_eq!(store.current().name, "C");
        assert_eq!(store.current_index(), 1);
    }

    #[test]
    fn move_list_rejects_noops_and_out_of_range() {
        let (_dir, mut store) = seeded("move-list-guard");
        assert!(store.new_list("Tech"));
        let before = names(&store);

        assert!(!store.move_list(1, 1), "no-op");
        assert!(!store.move_list(0, 1), "My Symbols is pinned");
        assert!(!store.move_list(1, 0), "cannot move into the pinned slot");
        assert!(!store.move_list(9, 1), "from out of range");
        assert!(!store.move_list(1, 9), "to out of range");
        assert_eq!(names(&store), before);
        assert_eq!(store.current_index(), 0);
    }

    #[test]
    fn new_list_rejects_duplicates_and_empty_without_mutating() {
        let (_dir, mut store) = seeded("new-list-guard");

        assert!(store.new_list("Tech"), "fresh name is created");
        assert_eq!(store.lists().last().unwrap().name, "Tech");
        assert!(store.contains_list("Tech"));
        assert!(store.contains_list("  tech  "), "case-insensitive, trimmed");
        assert!(!store.contains_list("Energy"));

        let before = names(&store);
        assert!(!store.new_list("tech"), "duplicate (case-insensitive)");
        assert!(!store.new_list(" Tech "), "duplicate after trim");
        assert!(!store.new_list(""), "empty");
        assert!(!store.new_list("   "), "blank");
        assert_eq!(names(&store), before, "rejected names never mutate");
        assert_eq!(store.current_index(), 0);
    }

    #[test]
    fn favorite_defaults_to_false() {
        let (_dir, mut store) = seeded("favorite-default");
        assert!(!store.lists()[0].favorite, "My Symbols starts not favorite");
        assert!(!store.is_favorite(0));
        assert!(store.favorites().is_empty());

        assert!(store.new_list("Tech"));
        assert!(!store.lists()[1].favorite, "new lists default to not favorite");
        assert!(!store.is_favorite(1));
        assert!(store.favorites().is_empty());
    }

    #[test]
    fn toggle_favorite_on_off_persists_through_round_trip() {
        let (dir, mut store) = seeded("favorite-roundtrip");
        assert!(store.new_list("Tech"));
        assert!(store.new_list("Energy"));

        assert!(store.toggle_favorite(1), "toggle returns the new flag");
        assert!(store.is_favorite(1));
        assert!(store.toggle_favorite(2));
        // Toggle Tech off and back on to prove both directions survive a save.
        assert!(!store.toggle_favorite(1), "toggling off returns false");
        assert!(store.toggle_favorite(1), "and back on returns true");

        store.save().expect("save must succeed");
        let raw = fs::read_to_string(dir.watchlist_file()).unwrap();
        assert!(raw.contains("\"favorite\": true"), "raw: {raw}");
        assert!(raw.contains("\"favorite\": false"), "raw: {raw}");

        let reloaded = WatchlistStore::with_path(dir.watchlist_file());
        assert!(reloaded.is_favorite(1));
        assert!(reloaded.is_favorite(2));
        assert!(!reloaded.is_favorite(0));

        // Toggling off also persists.
        let (dir2, mut store2) = seeded("favorite-roundtrip-off");
        assert!(store2.new_list("Tech"));
        assert!(store2.toggle_favorite(1));
        store2.save().expect("save must succeed");
        let mut reloaded2 = WatchlistStore::with_path(dir2.watchlist_file());
        assert!(reloaded2.is_favorite(1));
        assert!(!reloaded2.toggle_favorite(1));
        reloaded2.save().expect("save must succeed");
        let reloaded3 = WatchlistStore::with_path(dir2.watchlist_file());
        assert!(!reloaded3.is_favorite(1));
    }

    #[test]
    fn old_json_without_favorite_field_loads_as_false() {
        let dir = TempDir::new("favorite-old-json");
        let file = dir.watchlist_file();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        // Exactly the pre-favorite on-disk shape (no `favorite` key).
        fs::write(
            &file,
            r#"{"version":1,"current":1,"lists":[
                 {"name":"My Symbols","symbols":["AAPL"]},
                 {"name":"Tech","symbols":["AMD"]}
               ]}"#,
        )
        .unwrap();

        let store = WatchlistStore::with_path(&file);
        assert_eq!(store.lists()[1].name, "Tech");
        assert!(!store.lists()[1].favorite, "missing field deserializes as false");
        assert!(!store.is_favorite(1));
        assert!(store.favorites().is_empty());

        // Bare-array files (hand-edited) behave the same.
        fs::write(&file, r#"[{"name":"Tech","symbols":["AMD"]}]"#).unwrap();
        let store = WatchlistStore::with_path(&file);
        assert!(!store.lists().iter().any(|l| l.favorite));
    }

    #[test]
    fn my_symbols_and_out_of_range_cannot_be_favorited() {
        let (_dir, mut store) = seeded("favorite-guard");
        assert!(store.new_list("Tech"));

        assert!(!store.toggle_favorite(0), "index 0 is a no-op");
        assert!(!store.is_favorite(0));
        assert!(!store.lists()[0].favorite);
        assert!(store.favorites().is_empty());

        assert!(!store.toggle_favorite(99), "out of range is a no-op");
        assert!(!store.is_favorite(99));
        assert!(store.favorites().is_empty());

        // A hand-edited file claiming My Symbols is favorite stays excluded.
        store.lists[0].favorite = true;
        assert!(!store.is_favorite(0), "index 0 never reports favorite");
        assert_eq!(store.favorites(), Vec::<String>::new());
        assert!(store.toggle_favorite(1));
        assert_eq!(store.favorites(), vec!["Tech".to_string()]);
    }

    #[test]
    fn favorites_returns_names_in_sidebar_order() {
        let (dir, mut store) = seeded("favorite-order");
        assert!(store.new_list("Alpha"));
        assert!(store.new_list("Beta"));
        assert!(store.new_list("Gamma"));

        // Toggle out of order; results follow list order, not toggle order.
        assert!(store.toggle_favorite(3));
        assert!(store.toggle_favorite(1));
        assert_eq!(
            store.favorites(),
            vec!["Alpha".to_string(), "Gamma".to_string()]
        );

        // Order survives a save/load round trip and reordering.
        store.save().expect("save must succeed");
        let mut reloaded = WatchlistStore::with_path(dir.watchlist_file());
        assert_eq!(
            reloaded.favorites(),
            vec!["Alpha".to_string(), "Gamma".to_string()]
        );
        assert!(reloaded.move_list(1, 3), "Alpha moves to the end");
        assert_eq!(
            reloaded.favorites(),
            vec!["Gamma".to_string(), "Alpha".to_string()]
        );
        assert_eq!(reloaded.favorites().len(), 2);
    }

    #[test]
    fn stale_windows_do_not_lose_symbol_updates() {
        let dir = TempDir::new("stale-lost-update");
        let path = dir.watchlist_file();
        WatchlistStore::with_path(&path)
            .save()
            .expect("seed save succeeds");

        // Each window loaded its own snapshot before either edit happened.
        let mut window_a = WatchlistStore::with_path(&path);
        let mut window_b = WatchlistStore::with_path(&path);

        window_a
            .transact(|latest| latest.add_symbol(0, "AMD"))
            .expect("window A transaction");
        window_b
            .transact(|latest| latest.add_symbol(0, "NBIS"))
            .expect("window B transaction");

        let disk = WatchlistStore::with_path(&path);
        assert!(disk.lists()[0].contains("AMD"), "window A update survived");
        assert!(disk.lists()[0].contains("NBIS"), "window B update survived");
        assert_eq!(
            disk.lists()[0]
                .symbols
                .iter()
                .filter(|s| *s == "AMD")
                .count(),
            1,
            "no duplicate after reloading latest"
        );
    }

    #[test]
    fn stale_windows_do_not_lose_list_creations_and_renames() {
        let dir = TempDir::new("stale-list-lost-update");
        let path = dir.watchlist_file();
        WatchlistStore::with_path(&path)
            .save()
            .expect("seed save");

        let mut window_a = WatchlistStore::with_path(&path);
        let mut window_b = WatchlistStore::with_path(&path);
        window_a
            .transact(|latest| latest.new_list("Energy"))
            .expect("window A creates Energy");
        window_b
            .transact(|latest| latest.new_list("Banks"))
            .expect("window B creates Banks");

        // B's transaction reloaded Energy, so a rename by identity sees it.
        window_b
            .transact(|latest| {
                let idx = latest.list_index_by_name("Energy").expect("Energy survived");
                latest.rename_list(idx, "Utilities")
            })
            .expect("window B renames Energy");

        let disk = WatchlistStore::with_path(&path);
        assert_eq!(
            names(&disk),
            vec![DEFAULT_LIST_NAME, "Utilities", "Banks"]
        );
    }

    #[test]
    fn transaction_preserves_active_list_identity_when_other_window_deletes_list() {
        let dir = TempDir::new("stale-active-delete");
        let path = dir.watchlist_file();
        let mut seed = WatchlistStore::with_path(&path);
        assert!(seed.new_list("Tech"));
        assert!(seed.new_list("Energy"));
        assert!(seed.add_symbol(2, "XOM"));
        assert!(seed.set_current(2), "Energy is active");
        seed.save().expect("seed save");

        let mut window = WatchlistStore::with_path(&path);
        let mut other = WatchlistStore::with_path(&path);
        assert_eq!(window.current().name, "Energy");
        assert_eq!(window.current_index(), 2);

        // The other window deletes Tech: Energy shifts from index 2 to 1.
        other
            .transact(|latest| latest.remove_list(1))
            .expect("other delete");
        let disk = WatchlistStore::with_path(&path);
        assert_eq!(disk.lists()[1].name, "Energy");

        // This window is stale (index 2 would now be out of range / wrong).
        assert_eq!(window.current_index(), 2);
        window
            .transact(|latest| {
                let idx = latest.current_index();
                assert_eq!(
                    latest.lists()[idx].name, "Energy",
                    "reloaded current must be re-pointed by identity"
                );
                latest.add_symbol(idx, "XOM")
            })
            .expect("stale window transaction");

        let reloaded = WatchlistStore::with_path(&path);
        assert_eq!(names(&reloaded), vec![DEFAULT_LIST_NAME, "Energy"]);
        let energy = reloaded
            .lists()
            .iter()
            .find(|l| l.name == "Energy")
            .unwrap();
        assert!(energy.contains("XOM"), "edit landed on Energy");
        assert!(reloaded.lists()[0].contains("XOM"));
        assert_eq!(reloaded.current().name, "Energy");
    }

    #[test]
    fn transaction_preserves_active_list_identity_when_other_window_reorders_lists() {
        let dir = TempDir::new("stale-active-reorder");
        let path = dir.watchlist_file();
        let mut seed = WatchlistStore::with_path(&path);
        assert!(seed.new_list("Alpha"));
        assert!(seed.new_list("Beta"));
        assert!(seed.set_current(2), "Beta is active");
        seed.save().expect("seed save");

        let mut window = WatchlistStore::with_path(&path);
        let mut other = WatchlistStore::with_path(&path);
        assert_eq!(window.current().name, "Beta");

        // Swap Alpha and Beta on disk: stale index 2 now names Alpha.
        other
            .transact(|latest| latest.move_list(1, 2))
            .expect("other move");
        let disk = WatchlistStore::with_path(&path);
        assert_eq!(names(&disk), vec![DEFAULT_LIST_NAME, "Beta", "Alpha"]);

        assert_eq!(window.current().name, "Beta");
        window
            .transact(|latest| {
                let idx = latest.current_index();
                assert_eq!(latest.lists()[idx].name, "Beta");
                latest.add_symbol(idx, "MSFT")
            })
            .expect("window transaction");

        let reloaded = WatchlistStore::with_path(&path);
        let beta = reloaded.lists().iter().find(|l| l.name == "Beta").unwrap();
        let alpha = reloaded.lists().iter().find(|l| l.name == "Alpha").unwrap();
        assert!(beta.contains("MSFT"), "edit landed on Beta");
        assert!(!alpha.contains("MSFT"), "Alpha was not the target");
        assert!(reloaded.lists()[0].contains("MSFT"));
    }

    #[test]
    fn stale_list_target_is_resolved_by_name() {
        let dir = TempDir::new("stale-list-target");
        let path = dir.watchlist_file();
        let mut seed = WatchlistStore::with_path(&path);
        assert!(seed.new_list("Alpha"));
        assert!(seed.new_list("Beta"));
        assert!(seed.new_list("Gamma"));
        seed.save().expect("seed save");

        let stale = WatchlistStore::with_path(&path);
        let mut other = WatchlistStore::with_path(&path);
        other
            .transact(|latest| latest.remove_list(1))
            .expect("other deletes Alpha");
        // Stale index 2 was Beta; in the latest file index 2 is Gamma.
        assert_eq!(stale.lists()[2].name, "Beta");
        let disk = WatchlistStore::with_path(&path);
        assert_eq!(disk.lists()[2].name, "Gamma");

        let target_name = stale.lists()[2].name.clone();
        let mut window = stale;
        window
            .transact(|latest| {
                let idx = latest
                    .list_index_by_name(&target_name)
                    .expect("Beta still exists");
                assert_eq!(latest.lists()[idx].name, "Beta");
                latest.rename_list(idx, "Beta Renamed")
            })
            .expect("window rename");

        let reloaded = WatchlistStore::with_path(&path);
        assert_eq!(
            names(&reloaded),
            vec![DEFAULT_LIST_NAME, "Beta Renamed", "Gamma"],
            "Beta was targeted by name, Gamma untouched"
        );
    }

    #[test]
    fn noop_transaction_keeps_persisted_selection_and_file_bytes() {
        let dir = TempDir::new("noop-transaction");
        let path = dir.watchlist_file();
        let mut seed = WatchlistStore::with_path(&path);
        assert!(seed.new_list("Tech"));
        assert!(seed.set_current(1));
        seed.save().expect("seed save");
        let before = fs::read(&path).unwrap();

        let mut window = WatchlistStore::with_path(&path);
        // This window is looking at My Symbols (0) while disk says Tech (1).
        assert!(window.set_current(0));
        let changed = window
            .transact(|latest| latest.toggle_favorite(0))
            .expect("no-op transaction");
        assert!(!changed, "index 0 cannot be favorited");
        assert_eq!(
            fs::read(&path).unwrap(),
            before,
            "a no-op must not rewrite the file or clobber the persisted selection"
        );
        let disk = WatchlistStore::with_path(&path);
        assert_eq!(disk.current().name, "Tech");
        assert_eq!(window.current().name, DEFAULT_LIST_NAME);
    }

    #[test]
    fn transaction_reads_old_file_without_favorite_field() {
        let dir = TempDir::new("old-file-transaction");
        let file = dir.watchlist_file();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            r#"{"version":1,"current":1,"lists":[
                 {"name":"My Symbols","symbols":["AAPL","AMD"]},
                 {"name":"Tech","symbols":["AMD"]}
               ]}"#,
        )
        .unwrap();

        let mut store = WatchlistStore::with_path(&file);
        let persisted = store.transact(|latest| {
            let idx = latest.list_index_by_name("Tech").unwrap();
            latest.add_symbol(idx, "ORCL");
            latest.add_symbol(idx, "CRM")
        });
        persisted.expect("transaction over old file");
        // The old file's lists survive and the old bare fields gain the
        // current schema defaults when rewritten.
        let reloaded = WatchlistStore::with_path(&file);
        assert_eq!(names(&reloaded), vec![DEFAULT_LIST_NAME, "Tech"]);
        assert!(!reloaded.lists()[0].favorite);
        assert!(!reloaded.lists()[1].favorite);
        assert!(reloaded.lists()[1].contains("AMD"));
        assert!(reloaded.lists()[1].contains("ORCL"));
        assert!(reloaded.lists()[1].contains("CRM"));
        assert!(reloaded.lists()[0].contains("AAPL"));
        assert!(reloaded.lists()[0].contains("CRM"));
    }

    #[test]
    fn concurrent_transactions_from_threads_preserve_every_update() {
        use std::sync::{Arc, Barrier};

        let dir = TempDir::new("concurrent-threads");
        let path = dir.watchlist_file();
        WatchlistStore::with_path(&path)
            .save()
            .expect("seed save");

        const THREADS: usize = 6;
        const ADDS_PER_THREAD: usize = 5;
        let barrier = Arc::new(Barrier::new(THREADS));
        let mut handles = Vec::new();
        for t in 0..THREADS {
            let path = path.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let mut store = WatchlistStore::with_path(&path);
                barrier.wait();
                for i in 0..ADDS_PER_THREAD {
                    let symbol = format!("T{t}S{i}");
                    store
                        .transact(|latest| latest.add_symbol(0, &symbol))
                        .expect("thread transaction");
                }
            }));
        }
        for handle in handles {
            handle.join().expect("thread joined");
        }

        let reloaded = WatchlistStore::with_path(&path);
        for t in 0..THREADS {
            for i in 0..ADDS_PER_THREAD {
                let symbol = format!("T{t}S{i}");
                assert!(
                    reloaded.lists()[0].contains(&symbol),
                    "missing concurrent update {symbol}"
                );
            }
        }
        assert_eq!(reloaded.lists()[0].symbols.len(), DEFAULT_SYMBOLS.len() + THREADS * ADDS_PER_THREAD);
    }

    #[test]
    fn reload_keeps_the_active_list_by_name_and_takes_other_edits() {
        let dir = TempDir::new("reload");
        let path = dir.watchlist_file();
        let mut seed = WatchlistStore::with_path(&path);
        assert!(seed.new_list("Tech"));
        assert!(seed.new_list("Energy"));
        assert!(seed.set_current(2), "Energy is active");
        seed.save().expect("seed save");

        let mut window = WatchlistStore::with_path(&path);
        assert_eq!(window.current().name, "Energy");

        let mut other = WatchlistStore::with_path(&path);
        other
            .transact(|latest| {
                latest.new_list("Banks");
                latest.remove_list(1)
            })
            .expect("other window edits");

        // Energy moved from index 2 to 1; identity, not the index, wins.
        assert!(window.reload());
        assert_eq!(window.current().name, "Energy");
        assert!(window.lists().iter().any(|list| list.name == "Banks"));
        assert!(!window.lists().iter().any(|list| list.name == "Tech"));
        assert!(!window.reload(), "nothing new to reload");
    }

    #[test]
    fn reload_tracks_the_file_mtime_and_skips_unchanged_files() {
        let dir = TempDir::new("mtime");
        let path = dir.watchlist_file();
        let mut window = WatchlistStore::with_path(&path);
        assert_eq!(window.last_mtime, file_mtime(&path), "load records mtime");

        let mut other = WatchlistStore::with_path(&path);
        other
            .transact(|latest| latest.new_list("Tech"))
            .expect("other window writes");
        assert_ne!(file_mtime(&path), window.last_mtime, "write moved mtime");

        assert!(window.reload(), "changed file is re-read");
        assert_eq!(
            window.last_mtime,
            file_mtime(&path),
            "reload records the observed mtime"
        );
        assert!(!window.reload(), "untouched file is skipped");
    }

    #[test]
    fn transaction_refuses_to_overwrite_a_corrupt_file() {
        let dir = TempDir::new("corrupt-transaction");
        let path = dir.watchlist_file();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{").unwrap();

        // Loading tolerates the corrupt file, but a mutation must not replace
        // it with defaults.
        let mut store = WatchlistStore::with_path(&path);
        let result = store.transact(|latest| latest.add_symbol(0, "AMD"));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{");
    }
}
