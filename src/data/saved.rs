//! SAVED STORIES (local persistence). Owned file: do not edit any other file.
//!
//! Our Windows equivalent of Apple's Save-to-News (Apple News is unavailable
//! here): a small JSON store of saved news stories.
//!
//! Contract (orchestrator-fixed):
//!   pub struct SavedStory { title, url, publisher, saved_at }  // saved_at: unix seconds
//!   pub fn default_path() -> Option<PathBuf>;   // %APPDATA%\stocks\saved-stories.json
//!   pub struct SavedStories { /* private items */ }
//!   impl SavedStories {
//!       pub fn load(path: &Path) -> Self;          // corrupt/missing => empty, never panic
//!       pub fn save(&self, path: &Path) -> io::Result<()>;
//!       pub fn contains(&self, url: &str) -> bool;
//!       pub fn toggle(&mut self, story: SavedStory) -> bool;  // true = now saved, false = removed
//!       pub fn remove(&mut self, url: &str) -> bool;
//!       pub fn all(&self) -> &[SavedStory];        // newest first
//!       pub fn len(&self) -> usize;
//!   }
//!
//! Semantics:
//! - Story identity is the URL, compared case-sensitively after trimming
//!   surrounding whitespace. The stored URL is trimmed.
//! - `toggle` removes the story when the URL is already saved (returns false)
//!   and otherwise inserts it (returns true), so toggling the same URL with
//!   different metadata never duplicates it.
//! - At most 100 stories are kept; the oldest by `saved_at` are dropped.
//! - Entries are always ordered newest first (descending `saved_at`).
//! - `load` never creates directories and tolerates hand-edited files: it
//!   trims URLs, drops blank URLs and duplicate URLs (keeping the newest) and
//!   enforces the cap and ordering. A missing or malformed file is empty.
//! - `save` creates the parent directory and writes pretty JSON via a temp
//!   file + rename, matching the `store.rs` watchlist pattern.
//! - A blank URL is ignored by `toggle` (returns false, no state change).
//!
//! NOTE: `src/data/mod.rs` is orchestrator-owned; it declares this module.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Hard cap on stored stories; the oldest entries are dropped beyond this.
const MAX_STORIES: usize = 100;

/// File name under the `stocks` config directory.
const FILE_NAME: &str = "saved-stories.json";

/// One saved news story.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SavedStory {
    pub title: String,
    pub url: String,
    pub publisher: String,
    /// Unix timestamp in seconds (when the user saved the story).
    pub saved_at: i64,
    /// Optional resolved artwork URL (feed image or article `og:image`) for
    /// stories saved after thumbnails shipped. Older JSON rows lack this
    /// field and deserialize to `None` (the saved page shows the publisher
    /// tile); `None` is omitted from newly written JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    /// Optional real byline extracted from article metadata. Older JSON rows
    /// lack this field and deserialize to `None`; `None` is omitted on write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

/// Production storage path: `%APPDATA%\stocks\saved-stories.json` (on
/// Windows; `dirs::config_dir()` elsewhere). `None` when the OS has no
/// config directory.
pub fn default_path() -> Option<PathBuf> {
    std::env::var_os("STOCKS_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(dirs::config_dir)
        .map(|base| base.join("stocks").join(FILE_NAME))
}

/// In-memory saved-stories list, always newest first.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedStories {
    items: Vec<SavedStory>,
}

impl SavedStories {
    /// Read the store from `path`. A missing, unreadable, empty or corrupt
    /// file yields an empty store - this never panics and creates no
    /// directories.
    pub fn load(path: &Path) -> Self {
        let items = read_items(path);
        let mut stories = SavedStories { items };
        stories.normalize();
        stories
    }

    /// Persist as pretty JSON. Creates the parent directory when needed and
    /// writes a temp file first, then renames it over the target.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                fs::create_dir_all(dir)?;
            }
        }

        let json = serde_json::to_vec_pretty(&self.items).map_err(io::Error::from)?;
        let tmp_path = temp_path_for(path);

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

        match fs::rename(&tmp_path, path) {
            Ok(()) => Ok(()),
            Err(err) => {
                let _ = fs::remove_file(&tmp_path);
                Err(err)
            }
        }
    }

    /// Whether a story with this URL is saved (trimmed, case-sensitive).
    #[cfg(test)]
    pub fn contains(&self, url: &str) -> bool {
        self.items.iter().any(|story| same_url(&story.url, url))
    }

    /// Save the story when its URL is new, remove it when already saved.
    /// Returns true when the story is now saved, false when it was removed
    /// (or the URL is blank).
    pub fn toggle(&mut self, story: SavedStory) -> bool {
        let url = story.url.trim().to_string();
        if url.is_empty() {
            return false;
        }
        if self.remove(&url) {
            return false;
        }

        let mut entry = SavedStory { url, ..story };
        entry.image_url = clean_image_url(entry.image_url);
        entry.author = clean_author(entry.author);
        self.items.push(entry);
        self.sort_newest_first();
        self.items.truncate(MAX_STORIES);
        true
    }

    /// Remove the story with this URL (trimmed, case-sensitive). Returns
    /// whether anything was removed.
    pub fn remove(&mut self, url: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|story| !same_url(&story.url, url));
        self.items.len() != before
    }

    /// All saved stories, newest first.
    pub fn all(&self) -> &[SavedStory] {
        &self.items
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// True when nothing is saved (companion of `len`).
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn sort_newest_first(&mut self) {
        // Stable sort: equal timestamps keep their relative order.
        self.items.sort_by_key(|story| std::cmp::Reverse(story.saved_at));
    }

    /// Restore the invariants after loading a (possibly hand-edited) file:
    /// trimmed non-empty URLs, no duplicates (newest wins), newest first, cap.
    fn normalize(&mut self) {
        for story in &mut self.items {
            story.url = story.url.trim().to_string();
            story.image_url = clean_image_url(story.image_url.take());
            story.author = clean_author(story.author.take());
        }
        self.items.retain(|story| !story.url.is_empty());
        self.sort_newest_first();

        let mut seen: Vec<String> = Vec::with_capacity(self.items.len());
        self.items.retain(|story| {
            if seen.iter().any(|url| url == &story.url) {
                false
            } else {
                seen.push(story.url.clone());
                true
            }
        });
        self.items.truncate(MAX_STORIES);
    }
}

/// URL identity: surrounding whitespace ignored, case preserved.
fn same_url(a: &str, b: &str) -> bool {
    a.trim() == b.trim()
}

/// Trim an optional artwork URL; blank values become `None`.
fn clean_image_url(url: Option<String>) -> Option<String> {
    url.map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
}

/// Trim an optional real byline; blank values become `None`.
fn clean_author(author: Option<String>) -> Option<String> {
    author
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
}

/// Sibling temp path so the final rename stays on one volume.
fn temp_path_for(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| FILE_NAME.to_string());
    let tmp_name = format!("{name}.{}.tmp", std::process::id());
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

/// Read the JSON array. `Vec::new()` for a missing/empty/malformed file so a
/// corrupt store degrades to "nothing saved" instead of an error.
fn read_items(path: &Path) -> Vec<SavedStory> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    if text.trim().is_empty() {
        return Vec::new();
    }
    serde_json::from_str(&text).unwrap_or_default()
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
                "stocks-saved-test-{}-{}-{}",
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
            self.path.join("stocks").join("saved-stories.json")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn story(url: &str, title: &str, publisher: &str, saved_at: i64) -> SavedStory {
        SavedStory {
            title: title.to_string(),
            url: url.to_string(),
            publisher: publisher.to_string(),
            saved_at,
            image_url: None,
            author: None,
        }
    }

    fn seeded(tag: &str) -> (TempDir, SavedStories) {
        let dir = TempDir::new(tag);
        let stories = SavedStories::load(&dir.file());
        (dir, stories)
    }

    #[test]
    fn missing_file_loads_empty_without_creating_directories() {
        let dir = TempDir::new("missing");
        let file = dir.path.join("deep").join("nested").join(FILE_NAME);

        let stories = SavedStories::load(&file);

        assert_eq!(stories.len(), 0);
        assert!(stories.is_empty());
        assert!(stories.all().is_empty());
        assert!(!stories.contains("https://example.com/a"));
        assert!(
            !file.parent().unwrap().exists(),
            "load must not create directories"
        );
    }

    #[test]
    fn corrupt_file_loads_empty() {
        let dir = TempDir::new("corrupt");
        let file = dir.file();
        fs::create_dir_all(file.parent().unwrap()).unwrap();

        for garbage in [
            "{not json at all",
            "",
            "   \n\t ",
            "null",
            "42",
            r#"{"items": []}"#,
            r#"[{"title": "missing fields"}]"#,
            r#"[{"title": 1, "url": 2, "publisher": 3, "saved_at": 4}]"#,
        ] {
            fs::write(&file, garbage).unwrap();
            let stories = SavedStories::load(&file);
            assert_eq!(stories.len(), 0, "garbage must load empty: {garbage:?}");
        }
    }

    #[test]
    fn toggle_saves_then_removes() {
        let (_dir, mut stories) = seeded("toggle");
        let item = story("https://example.com/a", "Headline", "Publisher", 100);

        assert!(!stories.contains(&item.url));
        assert!(stories.toggle(item.clone()), "first toggle saves");
        assert!(stories.contains(&item.url));
        assert_eq!(stories.len(), 1);
        assert_eq!(stories.all(), std::slice::from_ref(&item));

        assert!(!stories.toggle(item.clone()), "second toggle removes");
        assert!(!stories.contains(&item.url));
        assert_eq!(stories.len(), 0);

        assert!(stories.toggle(item), "and can be saved again");
        assert_eq!(stories.len(), 1);
    }

    #[test]
    fn duplicate_url_replaces_instead_of_duplicating() {
        let (_dir, mut stories) = seeded("duplicate");
        let first = story("https://example.com/x", "First title", "Pub A", 100);
        assert!(stories.toggle(first));

        // Same URL (surrounding whitespace ignored) toggles the entry off...
        let second = story("  https://example.com/x  ", "Second title", "Pub B", 200);
        assert!(!stories.toggle(second.clone()));
        assert_eq!(stories.len(), 0);

        // ...and saving it again replaces the metadata, still one entry.
        assert!(stories.toggle(second));
        assert_eq!(stories.len(), 1);
        assert_eq!(stories.all()[0].title, "Second title");
        assert_eq!(stories.all()[0].publisher, "Pub B");
        assert_eq!(
            stories.all()[0].url, "https://example.com/x",
            "stored URL is trimmed"
        );
    }

    #[test]
    fn url_identity_is_case_sensitive_and_trimmed() {
        let (_dir, mut stories) = seeded("case");
        assert!(stories.toggle(story("https://example.com/Path", "T", "P", 1)));

        assert!(stories.contains("https://example.com/Path"));
        assert!(
            stories.contains("   https://example.com/Path   "),
            "surrounding whitespace is ignored"
        );
        assert!(
            !stories.contains("https://example.com/path"),
            "case matters"
        );

        // A differently-cased URL is a different story.
        assert!(stories.toggle(story("https://example.com/path", "T2", "P", 2)));
        assert_eq!(stories.len(), 2);
    }

    #[test]
    fn blank_url_is_ignored() {
        let (_dir, mut stories) = seeded("blank");
        assert!(!stories.toggle(story("   ", "No URL", "P", 1)));
        assert_eq!(stories.len(), 0);
        assert!(!stories.toggle(story("", "No URL", "P", 1)));
        assert_eq!(stories.len(), 0);
    }

    #[test]
    fn remove_by_url_reports_change() {
        let (_dir, mut stories) = seeded("remove");
        assert!(stories.toggle(story("https://example.com/a", "A", "P", 1)));
        assert!(stories.toggle(story("https://example.com/b", "B", "P", 2)));

        assert!(stories.remove(" https://example.com/a "));
        assert_eq!(stories.len(), 1);
        assert!(!stories.remove("https://example.com/a"), "already gone");
        assert!(stories.contains("https://example.com/b"));
    }

    #[test]
    fn all_is_newest_first() {
        let (_dir, mut stories) = seeded("order");
        assert!(stories.toggle(story("https://example.com/old", "Old", "P", 10)));
        assert!(stories.toggle(story("https://example.com/new", "New", "P", 30)));
        assert!(stories.toggle(story("https://example.com/mid", "Mid", "P", 20)));

        let urls: Vec<&str> = stories.all().iter().map(|s| s.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://example.com/new",
                "https://example.com/mid",
                "https://example.com/old"
            ]
        );
    }

    #[test]
    fn caps_at_100_keeping_newest() {
        let (_dir, mut stories) = seeded("cap");
        for i in 0..105 {
            assert!(stories.toggle(story(
                &format!("https://example.com/{i}"),
                &format!("Title {i}"),
                "P",
                i as i64,
            )));
            assert!(stories.len() <= MAX_STORIES);
        }

        assert_eq!(stories.len(), MAX_STORIES);
        assert_eq!(stories.all()[0].saved_at, 104, "newest first");
        assert_eq!(stories.all()[MAX_STORIES - 1].saved_at, 5, "oldest kept");
        assert!(!stories.contains("https://example.com/4"), "oldest dropped");
        assert!(stories.contains("https://example.com/5"));
        assert!(stories.contains("https://example.com/104"));
    }

    #[test]
    fn save_then_load_round_trip() {
        let dir = TempDir::new("roundtrip");
        let file = dir.file();
        assert!(!file.parent().unwrap().exists(), "nothing created yet");

        let mut stories = SavedStories::load(&file);
        assert_eq!(stories.len(), 0);
        for item in [
            story("https://example.com/a", "A & \"quoted\"", "Pub", 100),
            story("https://example.com/b", "B", "Other", 300),
            story("https://example.com/c", "C", "Pub", 200),
        ] {
            assert!(stories.toggle(item));
        }

        stories.save(&file).expect("save must succeed");
        assert!(file.exists(), "save creates the parent directory too");

        // Pretty, human-readable JSON with the contract fields.
        let raw = fs::read_to_string(&file).unwrap();
        for needle in [
            "\"title\": \"B\"",
            "\"url\": \"https://example.com/b\"",
            "\"publisher\": \"Other\"",
            "\"saved_at\": 300",
        ] {
            assert!(raw.contains(needle), "raw JSON missing {needle}: {raw}");
        }
        assert!(raw.contains('\n'), "pretty-printed, not compact");

        let reloaded = SavedStories::load(&file);
        assert_eq!(reloaded.all(), stories.all());
        assert_eq!(reloaded.all()[0].url, "https://example.com/b");

        // No temp file left behind.
        let leftovers: Vec<String> = fs::read_dir(file.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");

        // Saving an empty store writes a loadable empty array.
        let empty = SavedStories::load(&dir.path.join("nowhere.json"));
        empty.save(&file).unwrap();
        assert_eq!(SavedStories::load(&file).len(), 0);
    }

    #[test]
    fn load_normalizes_hand_edited_files() {
        let dir = TempDir::new("normalize");
        let file = dir.file();
        fs::create_dir_all(file.parent().unwrap()).unwrap();

        let mut items: Vec<SavedStory> = (0..102)
            .map(|i| {
                story(
                    &format!("https://example.com/{i}"),
                    &format!("Title {i}"),
                    "P",
                    i as i64,
                )
            })
            .collect();
        // Duplicate URL with older metadata: the newest entry must win.
        items.push(story("https://example.com/101", "Stale dupe", "P", 1));
        // Untrimmed URL and a blank one.
        items.push(story("  https://example.com/50  ", "Trimmed dupe", "P", 50));
        items.push(story("   ", "No URL", "P", 999));
        // Shuffled order on purpose.
        items.reverse();
        fs::write(&file, serde_json::to_string(&items).unwrap()).unwrap();

        let stories = SavedStories::load(&file);
        assert_eq!(stories.len(), MAX_STORIES, "cap enforced on load");
        assert_eq!(stories.all()[0].saved_at, 101, "sorted newest first");
        assert_eq!(stories.all()[0].title, "Title 101", "newest dupe kept");
        assert!(
            stories.all().iter().all(|s| !s.url.is_empty()),
            "blank URLs dropped"
        );
        assert!(
            stories.all().iter().all(|s| s.url.trim() == s.url),
            "URLs trimmed"
        );
        let mut urls: Vec<&str> = stories.all().iter().map(|s| s.url.as_str()).collect();
        urls.sort_unstable();
        urls.dedup();
        assert_eq!(urls.len(), stories.len(), "no duplicates remain");
        assert!(!stories.contains("https://example.com/0"), "oldest dropped");
    }

    #[test]
    fn legacy_rows_without_image_url_still_load() {
        let dir = TempDir::new("legacy");
        let file = dir.file();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        // Shape written by versions before thumbnails existed.
        let legacy = r#"[
            {"title": "Older story", "url": "https://example.com/old", "publisher": "Reuters", "saved_at": 10},
            {"title": "Another", "url": "https://example.com/older", "publisher": "CNBC", "saved_at": 5}
        ]"#;
        fs::write(&file, legacy).unwrap();

        let stories = SavedStories::load(&file);
        assert_eq!(stories.len(), 2);
        assert_eq!(stories.all()[0].title, "Older story");
        assert!(stories.all().iter().all(|s| s.image_url.is_none()));
    }

    #[test]
    fn image_url_round_trips_and_is_omitted_when_absent() {
        let dir = TempDir::new("image-url");
        let file = dir.file();
        let mut stories = SavedStories::load(&file);

        let mut with_image = story("https://example.com/a", "With art", "Pub", 100);
        with_image.image_url = Some("  https://img.example.com/a.jpg?w=160  ".into());
        assert!(stories.toggle(with_image));
        assert!(stories.toggle(story("https://example.com/b", "No art", "Pub", 200)));

        stories.save(&file).unwrap();
        let raw = fs::read_to_string(&file).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let entries = parsed.as_array().expect("array of stories");
        let with = entries
            .iter()
            .find(|entry| entry["url"] == "https://example.com/a")
            .expect("with-image entry");
        assert_eq!(
            with["image_url"], "https://img.example.com/a.jpg?w=160",
            "trimmed image_url persisted: {raw}"
        );
        let without = entries
            .iter()
            .find(|entry| entry["url"] == "https://example.com/b")
            .expect("no-image entry");
        assert!(
            without.get("image_url").is_none(),
            "None image_url is skipped: {raw}"
        );

        let reloaded = SavedStories::load(&file);
        assert_eq!(reloaded.all()[0].image_url.as_deref(), None);
        assert_eq!(
            reloaded.all()[1].image_url.as_deref(),
            Some("https://img.example.com/a.jpg?w=160")
        );
    }

    #[test]
    fn blank_or_padded_image_url_is_cleaned() {
        let (_dir, mut stories) = seeded("clean-image");
        let mut blank = story("https://example.com/a", "A", "P", 1);
        blank.image_url = Some("   ".into());
        assert!(stories.toggle(blank));
        assert_eq!(stories.all()[0].image_url, None);

        let mut padded = story("https://example.com/b", "B", "P", 2);
        padded.image_url = Some(" https://img.example.com/b.png ".into());
        assert!(stories.toggle(padded));
        assert_eq!(
            stories.all()[0].image_url.as_deref(),
            Some("https://img.example.com/b.png")
        );
    }

    #[test]
    #[cfg(windows)]
    fn default_path_shape_on_windows() {
        let path = default_path().expect("config dir exists on Windows");
        assert!(path.is_absolute());
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some(FILE_NAME),
            "file name"
        );
        let stocks_dir = path.parent().expect("has parent");
        assert_eq!(
            stocks_dir.file_name().and_then(|n| n.to_str()),
            Some("stocks"),
            "lives in the stocks config directory"
        );
        if let Some(appdata) = std::env::var_os("APPDATA") {
            assert_eq!(
                stocks_dir
                    .parent()
                    .unwrap()
                    .to_string_lossy()
                    .to_lowercase(),
                PathBuf::from(appdata).to_string_lossy().to_lowercase(),
                "config root is %APPDATA%"
            );
        }
        assert_eq!(
            path,
            stocks_dir.join(FILE_NAME),
            "path is <dir>/{}",
            FILE_NAME
        );
    }
}
