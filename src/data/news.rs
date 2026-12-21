//! NEWS DATA (per-symbol headlines). Owned file: do not edit any other file.
//!
//! Contract (orchestrator-fixed):
//!   pub struct NewsItem { title, publisher, published, url }
//!   pub fn fetch_news(client: &reqwest::blocking::Client, symbol: &str) -> Vec<NewsItem>;
//!
//! Feed: https://feeds.finance.yahoo.com/rss/2.0/headline?s={SYMBOL}&region=US&lang=en-US
//!
//! The RSS payload is parsed by hand (no new crate dependency): scan
//! `<item>...</item>` blocks and pull `<title>`, `<link>`, `<source>` and
//! `<pubDate>` with a small tag extractor, decoding the common XML/HTML
//! entities and CDATA wrappers. `published` is a compact relative label
//! ("3h ago", "Yesterday", "Dec 18") built with the existing `chrono`
//! dependency; an unparseable date yields an empty string.
//!
//! Story images: the live per-symbol feed currently ships NO per-item image
//! (only the channel-level Yahoo logo), so `NewsItem::image` is usually
//! `None` and the UI draws a deterministic publisher tile. The parser still
//! tolerantly recognizes the shapes that would carry an image if Yahoo adds
//! one: `<media:content url=…>`, `<media:thumbnail url=…>`, `<enclosure
//! url=… type="image/…">` and `<img src=…>` inside `<description>`.
//!
//! `ThumbCache` is a small on-disk cache (capped) for downloaded thumbnails,
//! keyed by URL; `fetch_thumb` downloads through it. `tile_index` /
//! `tile_initial` derive the placeholder tile from the publisher name with a
//! stable hash (never `DefaultHasher`, which is randomized per process).
//!
//! Failures (bad symbol, HTTP error, timeout, garbage body) degrade to an
//! empty `Vec` — this module never panics on network input.
//!
//! NOTE: `src/data/mod.rs` does not declare `pub mod news;` yet (that file is
//! orchestrator-owned); the module is otherwise self-contained.

use chrono::{DateTime, Datelike, Utc};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Browser-like User-Agent: Yahoo's public endpoints reject/limit the
/// default reqwest agent (same rationale as `search.rs`).
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
     AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const FEED_ENDPOINT: &str = "https://feeds.finance.yahoo.com/rss/2.0/headline";

/// Mirrors the macOS Stocks news card: at most five headlines per symbol.
const MAX_ITEMS: usize = 5;

/// Short request budget so a dead feed never stalls the UI for long.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

/// Longest image URL kept from the feed (defensive against garbage input).
const MAX_IMAGE_URL: usize = 2048;

/// Largest thumbnail download cached on disk (2 MiB). Yahoo thumbnails are
/// tens of KB; anything bigger is not a thumbnail.
pub const MAX_THUMB_BYTES: usize = 2 * 1024 * 1024;

/// How many cached thumbnail files are kept on disk before the oldest are
/// evicted.
pub const MAX_CACHED_THUMBS: usize = 64;

/// Number of muted tile colors. `ui/detail.slint`'s `tile-colors` array must
/// have exactly this many entries (mapped by index).
pub const TILE_PALETTE_LEN: usize = 8;

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// One headline for the news card of a symbol.
#[derive(Debug, Clone, PartialEq)]
pub struct NewsItem {
    /// Headline text, entity-decoded and trimmed.
    pub title: String,
    /// `<source>` text, or "Yahoo Finance" when the feed omits it.
    pub publisher: String,
    /// Short human label ("2h ago", "Yesterday", "Dec 18"); empty if the
    /// pubDate is missing or unparseable.
    pub published: String,
    /// Article URL from `<link>`, trimmed.
    pub url: String,
    /// Optional story image URL (`media:content`, `media:thumbnail`,
    /// image `enclosure`, or `<img src>` in the description). Yahoo's
    /// per-symbol RSS currently carries no item images, so this is usually
    /// `None` and the UI draws a publisher tile instead.
    pub image: Option<String>,
}

/// Fetch the latest headlines for `symbol` from Yahoo's public RSS feed.
///
/// Returns at most five items. An invalid symbol (anything outside
/// `[A-Za-z0-9.^-]`) short-circuits to an empty `Vec` without a request; any
/// network/HTTP/parse failure also degrades to an empty `Vec`.
pub fn fetch_news(client: &reqwest::blocking::Client, symbol: &str) -> Vec<NewsItem> {
    let symbol = symbol.trim();
    if !is_valid_symbol(symbol) {
        return Vec::new();
    }

    let url = format!(
        "{FEED_ENDPOINT}?s={}&region=US&lang=en-US",
        encode_component(symbol)
    );
    fetch_feed(client, &url)
}

/// CNBC's public top-news feed supplies the market-wide view.
pub fn fetch_business_news(client: &reqwest::blocking::Client) -> Vec<NewsItem> {
    let mut items = fetch_feed(client, "https://www.cnbc.com/id/10001147/device/rss/rss.html");
    for item in &mut items {
        if item.publisher == "Yahoo Finance" {
            item.publisher = "CNBC".to_owned();
        }
    }
    items
}

fn fetch_feed(client: &reqwest::blocking::Client, url: &str) -> Vec<NewsItem> {
    let response = client
        .get(url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .header(
            reqwest::header::ACCEPT,
            "application/rss+xml, application/xml;q=0.9, text/xml;q=0.9, */*;q=0.8",
        )
        .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .timeout(REQUEST_TIMEOUT)
        .send();

    let Ok(response) = response else {
        return Vec::new();
    };
    if !response.status().is_success() {
        return Vec::new();
    }
    let Ok(body) = response.text() else {
        return Vec::new();
    };
    parse_feed(&body, Utc::now())
}

/// Parse an RSS document into at most `MAX_ITEMS` usable headlines.
///
/// `now` anchors the relative-time labels so tests stay deterministic.
fn parse_feed(xml: &str, now: DateTime<Utc>) -> Vec<NewsItem> {
    let mut items = Vec::new();
    let mut pos = 0;

    while items.len() < MAX_ITEMS {
        let Some(start) = find_item_open(xml, pos) else {
            break;
        };
        let name_end = start + "<item".len();
        let Some(gt) = xml[name_end..].find('>') else {
            break;
        };
        let content_start = name_end + gt + 1;
        let Some(close) = find_ci(xml, "</item", content_start) else {
            break;
        };
        if let Some(item) = parse_item(&xml[content_start..close], now) {
            items.push(item);
        }
        pos = close + "</item".len();
    }

    items
}

/// One `<item>` block -> `NewsItem`; `None` when the title or link is missing.
fn parse_item(block: &str, now: DateTime<Utc>) -> Option<NewsItem> {
    let title = extract_tag(block, "title")
        .map(|raw| clean_text(&raw))
        .unwrap_or_default();
    let url = extract_tag(block, "link")
        .map(|raw| clean_text(&raw))
        .unwrap_or_default();
    if title.is_empty() || url.is_empty() {
        return None;
    }

    let publisher = extract_tag(block, "source")
        .map(|raw| clean_text(&raw))
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "Yahoo Finance".to_string());

    let published = extract_tag(block, "pubDate")
        .and_then(|raw| parse_pub_date(&clean_text(&raw)))
        .map(|when| relative_label(when, now))
        .unwrap_or_default();

    Some(NewsItem {
        title,
        publisher,
        published,
        url,
        image: extract_image_url(block),
    })
}

/// Position of the next real `<item` opening tag (not `<items>` etc.).
fn find_item_open(xml: &str, from: usize) -> Option<usize> {
    let mut pos = from;
    while let Some(start) = find_ci(xml, "<item", pos) {
        match xml.as_bytes().get(start + "<item".len()) {
            Some(b'>') | Some(b'/') | Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n') => {
                return Some(start);
            }
            _ => pos = start + 1,
        }
    }
    None
}

/// Case-insensitive byte search (tags are ASCII, so byte offsets stay on
/// char boundaries).
fn find_ci(haystack: &str, needle: &str, from: usize) -> Option<usize> {
    let hay = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let last = hay.len() - needle.len();
    if from > last {
        return None;
    }
    (from..=last).find(|&i| hay[i..i + needle.len()].eq_ignore_ascii_case(needle))
}

/// Inner text of the first `<tag ...>...</tag>` (attributes tolerated).
fn extract_tag(block: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}");
    let mut from = 0;

    loop {
        let start = find_ci(block, &open, from)?;
        let name_end = start + open.len();
        match block.as_bytes().get(name_end) {
            Some(b'>') | Some(b'/') | Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n') => {}
            _ => {
                from = start + 1;
                continue;
            }
        }
        let gt = block[name_end..].find('>')?;
        let content_start = name_end + gt + 1;
        let close_start = find_ci(block, &close, content_start)?;
        return Some(block[content_start..close_start].to_string());
    }
}

// ---------------------------------------------------------------------------
// Story image extraction (tolerant; the live feed usually has no images)
// ---------------------------------------------------------------------------

/// Best-effort image URL for one `<item>` block, in descending priority:
/// `media:content` / `media:thumbnail`, an image `enclosure`, then an
/// `<img src>` (or bare image link) inside the description.
fn extract_image_url(block: &str) -> Option<String> {
    media_image(block)
        .or_else(|| enclosure_image(block))
        .or_else(|| description_image(block))
}

/// `<media:content url="..." type="image/...">` or `<media:thumbnail ...>`.
/// Video/audio media are rejected by their `type`/`medium` hint.
fn media_image(block: &str) -> Option<String> {
    for tag in ["media:content", "media:thumbnail"] {
        let mut from = 0;
        while let Some((start, end)) = find_open_tag(block, tag, from) {
            let open = &block[start..end];
            let hint = attr_value(open, "type")
                .or_else(|| attr_value(open, "medium"))
                .unwrap_or_default();
            if let Some(url) = attr_value(open, "url").and_then(|u| image_candidate(&u, &hint)) {
                return Some(url);
            }
            from = end;
        }
    }
    None
}

/// `<enclosure url="..." type="image/...">` (podcast enclosures are audio
/// and get rejected by the type hint).
fn enclosure_image(block: &str) -> Option<String> {
    let mut from = 0;
    while let Some((start, end)) = find_open_tag(block, "enclosure", from) {
        let open = &block[start..end];
        let hint = attr_value(open, "type").unwrap_or_default();
        if let Some(url) = attr_value(open, "url").and_then(|u| image_candidate(&u, &hint)) {
            return Some(url);
        }
        from = end;
    }
    None
}

/// First `<img src>` in the (entity-decoded) description, else a bare URL
/// that looks like an image.
fn description_image(block: &str) -> Option<String> {
    let text = clean_text(&extract_tag(block, "description")?);

    if let Some((start, end)) = find_open_tag(&text, "img", 0) {
        if let Some(url) = attr_value(&text[start..end], "src")
            .and_then(|u| image_candidate(&u, ""))
        {
            return Some(url);
        }
    }

    text.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
        .map(|token| token.trim_end_matches(['.', ',', ')', ';']))
        .find(|token| looks_like_image_url(token))
        .map(str::to_string)
}

/// Accept an http(s) image URL. A non-empty `type_hint` (from `type` or
/// `medium`) must describe an image, so video/audio media are skipped.
fn image_candidate(url: &str, type_hint: &str) -> Option<String> {
    let url = url.trim();
    if !is_http_url(url) || url.len() > MAX_IMAGE_URL {
        return None;
    }
    let hint = type_hint.trim().to_ascii_lowercase();
    if !hint.is_empty() && !hint.starts_with("image") && hint != "thumbnail" {
        return None;
    }
    Some(url.to_string())
}

fn is_http_url(url: &str) -> bool {
    let url = url.trim();
    (url.starts_with("https://") || url.starts_with("http://")) && url.len() > "https://".len()
}

/// Path extension (query/fragment ignored) is a known image extension.
fn looks_like_image_url(url: &str) -> bool {
    if !is_http_url(url) || url.len() > MAX_IMAGE_URL {
        return false;
    }
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    [".jpg", ".jpeg", ".png", ".webp", ".gif"]
        .iter()
        .any(|ext| path.ends_with(ext))
}

/// Opening `<tag ...>` span `(start, end_after_gt)` at or after `from`.
/// Matches whole tag names only (`<item` never matches `<items`).
fn find_open_tag(block: &str, tag: &str, from: usize) -> Option<(usize, usize)> {
    let open = format!("<{tag}");
    let mut pos = from;
    while let Some(start) = find_ci(block, &open, pos) {
        let name_end = start + open.len();
        match block.as_bytes().get(name_end) {
            Some(b'>') | Some(b'/') | Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n') => {
                let gt = block[name_end..].find('>')?;
                return Some((start, name_end + gt + 1));
            }
            _ => pos = start + 1,
        }
    }
    None
}

/// Value of `attr` inside one opening tag, entity-decoded. Tolerates
/// single/double quotes and unquoted values; attribute names match
/// case-insensitively and only at an attribute boundary.
fn attr_value(tag: &str, attr: &str) -> Option<String> {
    let mut from = 0;
    while let Some(idx) = find_ci(tag, attr, from) {
        from = idx + attr.len();
        let boundary = idx == 0 || tag.as_bytes()[idx - 1].is_ascii_whitespace();
        if !boundary {
            continue;
        }
        let rest = tag[from..].trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(first) = rest.chars().next() else {
            continue;
        };
        let value = if first == '"' || first == '\'' {
            let inner = &rest[1..];
            match inner.find(first) {
                Some(end) => &inner[..end],
                None => continue,
            }
        } else {
            let end = rest
                .find(|c: char| c.is_whitespace() || c == '>')
                .unwrap_or(rest.len());
            &rest[..end]
        };
        let value = clean_text(value);
        if !value.is_empty() {
            return Some(value);
        }
    }
    None
}

/// Strip CDATA wrappers, decode entities, then trim.
fn clean_text(raw: &str) -> String {
    decode_entities(&strip_cdata(raw)).trim().to_string()
}

fn strip_cdata(input: &str) -> String {
    input.replace("<![CDATA[", "").replace("]]>", "")
}

/// Decode the common XML/HTML entities in a single pass (so `&amp;lt;`
/// becomes `&lt;`, never `<`). Unknown entities are left untouched.
fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        match decode_one_entity(tail) {
            Some((decoded, consumed)) => {
                out.push(decoded);
                rest = &tail[consumed..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Decode one entity at the start of `s` (`s[0] == '&'`), returning the
/// replacement char and how many bytes were consumed.
fn decode_one_entity(s: &str) -> Option<(char, usize)> {
    // Entity names are ASCII, but the text after `&` can be any UTF-8. Cut at
    // a character boundary: a fixed byte offset may land inside a multibyte
    // character and panic.
    let end = s
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(s.len()))
        .take_while(|i| *i <= 12)
        .last()
        .unwrap_or(0);
    let window = &s[..end];
    let semi = window.find(';')?;
    let name = &window[1..semi];

    let decoded = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{00A0}',
        _ => {
            let number = name.strip_prefix('#')?;
            let code = if let Some(hex) = number.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                number.parse::<u32>().ok()?
            };
            char::from_u32(code)?
        }
    };
    Some((decoded, semi + 1))
}

/// RFC 2822 pubDate -> UTC instant (`None` on garbage).
fn parse_pub_date(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc2822(raw.trim())
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Compact relative label anchored at `now`.
fn relative_label(published: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = now.signed_duration_since(published).num_seconds();

    if secs < 60 {
        // Includes a small clock skew into the future.
        return "Just now".to_string();
    }
    if secs < 3_600 {
        return format!("{}m ago", secs / 60);
    }
    if secs < 86_400 {
        return format!("{}h ago", secs / 3_600);
    }

    let published_date = published.date_naive();
    let now_date = now.date_naive();
    if published_date.succ_opt() == Some(now_date) {
        return "Yesterday".to_string();
    }

    let month = MONTHS[published_date.month0() as usize];
    if published_date.year() == now_date.year() {
        format!("{month} {}", published_date.day())
    } else {
        format!("{month} {}, {}", published_date.day(), published_date.year())
    }
}

/// Yahoo symbols: letters, digits, `.`, `-` and `^` (for indices).
fn is_valid_symbol(symbol: &str) -> bool {
    !symbol.is_empty()
        && symbol
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '^'))
}

/// Percent-encode everything outside the RFC 3986 unreserved set. `search.rs`
/// has an equivalent helper, but it is private to that module; keeping a local
/// copy avoids touching a file this agent does not own.
fn encode_component(input: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Deterministic placeholder tile
// ---------------------------------------------------------------------------

/// Stable palette index for a publisher. Case-insensitive FNV-1a: the same
/// publisher always gets the same muted tile color, in every run and on every
/// machine (unlike `std`'s randomized `DefaultHasher`).
pub fn tile_index(publisher: &str) -> usize {
    (fnv1a64(&publisher.trim().to_lowercase()) % TILE_PALETTE_LEN as u64) as usize
}

/// One-character glyph for the placeholder tile: the publisher's first
/// letter/digit, uppercased ("Reuters" -> "R"). "N" when there is none.
pub fn tile_initial(publisher: &str) -> String {
    publisher
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "N".to_string())
}

/// 64-bit FNV-1a. Deterministic across processes and platforms.
fn fnv1a64(input: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

// ---------------------------------------------------------------------------
// Thumbnail cache + download
// ---------------------------------------------------------------------------

/// Production cache directory for downloaded thumbnails. Uses the OS cache
/// dir (`%LOCALAPPDATA%\stocks\news-thumbs` on Windows), never the user's
/// config/watchlist directory.
pub fn default_thumb_cache_dir() -> Option<PathBuf> {
    dirs::cache_dir().map(|base| base.join("stocks").join("news-thumbs"))
}

/// On-disk thumbnail cache keyed by image URL. File names embed a timestamp
/// and the URL hash (`<ms>-<hash>.<ext>`), so lookups are by hash and eviction
/// is oldest-first; the directory is capped at `max_entries` files.
#[derive(Debug, Clone)]
pub struct ThumbCache {
    dir: PathBuf,
    max_entries: usize,
}

impl ThumbCache {
    pub fn new(dir: PathBuf) -> Self {
        Self::with_capacity(dir, MAX_CACHED_THUMBS)
    }

    pub fn with_capacity(dir: PathBuf, max_entries: usize) -> Self {
        Self {
            dir,
            max_entries: max_entries.max(1),
        }
    }

    /// Local file already cached for this URL, if any.
    pub fn cached_path(&self, url: &str) -> Option<PathBuf> {
        let hash = format!("{:016x}", fnv1a64(url.trim()));
        let entries = fs::read_dir(&self.dir).ok()?;
        entries
            .flatten()
            .filter(|entry| {
                entry_matches_url(&entry.file_name().to_string_lossy(), &hash)
                    && entry.path().is_file()
            })
            // Normally one entry per URL; after a crash two could remain, so
            // deterministically prefer the newest (largest timestamp prefix).
            .map(|entry| entry.path())
            .max_by(|a, b| a.file_name().cmp(&b.file_name()))
    }

    /// Store image bytes for `url` (rejecting non-images and oversized
    /// payloads), prune the directory to the cap, and return the file path.
    pub fn store(&self, url: &str, bytes: &[u8]) -> Option<PathBuf> {
        let ext = sniff_image_ext(bytes)?;
        if bytes.len() > MAX_THUMB_BYTES {
            return None;
        }
        fs::create_dir_all(&self.dir).ok()?;

        let hash = format!("{:016x}", fnv1a64(url.trim()));
        self.remove_for_hash(&hash);

        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let path = self.dir.join(format!("{ms:013}-{hash}.{ext}"));
        fs::write(&path, bytes).ok()?;
        self.prune();
        Some(path)
    }

    /// Drop every cached file for one URL hash (a re-download replaces the
    /// old entry instead of accumulating files).
    fn remove_for_hash(&self, hash: &str) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            if entry_matches_url(&entry.file_name().to_string_lossy(), hash) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// Drop the oldest files until at most `max_entries` remain. Best-effort:
    /// an unreadable entry is removed from consideration, not an error.
    fn prune(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut files: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                Some((name, e.path()))
            })
            .collect();
        if files.len() <= self.max_entries {
            return;
        }
        // The millisecond prefix makes lexical order chronological.
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let excess = files.len() - self.max_entries;
        for (_, path) in files.into_iter().take(excess) {
            let _ = fs::remove_file(path);
        }
    }
}

/// "<ms>-<hash>.<ext>" belongs to the URL with this hash.
fn entry_matches_url(name: &str, hash: &str) -> bool {
    name.split_once('-')
        .map(|(_, rest)| rest.starts_with(hash))
        .unwrap_or(false)
}

/// Download (or reuse) the thumbnail for `url` and return its cached path.
/// Any network/HTTP/content failure degrades to `None` (the UI keeps the
/// placeholder tile).
pub fn fetch_thumb(
    client: &reqwest::blocking::Client,
    cache: &ThumbCache,
    url: &str,
) -> Option<PathBuf> {
    if let Some(path) = cache.cached_path(url) {
        return Some(path);
    }
    if !is_http_url(url) {
        return None;
    }

    let response = client
        .get(url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .header(reqwest::header::ACCEPT, "image/*,*/*;q=0.8")
        .timeout(REQUEST_TIMEOUT)
        .send()
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    if response
        .content_length()
        .map_or(false, |len| len > MAX_THUMB_BYTES as u64)
    {
        return None;
    }
    let bytes = response.bytes().ok()?;
    cache.store(url, &bytes)
}

/// Image format from magic bytes, as a file extension Slint's path loader
/// understands (`png`/`jpg` are the decoders this build enables; others
/// degrade to the placeholder if unsupported).
pub fn sniff_image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else if bytes.starts_with(b"BM") {
        Some("bmp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 19, 16, 30, 0).unwrap()
    }

    fn offline_client() -> reqwest::blocking::Client {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_millis(1))
            .build()
            .expect("offline client")
    }

    /// Recorded-shape Yahoo RSS: entities, CDATA, source, pubDate, plus two
    /// unusable items (missing link, blank title) that must be dropped.
    const FIXTURE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>Yahoo Finance - AAPL</title>
    <link>https://finance.yahoo.com/quote/AAPL</link>
    <description>Latest headlines for AAPL</description>
    <item>
      <title>Apple shares rise on iPhone demand</title>
      <link>https://finance.yahoo.com/news/apple-shares-rise-123456.html</link>
      <guid isPermaLink="false">apple-1</guid>
      <pubDate>Sat, 19 Dec 2026 14:30:00 +0000</pubDate>
      <source url="https://finance.yahoo.com">Yahoo Finance</source>
    </item>
    <item>
      <title><![CDATA[Fed's Powell: "Rates & inflation" outlook]]></title>
      <link>https://finance.yahoo.com/news/fed-powell.html?src=rss&amp;id=2</link>
      <pubDate>Fri, 18 Dec 2026 09:00:00 GMT</pubDate>
      <source>Reuters</source>
    </item>
    <item>
      <title>  Microsoft &amp; OpenAI expand partnership &#39;deeply&#39;  </title>
      <link>https://finance.yahoo.com/news/msft-openai.html</link>
      <pubDate>Tue, 15 Dec 2026 10:00:00 +0000</pubDate>
    </item>
    <item>
      <title>No link here</title>
      <pubDate>Sat, 19 Dec 2026 15:00:00 +0000</pubDate>
    </item>
    <item>
      <title>   </title>
      <link>https://finance.yahoo.com/news/blank-title.html</link>
    </item>
  </channel>
</rss>"#;

    #[test]
    fn parses_realistic_feed() {
        let items = parse_feed(FIXTURE, fixed_now());
        assert_eq!(items.len(), 3, "malformed entries must be dropped");

        assert_eq!(items[0].title, "Apple shares rise on iPhone demand");
        assert_eq!(items[0].publisher, "Yahoo Finance");
        assert_eq!(items[0].published, "2h ago");
        assert_eq!(
            items[0].url,
            "https://finance.yahoo.com/news/apple-shares-rise-123456.html"
        );

        assert_eq!(items[1].title, "Fed's Powell: \"Rates & inflation\" outlook");
        assert_eq!(items[1].publisher, "Reuters");
        assert_eq!(items[1].published, "Yesterday");
        assert_eq!(
            items[1].url,
            "https://finance.yahoo.com/news/fed-powell.html?src=rss&id=2"
        );

        assert_eq!(
            items[2].title,
            "Microsoft & OpenAI expand partnership 'deeply'"
        );
        assert_eq!(items[2].publisher, "Yahoo Finance", "absent source default");
        assert_eq!(items[2].published, "Dec 15");
    }

    #[test]
    fn empty_rss_yields_no_items() {
        let xml = r#"<rss version="2.0"><channel><title>Yahoo Finance</title></channel></rss>"#;
        assert!(parse_feed(xml, fixed_now()).is_empty());
        assert!(parse_feed("", fixed_now()).is_empty());
    }

    #[test]
    fn skips_malformed_items() {
        let xml = r#"<rss><channel>
            <item><title>Good</title><link>https://example.com/a</link></item>
            <item><title>No link</title></item>
            <item><link>https://example.com/b</link></item>
            <item><title></title><link>https://example.com/c</link></item>
            <item><title>Bad date ok</title><link>https://example.com/d</link><pubDate>not a date</pubDate></item>
        </channel></rss>"#;
        let items = parse_feed(xml, fixed_now());
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Good");
        assert_eq!(items[0].published, "", "missing pubDate -> empty label");
        assert_eq!(items[1].title, "Bad date ok");
        assert_eq!(items[1].published, "", "unparseable pubDate -> empty label");
    }

    #[test]
    fn caps_at_five_items() {
        let mut xml = String::from("<rss><channel>");
        for i in 0..7 {
            xml.push_str(&format!(
                "<item><title>Headline {i}</title><link>https://example.com/{i}</link></item>"
            ));
        }
        xml.push_str("</channel></rss>");

        let items = parse_feed(&xml, fixed_now());
        assert_eq!(items.len(), MAX_ITEMS);
        assert_eq!(items[0].title, "Headline 0");
        assert_eq!(items[4].title, "Headline 4");
    }

    #[test]
    fn decodes_xml_entities() {
        assert_eq!(
            decode_entities("a &amp; b &lt;tag&gt; &quot;q&quot; &#39;s&#39; &apos;t&apos;"),
            "a & b <tag> \"q\" 's' 't'"
        );
        assert_eq!(decode_entities("x&nbsp;y"), "x\u{00A0}y");
        assert_eq!(decode_entities("&#x27;hex&#x27;"), "'hex'");
        // Single pass: no double decoding.
        assert_eq!(decode_entities("&amp;lt;"), "&lt;");
        // Unknown or malformed entities are preserved verbatim.
        assert_eq!(decode_entities("AT&T 100% &unknown; &#xZZ;"), "AT&T 100% &unknown; &#xZZ;");
        assert_eq!(decode_entities("plain"), "plain");
    }

    #[test]
    fn entity_decode_does_not_split_a_multibyte_character() {
        // Byte 12 falls inside the 2-byte 'é' (at 11..13): must not panic.
        assert_eq!(decode_one_entity("&abcdefghijé;"), None);
        assert_eq!(decode_entities("&abcdefghijé; tail"), "&abcdefghijé; tail");
        // Ordinary entities still decode from the boundary-safe prefix.
        assert_eq!(decode_one_entity("&amp;rest"), Some(('&', 5)));
        assert_eq!(decode_one_entity("&nbsp;"), Some(('\u{00A0}', 6)));
    }

    #[test]
    fn strips_cdata_and_trims() {
        assert_eq!(clean_text("<![CDATA[a & b]]>"), "a & b");
        assert_eq!(clean_text("  plain text  "), "plain text");
        assert_eq!(clean_text("<![CDATA[ spaced ]]>"), "spaced");
    }

    #[test]
    fn relative_labels_at_fixed_instants() {
        let now = fixed_now();
        let at = |stamp: &str| {
            relative_label(
                DateTime::parse_from_rfc2822(stamp)
                    .expect("stamp")
                    .with_timezone(&Utc),
                now,
            )
        };

        assert_eq!(at("Sat, 19 Dec 2026 16:29:40 +0000"), "Just now");
        assert_eq!(at("Sat, 19 Dec 2026 16:25:00 +0000"), "5m ago");
        assert_eq!(at("Sat, 19 Dec 2026 13:30:00 +0000"), "3h ago");
        assert_eq!(at("Fri, 18 Dec 2026 12:00:00 +0000"), "Yesterday");
        assert_eq!(at("Tue, 15 Dec 2026 10:00:00 +0000"), "Dec 15");
        assert_eq!(at("Thu, 18 Dec 2025 10:00:00 +0000"), "Dec 18, 2025");
        // Future timestamps do not produce negative labels.
        assert_eq!(at("Sat, 19 Dec 2026 16:35:00 +0000"), "Just now");
    }

    #[test]
    fn parses_rfc2822_pub_dates() {
        assert!(parse_pub_date("Sat, 19 Dec 2026 14:30:00 +0000").is_some());
        assert!(
            parse_pub_date("Fri, 18 Dec 2026 09:00:00 GMT").is_some(),
            "obsolete GMT zone must parse"
        );
        assert!(parse_pub_date("  Sat, 19 Dec 2026 14:30:00 -0500  ").is_some());
        assert!(parse_pub_date("not a date").is_none());
        assert!(parse_pub_date("").is_none());
    }

    #[test]
    fn validates_and_encodes_symbols() {
        for symbol in ["AAPL", "^GSPC", "BRK-B", "BF.B", "SPY", "0700.HK"] {
            assert!(is_valid_symbol(symbol), "{symbol} should be valid");
        }
        for symbol in ["", "AAP L", "BRK/B", "a;b", "AAPL\r\nX", "AAP$"] {
            assert!(!is_valid_symbol(symbol), "{symbol:?} should be invalid");
        }
        assert_eq!(encode_component("AAPL"), "AAPL");
        assert_eq!(encode_component("^GSPC"), "%5EGSPC");
        assert_eq!(encode_component("BRK-B"), "BRK-B");
    }

    #[test]
    fn tag_scan_ignores_longer_names() {
        let xml = r#"<rss><channel><items><item><title>T</title><link>https://example.com/x</link></item></items></channel></rss>"#;
        let items = parse_feed(xml, fixed_now());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "T");

        let decoy = "<titlex>bad</titlex><title>good</title>";
        assert_eq!(extract_tag(decoy, "title").as_deref(), Some("good"));
    }

    #[test]
    fn invalid_symbol_makes_no_request() {
        // The client would time out almost instantly if a request were sent;
        // these symbols must all short-circuit before touching the network.
        let client = offline_client();
        for symbol in ["", "   ", "AAP L", "AAP;L", "BRK/B", "aapl\r\nX"] {
            assert!(
                fetch_news(&client, symbol).is_empty(),
                "symbol {symbol:?} must not be fetched"
            );
        }
    }

    // -----------------------------------------------------------------
    // Story images
    // -----------------------------------------------------------------

    /// Mixed feed exercising every image shape plus two non-images.
    const IMAGE_FIXTURE: &str = r#"<rss><channel>
        <item>
            <title>Media content</title>
            <link>https://example.com/1</link>
            <media:content url="https://img.example.com/a.jpg?w=640&amp;h=360" type="image/jpeg" width="640"/>
        </item>
        <item>
            <title>Enclosure</title>
            <link>https://example.com/2</link>
            <enclosure url="https://img.example.com/b.png" length="1234" type="image/png"/>
        </item>
        <item>
            <title>Description image</title>
            <link>https://example.com/3</link>
            <description><![CDATA[<p>Story</p><img src="https://img.example.com/c.webp" /></description>
        </item>
        <item>
            <title>Thumbnail</title>
            <link>https://example.com/4</link>
            <media:thumbnail url="https://img.example.com/d.jpg"/>
        </item>
        <item>
            <title>Video only</title>
            <link>https://example.com/5</link>
            <media:content url="https://video.example.com/v.mp4" type="video/mp4"/>
            <enclosure url="https://video.example.com/v.mp4" type="audio/mpeg"/>
        </item>
        <item>
            <title>Plain</title>
            <link>https://example.com/6</link>
            <description>No image here, just text.</description>
        </item>
    </channel></rss>"#;

    #[test]
    fn parses_images_when_feed_provides_them() {
        // The fixture has six items; parse_feed keeps the first five.
        let items = parse_feed(IMAGE_FIXTURE, fixed_now());
        assert_eq!(items.len(), 5);

        assert_eq!(
            items[0].image.as_deref(),
            Some("https://img.example.com/a.jpg?w=640&h=360"),
            "media:content URL is entity-decoded"
        );
        assert_eq!(
            items[1].image.as_deref(),
            Some("https://img.example.com/b.png"),
            "image enclosure"
        );
        assert_eq!(
            items[2].image.as_deref(),
            Some("https://img.example.com/c.webp"),
            "<img src> inside CDATA description"
        );
        assert_eq!(
            items[3].image.as_deref(),
            Some("https://img.example.com/d.jpg"),
            "media:thumbnail"
        );
        assert_eq!(items[4].image, None, "video/audio media is not an image");

        let plain = r#"<rss><channel><item><title>Plain</title>
            <link>https://example.com/6</link>
            <description>No image here, just text.</description></item></channel></rss>"#;
        let items = parse_feed(plain, fixed_now());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].image, None, "text-only item");
    }

    #[test]
    fn live_shaped_feed_has_no_item_images() {
        // The recorded FIXTURE mirrors the live Yahoo feed: no media tags.
        let items = parse_feed(FIXTURE, fixed_now());
        assert!(items.iter().all(|item| item.image.is_none()));
    }

    #[test]
    fn image_url_must_be_http_and_reasonable() {
        assert_eq!(
            image_candidate("https://img.example.com/a.jpg", ""),
            Some("https://img.example.com/a.jpg".to_string())
        );
        assert_eq!(image_candidate("ftp://example.com/a.jpg", ""), None);
        assert_eq!(image_candidate("javascript:alert(1)", ""), None);
        assert_eq!(image_candidate("", ""), None);
        assert_eq!(
            image_candidate("https://img.example.com/a.jpg", "video/mp4"),
            None,
            "non-image type hint rejects the URL"
        );
        let long = format!("https://example.com/{}", "a".repeat(MAX_IMAGE_URL));
        assert_eq!(image_candidate(&long, ""), None);
    }

    #[test]
    fn attribute_parsing_handles_quotes_and_entities() {
        assert_eq!(
            attr_value(r#"<media:content url='https://x/a.jpg?x=1&amp;y=2' type="image/jpeg">"#, "url"),
            Some("https://x/a.jpg?x=1&y=2".to_string())
        );
        assert_eq!(
            attr_value("<enclosure url=https://x/b.png type=image/png>", "url"),
            Some("https://x/b.png".to_string()),
            "unquoted value"
        );
        assert_eq!(attr_value("<media:content type=\"image/jpeg\">", "url"), None);
        // A substring inside another attribute is not an attribute match.
        assert_eq!(
            attr_value(r#"<x data-url="https://nope/a.jpg">"#, "url"),
            None
        );
    }

    // -----------------------------------------------------------------
    // Placeholder tile
    // -----------------------------------------------------------------

    #[test]
    fn tile_palette_is_deterministic() {
        assert_eq!(tile_index("Reuters"), tile_index("Reuters"));
        assert_eq!(
            tile_index("Reuters"),
            tile_index("  reuters "),
            "case and surrounding whitespace are ignored"
        );
        for name in ["", "Yahoo Finance", "Bloomberg", "Barron's", "Apple News"] {
            assert!(tile_index(name) < TILE_PALETTE_LEN);
            assert_eq!(tile_index(name), tile_index(name), "{name} is stable");
        }
        // The hash spreads known publishers over several tile colors.
        let mut seen: Vec<usize> = [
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
        .map(|name| tile_index(name))
        .collect();
        seen.sort_unstable();
        seen.dedup();
        assert!(seen.len() >= 3, "expected spread, got {seen:?}");
    }

    #[test]
    fn tile_initials_are_uppercased_letters() {
        assert_eq!(tile_initial("Reuters"), "R");
        assert_eq!(tile_initial("  yahoo Finance"), "Y");
        assert_eq!(tile_initial("247wallst"), "2");
        assert_eq!(tile_initial(""), "N");
        assert_eq!(tile_initial("· ·"), "N");
    }

    // -----------------------------------------------------------------
    // Thumbnail cache
    // -----------------------------------------------------------------

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "stocks-news-test-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            TempDir { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    const PNG_STUB: &[u8] = b"\x89PNG\r\n\x1a\nnot-a-real-png-but-sniffable";
    const JPEG_STUB: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3, 4];

    #[test]
    fn thumb_cache_round_trip_and_hit() {
        let dir = TempDir::new("roundtrip");
        let cache = ThumbCache::new(dir.path.clone());
        let url = "https://img.example.com/a.jpg";

        assert_eq!(cache.cached_path(url), None);
        let path = cache.store(url, PNG_STUB).expect("stored");
        assert!(path.exists());
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("png"));
        assert_eq!(cache.cached_path(url), Some(path));
        assert_eq!(cache.cached_path("https://img.example.com/other.jpg"), None);

        // store replaces the previous entry for the same URL.
        let again = cache.store(url, JPEG_STUB).expect("stored again");
        assert_eq!(cache.cached_path(url), Some(again), "newest entry wins");
    }

    #[test]
    fn thumb_cache_rejects_non_images() {
        let dir = TempDir::new("reject");
        let cache = ThumbCache::new(dir.path.clone());
        assert_eq!(cache.store("https://x/a.jpg", b"<html>not an image</html>"), None);
        assert_eq!(cache.store("https://x/b.jpg", b""), None);
        assert_eq!(cache.cached_path("https://x/a.jpg"), None);
        assert!(
            fs::read_dir(&dir.path).unwrap().next().is_none(),
            "nothing written for rejected payloads"
        );
    }

    #[test]
    fn thumb_cache_caps_entries_oldest_first() {
        let dir = TempDir::new("cap");
        let cache = ThumbCache::with_capacity(dir.path.clone(), 2);

        // Pre-seed three older entries with explicit (sortable) timestamps.
        for (i, ms) in ["0000000000001", "0000000000002", "0000000000003"]
            .iter()
            .enumerate()
        {
            fs::write(
                dir.path.join(format!("{ms}-{:016x}.png", i + 1)),
                PNG_STUB,
            )
            .unwrap();
        }
        assert_eq!(fs::read_dir(&dir.path).unwrap().count(), 3);

        let url = "https://img.example.com/new.png";
        cache.store(url, PNG_STUB).expect("stored");
        let names: Vec<String> = fs::read_dir(&dir.path)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "cap enforced: {names:?}");
        assert!(
            !names.iter().any(|n| n.starts_with("0000000000001-")),
            "oldest entry evicted: {names:?}"
        );
        assert!(cache.cached_path(url).is_some(), "new entry kept");
    }

    #[test]
    fn sniff_image_formats() {
        assert_eq!(sniff_image_ext(PNG_STUB), Some("png"));
        assert_eq!(sniff_image_ext(JPEG_STUB), Some("jpg"));
        assert_eq!(sniff_image_ext(b"GIF89a..."), Some("gif"));
        assert_eq!(sniff_image_ext(b"RIFF1234WEBP...."), Some("webp"));
        assert_eq!(sniff_image_ext(b"BM1234"), Some("bmp"));
        assert_eq!(sniff_image_ext(b"<html>"), None);
        assert_eq!(sniff_image_ext(b""), None);
    }

    #[test]
    fn fetch_thumb_offline_bad_url_is_none() {
        let dir = TempDir::new("offline");
        let cache = ThumbCache::new(dir.path.clone());
        let client = offline_client();
        for url in ["", "not a url", "ftp://example.com/a.jpg"] {
            assert_eq!(fetch_thumb(&client, &cache, url), None);
        }
        assert_eq!(cache.cached_path("ftp://example.com/a.jpg"), None);
    }
}
