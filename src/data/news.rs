//! NEWS DATA (per-symbol headlines). Owned file: do not edit any other file.
//!
//! Contract (orchestrator-fixed):
//!   pub struct NewsItem { title, publisher, published, url }
//!   pub fn fetch_news(client: &reqwest::blocking::Client, symbol: &str, company: Option<&str>) -> Vec<NewsItem>;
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
//! keyed by URL; `fetch_thumb` downloads through it.
//!
//! Failures (bad symbol, HTTP error, timeout, garbage body) degrade to an
//! empty `Vec` — this module never panics on network input.
//!
//! NOTE: `src/data/mod.rs` does not declare `pub mod news;` yet (that file is
//! orchestrator-owned); the module is otherwise self-contained.

use chrono::{DateTime, Datelike, Utc};
use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read};
use std::net::{IpAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Browser-like User-Agent: Yahoo's public endpoints reject/limit the
/// default reqwest agent (same rationale as `search.rs`).
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
     AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const FEED_ENDPOINT: &str = "https://feeds.finance.yahoo.com/rss/2.0/headline";

/// Headlines kept per feed. The RSS snapshots are finite (Yahoo ticker
/// feeds carry ~20 items, CNBC carries 30) and have no pagination, so keep
/// everything available up to this cap; the grid scrolls through older
/// stories instead of ending after the first few.
const MAX_ITEMS: usize = 30;

/// Short request budget so a dead feed never stalls the UI for long.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

/// Request budget for article metadata and source artwork downloads.
const THUMB_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

/// Longest image URL kept from the feed (defensive against garbage input).
const MAX_IMAGE_URL: usize = 2048;

/// Largest thumbnail download cached on disk (2 MiB). Yahoo thumbnails are
/// tens of KB; anything bigger is not a thumbnail.
pub const MAX_THUMB_BYTES: usize = 2 * 1024 * 1024;

/// Normalized cached artwork is tiny (128x128 JPEG is a few KB); anything
/// larger than this is rejected so the UI never decodes a full-size original.
pub const MAX_NORMALIZED_BYTES: usize = 256 * 1024;

/// Streaming byte cap for a source image (before it is downscaled to 160px).
pub const MAX_SOURCE_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// Streaming byte cap for article HTML; reading also stops after `</head>`
/// is found, so the 1-2 MB Yahoo pages are not read to the end.
pub const MAX_ARTICLE_BYTES: usize = 1536 * 1024;

/// Artwork is normalized to this square size (center-cropped) before caching.
/// Display sizes are 96–140px, so 128px keeps decoded memory ~36% lower
/// than 160px with at most a slight upscale in the 1-column layout.
pub const THUMB_SIZE: u32 = 128;

/// Decoded source pixel cap (4 MP, roughly 16 MB as RGBA) and strict
/// per-axis cap handed to the image decoder before allocating anything.
pub const MAX_DECODED_PIXELS: u64 = 4_000_000;
pub const MAX_SOURCE_DIMENSION: u32 = 8192;

/// Tiny images at or below these dimensions are site icons/logos, not
/// article artwork.
const MIN_ARTWORK_DIMENSION: u32 = 48;

/// Redirect hops allowed for metadata/artwork fetches.
const MAX_REDIRECTS: usize = 5;

/// How many cached thumbnail files are kept on disk before the oldest are
/// evicted (160 px artwork is only ~5-12 KB each).
pub const MAX_CACHED_THUMBS: usize = 160;

/// Number of muted colors in the placeholder tile palette.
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
/// Returns at most `MAX_ITEMS` items. An invalid symbol (anything outside
/// `[A-Za-z0-9.^-]`) short-circuits to an empty `Vec` without a request; any
/// network/HTTP/parse failure also degrades to an empty `Vec`.
pub fn fetch_news(
    client: &reqwest::blocking::Client,
    symbol: &str,
    company: Option<&str>,
) -> Vec<NewsItem> {
    let symbol = symbol.trim();
    if !is_valid_symbol(symbol) {
        return Vec::new();
    }

    let url = format!(
        "{FEED_ENDPOINT}?s={}&region=US&lang=en-US",
        encode_component(symbol)
    );
    let needles = relevance_needles(symbol, company);
    fetch_feed(client, &url, &needles)
}

/// CNBC's public top-news feed supplies the market-wide view.
pub fn fetch_business_news(client: &reqwest::blocking::Client) -> Vec<NewsItem> {
    let mut items = fetch_feed(
        client,
        "https://www.cnbc.com/id/10001147/device/rss/rss.html",
        &[],
    );
    for item in &mut items {
        if item.publisher == "Yahoo Finance" {
            item.publisher = "CNBC".to_owned();
        }
    }
    items
}

fn fetch_feed(client: &reqwest::blocking::Client, url: &str, needles: &[String]) -> Vec<NewsItem> {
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
    parse_feed_ranked(&body, Utc::now(), needles)
}

/// Parse an RSS document into at most `MAX_ITEMS` usable headlines.
///
/// `now` anchors the relative-time labels so tests stay deterministic.
#[cfg(test)]
fn parse_feed(xml: &str, now: DateTime<Utc>) -> Vec<NewsItem> {
    parse_feed_ranked(xml, now, &[])
}

/// Parse a feed, then order it for display. Yahoo's per-symbol RSS is
/// relevance-ordered, not chronological: a mostly-relevant block comes
/// first, then sector/market filler whose dates jump around. When at
/// least five items actually mention the symbol/company, drop the filler
/// tier; either way, sort newest-first within what remains (stable for
/// dateless items) so scrolling never sees dates jump backwards.
fn parse_feed_ranked(xml: &str, now: DateTime<Utc>, needles: &[String]) -> Vec<NewsItem> {
    struct Entry {
        item: NewsItem,
        when: Option<DateTime<Utc>>,
        haystack: String,
    }

    let mut entries: Vec<Entry> = Vec::new();
    let mut pos = 0;
    while let Some(start) = find_item_open(xml, pos) {
        let name_end = start + "<item".len();
        let Some(gt) = xml[name_end..].find('>') else {
            break;
        };
        let content_start = name_end + gt + 1;
        let Some(close) = find_ci(xml, "</item", content_start) else {
            break;
        };
        let block = &xml[content_start..close];
        if let Some((item, when)) = parse_item(block, now) {
            let description = extract_tag(block, "description")
                .map(|raw| clean_text(&raw))
                .unwrap_or_default();
            let haystack = format!("{} {}", item.title, description).to_lowercase();
            entries.push(Entry {
                item,
                when,
                haystack,
            });
        }
        pos = close + "</item".len();
    }

    if !needles.is_empty() {
        let relevant = entries
            .iter()
            .filter(|entry| needles.iter().any(|needle| entry.haystack.contains(needle)))
            .count();
        if relevant >= 5 {
            entries.retain(|entry| {
                needles
                    .iter()
                    .any(|needle| entry.haystack.contains(needle))
            });
        }
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.when));
    entries.truncate(MAX_ITEMS);
    entries.into_iter().map(|entry| entry.item).collect()
}

/// Lowercase needles identifying stories about one symbol: its ticker core
/// (leading `^` and trailing `=X` stripped, first alphanumeric run) and the
/// company name's first word (e.g. "Apple" for AAPL when the ticker itself
/// is rarely spelled out).
fn relevance_needles(symbol: &str, company: Option<&str>) -> Vec<String> {
    let mut needles: Vec<String> = Vec::new();
    let mut push = |needle: String| {
        if needle.len() >= 2 && !needles.contains(&needle) {
            needles.push(needle);
        }
    };
    let trimmed = symbol.trim().trim_start_matches('^');
    let core = trimmed
        .strip_suffix("=X")
        .or_else(|| trimmed.strip_suffix("=x"))
        .unwrap_or(trimmed);
    if let Some(first) = core
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|part| !part.is_empty())
    {
        push(first.to_lowercase());
    }
    if let Some(name) = company {
        if let Some(first) = name
            .split(|c: char| !c.is_ascii_alphabetic())
            .find(|part| part.len() >= 3)
        {
            push(first.to_lowercase());
        }
    }
    needles
}

/// One `<item>` block -> `NewsItem`; `None` when the title or link is missing.
fn parse_item(block: &str, now: DateTime<Utc>) -> Option<(NewsItem, Option<DateTime<Utc>>)> {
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

    let when = extract_tag(block, "pubDate")
        .and_then(|raw| parse_pub_date(&clean_text(&raw)));
    let published = when
        .map(|when| relative_label(when, now))
        .unwrap_or_default();

    Some((
        NewsItem {
            title,
            publisher,
            published,
            url,
            image: extract_image_url(block),
        },
        when,
    ))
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
/// Generic site logos/placeholders and non-raster (SVG/ICO) URLs are
/// rejected up front so they never reach the artwork worker.
fn image_candidate(url: &str, type_hint: &str) -> Option<String> {
    let url = url.trim();
    if !is_http_url(url) || url.len() > MAX_IMAGE_URL {
        return None;
    }
    let hint = type_hint.trim().to_ascii_lowercase();
    if !hint.is_empty() && !hint.starts_with("image") && hint != "thumbnail" {
        return None;
    }
    if is_generic_image_url(url) || has_non_raster_extension(url) {
        return None;
    }
    Some(url.to_string())
}

/// URL is a usable story artwork candidate: http(s), bounded length, not a
/// generic logo/placeholder and not SVG/ICO.
pub fn is_usable_image_url(url: &str) -> bool {
    image_candidate(url, "").is_some()
}

/// URL looks like a site logo/placeholder rather than story artwork (for
/// example Yahoo's `yahoo_default_logo` that one sampled item returned).
pub fn is_generic_image_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let path = lower.split(['?', '#']).next().unwrap_or(&lower);
    let file = path.rsplit('/').next().unwrap_or(path);
    const PLACEHOLDER_TOKENS: [&str; 14] = [
        "default_logo",
        "default-logo",
        "defaultlogo",
        "yahoo_default",
        "yahoo-default",
        "generic_logo",
        "generic-logo",
        "logo_placeholder",
        "logo-placeholder",
        "placeholder",
        "blank.gif",
        "spacer.gif",
        "transparent.gif",
        "1x1.",
    ];
    if PLACEHOLDER_TOKENS.iter().any(|token| path.contains(token)) {
        return true;
    }
    if path.contains("/favicon") || file.starts_with("favicon") || file == "pixel.gif" {
        return true;
    }
    matches!(
        file,
        "logo.png" | "logo.jpg" | "logo.jpeg" | "logo.webp" | "logo.gif" | "logo.svg" | "site-logo.png"
    ) || file.starts_with("site-logo.")
}

fn has_non_raster_extension(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let path = lower.split(['?', '#']).next().unwrap_or(&lower);
    path.ends_with(".svg") || path.ends_with(".ico") || path.ends_with(".cur")
}

/// Rewrite known image CDNs to a small square variant so the app downloads
/// 5-10 KB instead of a 1 MB original. CNBC's CDN honors
/// `?w=160&h=160&resize=cover`; other hosts keep their URL (Yahoo's signed
/// URLs reject width rewriting and are downscaled locally instead).
pub fn preferred_image_url(url: &str) -> String {
    let trimmed = url.trim();
    let Ok(mut parsed) = reqwest::Url::parse(trimmed) else {
        return trimmed.to_string();
    };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let is_cnbc = host == "cnbc.com"
        || host.ends_with(".cnbc.com")
        || host == "cnbcfm.com"
        || host.ends_with(".cnbcfm.com");
    if !is_cnbc {
        return trimmed.to_string();
    }
    let query = parsed.query().unwrap_or("").to_string();
    let mut kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            if pair.is_empty() {
                return false;
            }
            let key = pair.split('=').next().unwrap_or("").to_ascii_lowercase();
            !matches!(key.as_str(), "w" | "h" | "resize")
        })
        .collect();
    kept.push("w=160");
    kept.push("h=160");
    kept.push("resize=cover");
    parsed.set_query(Some(&kept.join("&")));
    parsed.to_string()
}

/// Whether a URL is safe to fetch from a background worker: http(s), no
/// credentials, standard web port, and a public (non-loopback/private,
/// non-intranet) host. Applied to article URLs, image URLs and every redirect
/// target.
pub fn is_safe_public_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    if !matches!(parsed.port(), None | Some(80) | Some(443)) {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host
        .trim_end_matches('.')
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return is_public_ip(ip);
    }
    let is_local_name = host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".lan")
        || host.ends_with(".home.arpa")
        || !host.contains('.');
    !is_local_name
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (64..128).contains(&o[1]))
                || (o[0] == 198 && matches!(o[1], 18 | 19))
                || o[0] >= 240)
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            let seg = v6.segments();
            if (seg[0] & 0xfe00) == 0xfc00 || (seg[0] & 0xffc0) == 0xfe80 {
                return false;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            (seg[0] & 0xe000) == 0x2000
        }
    }
}

fn redirect_target_allowed(previous_hops: usize, target: &str) -> bool {
    previous_hops < MAX_REDIRECTS && is_safe_public_url(target)
}

/// Redirect policy shared by article metadata and artwork requests: follow
/// only a few hops, and never to a non-public host, non-http(s) scheme or
/// non-standard port.
pub fn safe_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if redirect_target_allowed(attempt.previous().len(), attempt.url().as_str()) {
            attempt.follow()
        } else {
            attempt.error("redirect count exceeded or target is not a public http(s) URL")
        }
    })
}

struct PublicDns;

impl reqwest::dns::Resolve for PublicDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            // Supply the validated addresses directly to the connector; a
            // separate DNS preflight would let the connection resolve again.
            let addresses = (name.as_str(), 0)
                .to_socket_addrs()?
                .filter(|address| is_public_ip(address.ip()))
                .collect::<Vec<_>>();
            if addresses.is_empty() {
                return Err(std::io::Error::other("no public article address").into());
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The thumbnail worker is the only caller. Fail closed if its client can't
/// be constructed, and resolve destinations locally even if a proxy is set.
pub fn default_thumb_client() -> Result<reqwest::blocking::Client, reqwest::Error> {
    reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(4))
        .timeout(THUMB_REQUEST_TIMEOUT)
        .redirect(safe_redirect_policy())
        .no_proxy()
        .dns_resolver(Arc::new(PublicDns))
        .build()
}

// ---------------------------------------------------------------------------
// Article metadata (og:image / twitter:image) + artwork normalization
// ---------------------------------------------------------------------------

/// Parse `og:image` / `twitter:image` from HTML and resolve it against
/// `base_url`. Generic logos/placeholders and unsupported formats are
/// skipped; the first usable candidate wins and known CDNs are rewritten to a
/// small square variant. Retain a second distinct candidate if the first
/// image is unavailable or cannot be decoded.
fn parse_article_image_urls(html: &str, base_url: &str) -> Vec<String> {
    let mut candidates: Vec<(u8, String)> = Vec::new();
    let mut from = 0;
    let mut scanned = 0usize;
    while let Some((start, end)) = find_open_tag(html, "meta", from) {
        let tag = &html[start..end];
        let key = attr_value(tag, "property")
            .or_else(|| attr_value(tag, "name"))
            .or_else(|| attr_value(tag, "itemprop"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let priority = match key.as_str() {
            "og:image" | "og:image:url" | "og:image:secure_url" => Some(0u8),
            "twitter:image" | "twitter:image:src" => Some(1),
            _ => None,
        };
        if let Some(priority) = priority {
            if let Some(content) = attr_value(tag, "content") {
                candidates.push((priority, content));
            }
        }
        from = end;
        scanned += 1;
        if scanned >= 512 {
            break;
        }
    }
    candidates.sort_by_key(|(priority, _)| *priority);
    let base = reqwest::Url::parse(base_url.trim()).ok();
    let mut urls = Vec::new();
    for (_, content) in candidates {
        let Some(resolved) = resolve_image_reference(&content, base.as_ref()) else {
            continue;
        };
        if is_usable_image_url(&resolved) {
            let url = preferred_image_url(&resolved);
            if !urls.contains(&url) {
                urls.push(url);
                if urls.len() == 2 {
                    break;
                }
            }
        }
    }
    urls
}

#[cfg(test)]
fn parse_article_image_url(html: &str, base_url: &str) -> Option<String> {
    parse_article_image_urls(html, base_url).into_iter().next()
}


fn resolve_image_reference(content: &str, base: Option<&reqwest::Url>) -> Option<String> {
    let content = content.trim();
    if content.is_empty() {
        return None;
    }
    let joined = if content.starts_with("//") {
        format!("https:{content}")
    } else if is_http_url(content) {
        content.to_string()
    } else {
        base?.join(content).ok()?.to_string()
    };
    let trimmed = joined.trim();
    if is_http_url(trimmed) && trimmed.len() <= MAX_IMAGE_URL {
        Some(trimmed.to_string())
    } else {
        None
    }
}

/// Article metadata gathered from the single existing head fetch: artwork
/// candidates plus a real author/byline when the page advertises one.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArticleMetadata {
    pub image_urls: Vec<String>,
    pub author: Option<String>,
}

/// Read publisher-provided artwork candidates and byline metadata after
/// feed-native options fail. Uses the same single head request; never issues a
/// second request and never invents an author when the page has none.
pub fn article_metadata(client: &reqwest::blocking::Client, article_url: &str) -> ArticleMetadata {
    let article_url = article_url.trim();
    if !is_safe_public_url(article_url) {
        return ArticleMetadata::default();
    }
    fetch_article_head(client, article_url).map_or_else(ArticleMetadata::default, |(html, final_url)| {
        ArticleMetadata {
            image_urls: parse_article_image_urls(&html, final_url.as_str()),
            author: parse_article_author(&html),
        }
    })
}

/// Extract a genuine byline from standard `meta` tags already present in the
/// article head (`name="author"`, `property="article:author"`). URLs, handles
/// and implausibly long values are rejected so no invented text reaches UI.
fn parse_article_author(html: &str) -> Option<String> {
    const KEYS: [&str; 5] = [
        "author",
        "article:author",
        "og:article:author",
        "parsely-author",
        "sailthru.author",
    ];
    let mut from = 0;
    let mut scanned = 0usize;
    while let Some((start, end)) = find_open_tag(html, "meta", from) {
        let tag = &html[start..end];
        let key = attr_value(tag, "property")
            .or_else(|| attr_value(tag, "name"))
            .or_else(|| attr_value(tag, "itemprop"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if KEYS.contains(&key.as_str()) {
            if let Some(content) = attr_value(tag, "content") {
                if let Some(author) = clean_author(&content) {
                    return Some(author);
                }
            }
        }
        from = end;
        scanned += 1;
        if scanned >= 512 {
            break;
        }
    }
    None
}

/// Normalize a candidate author value; reject URLs, social handles and
/// unreasonably long strings.
fn clean_author(raw: &str) -> Option<String> {
    let decoded = clean_text(&raw.replace('\u{00a0}', " "));
    let collapsed = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    let author = collapsed.trim().trim_start_matches("by ").trim();
    if author.is_empty()
        || author.len() > 80
        || author.starts_with('@')
        || author.starts_with("http://")
        || author.starts_with("https://")
        || author.contains("://")
        || author.contains('\n')
        || author.contains('<')
        || author.contains('>')
    {
        return None;
    }
    Some(author.to_owned())
}

const HEAD_END_TAG: &[u8] = b"</head>";

/// Read at most `MAX_ARTICLE_BYTES` of the article, stopping early once
/// `</head>` has been read. A read error still returns the partial head.
fn read_article_head<R: Read>(reader: &mut R, deadline: Instant) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    while bytes.len() < MAX_ARTICLE_BYTES {
        if Instant::now() >= deadline {
            break;
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        let remaining = MAX_ARTICLE_BYTES - bytes.len();
        let scan_from = bytes.len().saturating_sub(HEAD_END_TAG.len() - 1);
        bytes.extend_from_slice(&buf[..n.min(remaining)]);
        if contains_ascii_ci(&bytes[scan_from..], HEAD_END_TAG) {
            break;
        }
    }
    bytes
}

/// Stream at most `MAX_ARTICLE_BYTES` of the article, stopping early once
/// `</head>` has been read. A read error still returns the partial head.
fn fetch_article_head(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Option<(String, reqwest::Url)> {
    let mut response = client
        .get(url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .header(
            reqwest::header::ACCEPT,
            "text/html,application/xhtml+xml;q=0.9,*/*;q=0.5",
        )
        .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .timeout(THUMB_REQUEST_TIMEOUT)
        .send()
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let deadline = Instant::now() + THUMB_REQUEST_TIMEOUT;
    let bytes = read_article_head(&mut response, deadline);
    if bytes.is_empty() {
        return None;
    }
    Some((String::from_utf8_lossy(&bytes).into_owned(), response.url().clone()))
}

fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

/// Stream one source image with a hard byte cap and deadline.
fn download_image_bounded(client: &reqwest::blocking::Client, url: &str) -> Option<Vec<u8>> {
    let mut response = client
        .get(url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .header(
            reqwest::header::ACCEPT,
            "image/jpeg,image/png,image/webp;q=0.8,image/*;q=0.5",
        )
        .timeout(THUMB_REQUEST_TIMEOUT)
        .send()
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_SOURCE_IMAGE_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    let deadline = Instant::now() + THUMB_REQUEST_TIMEOUT;
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        let n = response.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        if bytes.len() + n > MAX_SOURCE_IMAGE_BYTES {
            return None;
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    if bytes.is_empty() {
        None
    } else {
        Some(bytes)
    }
}

fn within_source_caps(width: u32, height: u32) -> bool {
    width > 0
        && height > 0
        && width <= MAX_SOURCE_DIMENSION
        && height <= MAX_SOURCE_DIMENSION
        && u64::from(width) * u64::from(height) <= MAX_DECODED_PIXELS
}

/// Decode a source image under strict dimension/pixel/allocation caps. The
/// header dimensions are checked before the full pixel buffer is allocated.
fn decode_bounded(bytes: &[u8]) -> Option<image::DynamicImage> {
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let (width, height) = reader.into_dimensions().ok()?;
    if !within_source_caps(width, height) {
        return None;
    }
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIMENSION);
    limits.max_image_height = Some(MAX_SOURCE_DIMENSION);
    limits.max_alloc = Some(40 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().ok()
}

/// Center-crop and downscale source artwork to a THUMB_SIZE square thumbnail encoded as
/// JPEG (RGB) or PNG (alpha). Tiny images (icons/logos) and anything over the
/// byte/pixel caps are rejected. This is the only form ever cached for Slint.
pub fn normalize_thumb_bytes(source: &[u8]) -> Option<Vec<u8>> {
    let image = decode_bounded(source)?;
    if image.width() < MIN_ARTWORK_DIMENSION || image.height() < MIN_ARTWORK_DIMENSION {
        return None;
    }
    let resized =
        image.resize_to_fill(THUMB_SIZE, THUMB_SIZE, image::imageops::FilterType::Triangle);
    if resized.color().has_alpha() {
        let mut cursor = Cursor::new(Vec::new());
        resized.write_to(&mut cursor, image::ImageFormat::Png).ok()?;
        let out = cursor.into_inner();
        if out.is_empty() || out.len() > MAX_NORMALIZED_BYTES {
            return None;
        }
        Some(out)
    } else {
        let mut out = Vec::new();
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82);
        resized.write_with_encoder(encoder).ok()?;
        if out.is_empty() || out.len() > MAX_NORMALIZED_BYTES {
            return None;
        }
        Some(out)
    }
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
/// dir (`%LOCALAPPDATA%\stocks\news-thumbs` on Windows). Explicit config
/// profiles keep their cache isolated along with their saved stories.
pub fn default_thumb_cache_dir() -> Option<PathBuf> {
    if let Some(profile) = std::env::var_os("STOCKS_CONFIG_DIR") {
        return Some(PathBuf::from(profile).join("stocks").join("news-thumbs"));
    }
    dirs::cache_dir().map(|base| base.join("stocks").join("news-thumbs"))
}

/// In-memory directory index for `ThumbCache` (built lazily by one directory
/// scan instead of rescanning on every lookup).
#[derive(Debug, Default)]
struct CacheIndex {
    loaded: bool,
    /// URL hash -> newest (file name, path) for that URL.
    entries: HashMap<String, (String, PathBuf)>,
}

/// On-disk thumbnail cache keyed by image URL. File names embed a timestamp
/// and the URL hash (`<ms>-<hash>.<ext>`), so lookups are by hash and eviction
/// is oldest-first; the directory is capped at `max_entries` files.
#[derive(Debug, Clone)]
pub struct ThumbCache {
    dir: PathBuf,
    max_entries: usize,
    index: Arc<Mutex<CacheIndex>>,
}

impl ThumbCache {
    pub fn new(dir: PathBuf) -> Self {
        Self::with_capacity(dir, MAX_CACHED_THUMBS)
    }

    pub fn with_capacity(dir: PathBuf, max_entries: usize) -> Self {
        Self {
            dir,
            max_entries: max_entries.max(1),
            index: Arc::new(Mutex::new(CacheIndex::default())),
        }
    }

    /// Local file already cached for this URL, if any. Uses the in-memory
    /// index; a vanished file triggers one rebuild.
    pub fn cached_path(&self, url: &str) -> Option<PathBuf> {
        let hash = hash_url(url);
        let mut index = self.index.lock().ok()?;
        self.ensure_index(&mut index);
        if let Some((_, path)) = index.entries.get(&hash) {
            if path.is_file() {
                return Some(path.clone());
            }
        }
        index.loaded = false;
        self.ensure_index(&mut index);
        index
            .entries
            .get(&hash)
            .map(|(_, path)| path.clone())
            .filter(|path| path.is_file())
    }

    fn ensure_index(&self, index: &mut CacheIndex) {
        if index.loaded {
            return;
        }
        index.entries.clear();
        if let Ok(entries) = fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some(hash) = hash_from_name(&name) else {
                    continue;
                };
                insert_index_entry(index, hash, name, entry.path());
            }
        }
        index.loaded = true;
    }

    /// Store image bytes for `url` (rejecting non-images and oversized
    /// payloads), prune the directory to the cap, and return the file path.
    pub fn store(&self, url: &str, bytes: &[u8]) -> Option<PathBuf> {
        let ext = sniff_image_ext(bytes)?;
        if bytes.len() > MAX_THUMB_BYTES {
            return None;
        }
        fs::create_dir_all(&self.dir).ok()?;
        let hash = hash_url(url);
        let mut index = self.index.lock().ok()?;
        self.ensure_index(&mut index);
        self.remove_for_hash(&mut index, &hash);

        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let name = format!("{ms:013}-{hash}.{ext}");
        let path = self.dir.join(&name);
        fs::write(&path, bytes).ok()?;
        index.entries.insert(hash, (name, path.clone()));
        self.prune_locked(&mut index);
        // The written path could theoretically be the oldest and evicted only
        // when max_entries == 0 (clamped to 1), so it always survives.
        Some(path)
    }

    /// Drop every cached file for one URL hash (a re-download replaces the
    /// old entry instead of accumulating files).
    fn remove_for_hash(&self, index: &mut CacheIndex, hash: &str) {
        if let Some((_, path)) = index.entries.remove(hash) {
            let _ = fs::remove_file(path);
        }
        // Also drop duplicate leftovers from a crash with the same hash.
        if let Ok(entries) = fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                if entry_matches_url(&entry.file_name().to_string_lossy(), hash) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    /// Drop the oldest files until at most `max_entries` remain, then refresh
    /// the index from the surviving directory listing. Best-effort.
    fn prune_locked(&self, index: &mut CacheIndex) {
        let mut files: Vec<(String, PathBuf)> = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    files.push((entry.file_name().to_string_lossy().into_owned(), entry.path()));
                }
            }
        }
        if files.len() > self.max_entries {
            // The millisecond prefix makes lexical order chronological.
            files.sort_by(|a, b| a.0.cmp(&b.0));
            let excess = files.len() - self.max_entries;
            for (_, path) in files.drain(..excess) {
                let _ = fs::remove_file(path);
            }
        }
        index.entries.clear();
        for (name, path) in files {
            if let Some(hash) = hash_from_name(&name) {
                insert_index_entry(index, hash, name, path);
            }
        }
        index.loaded = true;
    }
}

fn hash_url(url: &str) -> String {
    format!("{:016x}", fnv1a64(url.trim()))
}

fn insert_index_entry(index: &mut CacheIndex, hash: String, name: String, path: PathBuf) {
    match index.entries.get(&hash) {
        Some((existing, _)) if existing.as_str() >= name.as_str() => {}
        _ => {
            index.entries.insert(hash, (name, path));
        }
    }
}

/// Hash part of "<ms>-<hash>.<ext>" (16 hex chars).
fn hash_from_name(name: &str) -> Option<String> {
    let (ms, rest) = name.split_once('-')?;
    if ms.is_empty() || !ms.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hash = rest.split('.').next()?;
    if hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hash.to_ascii_lowercase())
    } else {
        None
    }
}

/// "<ms>-<hash>.<ext>" belongs to the URL with this hash.
fn entry_matches_url(name: &str, hash: &str) -> bool {
    name.split_once('-')
        .map(|(_, rest)| rest.starts_with(hash))
        .unwrap_or(false)
}

/// Return the cached normalized path for `url` if present on disk, without any
/// network access. Only returns entries small enough for the UI to decode
/// safely; legacy oversized files are ignored.
pub fn cached_normalized_thumb(cache: &ThumbCache, url: &str) -> Option<PathBuf> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    if let Some(path) = cache.cached_path(url) {
        if fs::metadata(&path)
            .map(|meta| meta.len() <= MAX_NORMALIZED_BYTES as u64)
            .unwrap_or(false)
        {
            return Some(path);
        }
    }
    None
}

/// Bounded, persisted article-URL -> image-URL index path. Lives next to the
/// saved stories (`STOCKS_CONFIG_DIR/stocks` or the per-user config dir) so
/// resolved artwork URLs survive launches; missing/unwritable paths are
/// tolerated (the index just stays in memory).
pub fn default_article_images_path() -> Option<PathBuf> {
    if let Some(profile) = std::env::var_os("STOCKS_CONFIG_DIR") {
        return Some(PathBuf::from(profile).join("stocks").join("news-images.json"));
    }
    dirs::config_dir().map(|base| base.join("stocks").join("news-images.json"))
}

/// Read the persisted article-URL -> image-URL index (oldest first). A
/// missing, unreadable or malformed file yields an empty list.
pub fn load_article_images(path: &std::path::Path) -> Vec<(String, String)> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<(String, String)>>(&text).unwrap_or_default()
}

/// Persist the bounded article-URL -> image-URL index via a temp file +
/// rename (best effort; creates the parent directory).
pub fn save_article_images(
    path: &std::path::Path,
    entries: &[(String, String)],
) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            fs::create_dir_all(dir)?;
        }
    }
    let json = serde_json::to_vec(entries).map_err(std::io::Error::from)?;
    // Multiple app instances may persist the cache concurrently. Use a
    // unique temporary name and atomically replace the previous snapshot.
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = path.with_extension(format!(
        "{}-{}.tmp",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    if let Err(error) = fs::write(&tmp, &json) {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            Err(error)
        }
    }
}

/// Download (or reuse) the thumbnail for `url` and return its cached path.
/// Cache hits are served directly; misses are fetched with the public-URL /
/// redirect policy, streamed under a byte cap, downscaled to THUMB_SIZE and only
/// then written to the cache, so Slint never decodes a full-size original.
/// Any network/HTTP/content failure degrades to `None` (placeholder tile).
pub fn fetch_thumb(
    client: &reqwest::blocking::Client,
    cache: &ThumbCache,
    url: &str,
) -> Option<PathBuf> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    if let Some(path) = cache.cached_path(url) {
        // Only serve normalized entries to the UI; a legacy oversized file is
        // ignored and replaced below.
        if fs::metadata(&path)
            .map(|meta| meta.len() <= MAX_NORMALIZED_BYTES as u64)
            .unwrap_or(false)
        {
            return Some(path);
        }
    }
    if !is_usable_image_url(url) || !is_safe_public_url(url) {
        return None;
    }
    let fetch_url = preferred_image_url(url);
    let source = download_image_bounded(client, &fetch_url)?;
    let normalized = normalize_thumb_bytes(&source)?;
    cache.store(url, &normalized)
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

    #[test]
    fn article_artwork_keeps_a_distinct_fallback() {
        let html = r#"
            <meta name="twitter:image" content="/img/backup.jpg">
            <meta property="og:image" content="/img/main.jpg">
            <meta property="og:image:secure_url" content="/img/main.jpg">
        "#;
        assert_eq!(
            parse_article_image_urls(html, "https://news.example.com/story"),
            ["https://news.example.com/img/main.jpg", "https://news.example.com/img/backup.jpg"],
        );
    }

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
    fn caps_at_max_items() {
        let mut xml = String::from("<rss><channel>");
        for i in 0..(MAX_ITEMS + 5) {
            xml.push_str(&format!(
                "<item><title>Headline {i}</title><link>https://example.com/{i}</link></item>"
            ));
        }
        xml.push_str("</channel></rss>");

        let items = parse_feed(&xml, fixed_now());
        assert_eq!(items.len(), MAX_ITEMS);
        assert_eq!(items[0].title, "Headline 0");
        assert_eq!(items[MAX_ITEMS - 1].title, format!("Headline {}", MAX_ITEMS - 1));
    }

    #[test]
    fn ranked_feed_drops_filler_and_sorts_newest_first() {
        // Five IREN stories out of order, then two newer peer/filler items.
        let mut xml = String::from("<rss><channel>");
        let relevant = [
            ("Wed, 23 Dec 2026 10:00:00 +0000", "IREN middle"),
            ("Thu, 24 Dec 2026 09:00:00 +0000", "IREN newest"),
            ("Tue, 22 Dec 2026 08:00:00 +0000", "IREN oldest"),
            ("Wed, 23 Dec 2026 20:00:00 +0000", "IREN newer"),
            ("Tue, 22 Dec 2026 15:00:00 +0000", "IREN older"),
        ];
        for (date, title) in relevant {
            xml.push_str(&format!(
                "<item><title>{title}</title><link>https://example.com/{title}</link><pubDate>{date}</pubDate></item>"
            ));
        }
        for title in ["Peer newest filler", "Peer older filler"] {
            xml.push_str(&format!(
                "<item><title>{title}</title><link>https://example.com/{title}</link><pubDate>Thu, 24 Dec 2026 23:00:00 +0000</pubDate></item>"
            ));
        }
        xml.push_str("</channel></rss>");

        let ranked = parse_feed_ranked(&xml, fixed_now(), &["iren".to_string()]);
        let titles: Vec<&str> = ranked.iter().map(|item| item.title.as_str()).collect();
        assert_eq!(
            titles,
            ["IREN newest", "IREN newer", "IREN middle", "IREN older", "IREN oldest"]
        );

        // Below the relevance threshold nothing is dropped; the whole feed
        // is simply newest-first.
        let all = parse_feed_ranked(&xml, fixed_now(), &["qqqm".to_string()]);
        assert_eq!(all.len(), 7);
        assert_eq!(all[0].title, "Peer newest filler");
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
                fetch_news(&client, symbol, None).is_empty(),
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
        // The fixture has six items; all are below the cap and kept.
        let items = parse_feed(IMAGE_FIXTURE, fixed_now());
        assert_eq!(items.len(), 6);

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
        for url in [
            "",
            "not a url",
            "ftp://example.com/a.jpg",
            "http://127.0.0.1/a.jpg",
            "http://localhost/a.jpg",
            "https://img.example.com/yahoo_default_logo.png",
        ] {
            assert_eq!(fetch_thumb(&client, &cache, url), None, "url {url:?}");
        }
        assert_eq!(cache.cached_path("ftp://example.com/a.jpg"), None);
    }

    // -----------------------------------------------------------------
    // Metadata parsing, URL policy, artwork normalization
    // -----------------------------------------------------------------

    #[test]
    fn parses_og_image_and_twitter_fallback() {
        let html = r#"<html><head>
            <meta content="https://img.example.com/lead.jpg?w=1200&amp;h=600" property="og:image">
            <meta name="twitter:image" content="/fallback.jpg">
            </head><body>...</body></html>"#;
        assert_eq!(
            parse_article_image_url(html, "https://news.example.com/story/a"),
            Some("https://img.example.com/lead.jpg?w=1200&h=600".to_string())
        );

        // Reversed attribute order and single quotes; relative URL resolution.
        let reversed = "<head><meta content='/art/photo.png' property='og:image'></head>";
        assert_eq!(
            parse_article_image_url(reversed, "https://news.example.com/story/a"),
            Some("https://news.example.com/art/photo.png".to_string())
        );

        // A generic og:image is skipped in favor of a usable twitter:image,
        // and a protocol-relative URL gets https.
        let generic = r#"<head>
            <meta property="og:image" content="https://s.yimg.com/uu/api/res/1.2/yahoo_default_logo.png">
            <meta name="twitter:image" content="//img.example.com/tw.jpg">
            </head>"#;
        assert_eq!(
            parse_article_image_url(generic, "https://finance.yahoo.com/news/x.html"),
            Some("https://img.example.com/tw.jpg".to_string())
        );

        // CNBC og:image gets the small square query rewrite.
        let cnbc = r#"<head><meta property="og:image"
            content="https://image.cnbcfm.com/api/v1/image/12345.jpg?w=1920&amp;h=1080&amp;quality=85">
            </head>"#;
        let resolved = parse_article_image_url(cnbc, "https://www.cnbc.com/2026/story.html")
            .expect("cnbc image");
        let parsed = reqwest::Url::parse(&resolved).unwrap();
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(pairs.contains(&("w".into(), "160".into())));
        assert!(pairs.contains(&("h".into(), "160".into())));
        assert!(pairs.contains(&("resize".into(), "cover".into())));
        assert!(pairs.contains(&("quality".into(), "85".into())));

        assert_eq!(
            parse_article_image_url("<html><head></head></html>", "https://example.com/a"),
            None
        );
        assert_eq!(
            parse_article_image_url(
                r#"<meta property="og:image" content="https://example.com/logo.png">"#,
                "https://example.com/a"
            ),
            None,
            "generic logo-only pages yield no artwork"
        );
        assert_eq!(
            parse_article_image_url(
                r#"<meta property="og:image" content="https://example.com/art.svg">"#,
                "https://example.com/a"
            ),
            None,
            "SVG is not raster artwork"
        );
    }

    #[test]
    fn article_author_is_extracted_only_from_real_metadata() {
        let named = r#"<head><meta property="og:image" content="https://img.example.com/a.jpg">
            <meta name="author" content="Brit Morse"></head>"#;
        assert_eq!(parse_article_author(named).as_deref(), Some("Brit Morse"));

        let property = r#"<head><meta property="article:author" content="  Jane&nbsp;Doe  "></head>"#;
        assert_eq!(parse_article_author(property).as_deref(), Some("Jane Doe"));

        let by_prefix = r#"<head><meta name="author" content="by Alex Lee"></head>"#;
        assert_eq!(parse_article_author(by_prefix).as_deref(), Some("Alex Lee"));

        // URLs, handles and missing metadata never become a byline.
        for html in [
            r#"<head><meta property="article:author" content="https://example.com/author/brit"></head>"#,
            r#"<head><meta name="author" content="@britmorse"></head>"#,
            r#"<head><meta name="author" content=""></head>"#,
            r#"<head><title>No author here</title></head>"#,
        ] {
            assert_eq!(parse_article_author(html), None, "{html}");
        }
    }

    struct ChunkedReader {
        chunks: std::collections::VecDeque<Vec<u8>>,
        reads: usize,
    }

    impl ChunkedReader {
        fn new(chunks: &[&[u8]]) -> Self {
            Self {
                chunks: chunks.iter().map(|chunk| chunk.to_vec()).collect(),
                reads: 0,
            }
        }
    }

    impl Read for ChunkedReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Some(chunk) = self.chunks.front_mut() else {
                return Ok(0);
            };
            let n = chunk.len().min(buf.len());
            buf[..n].copy_from_slice(&chunk[..n]);
            chunk.drain(..n);
            if chunk.is_empty() {
                self.chunks.pop_front();
            }
            self.reads += 1;
            Ok(n)
        }
    }

    #[test]
    fn read_article_head_detects_head_end_across_chunk_boundaries() {
        let html = b"<html><head><title>Story</title></HeAd><body>tail</body></html>";
        let tag_start = html
            .windows(HEAD_END_TAG.len())
            .position(|window| window.eq_ignore_ascii_case(HEAD_END_TAG))
            .expect("fixture contains the end tag");

        for split in tag_start..tag_start + HEAD_END_TAG.len() {
            let mut reader =
                ChunkedReader::new(&[&html[..split], &html[split..], b"<never read>"]);
            let head = read_article_head(&mut reader, Instant::now() + Duration::from_secs(5));
            assert_eq!(head, html, "split {split}");
            assert_eq!(reader.reads, 2, "must stop once </head> is observed");
        }
    }

    #[test]
    fn read_article_head_respects_byte_cap() {
        let mut oversized = Cursor::new(vec![b'a'; MAX_ARTICLE_BYTES + 4096]);
        let head = read_article_head(&mut oversized, Instant::now() + Duration::from_secs(5));
        assert_eq!(head.len(), MAX_ARTICLE_BYTES);

        // A head end beyond the cap is not read or matched.
        let mut late = vec![b'a'; MAX_ARTICLE_BYTES];
        late.extend_from_slice(b"</head>");
        let mut reader = ChunkedReader::new(&[&late]);
        let head = read_article_head(&mut reader, Instant::now() + Duration::from_secs(5));
        assert_eq!(head.len(), MAX_ARTICLE_BYTES);
        assert!(!contains_ascii_ci(&head, HEAD_END_TAG));
    }

    struct ErrorAfterChunk {
        chunk: Option<Vec<u8>>,
    }

    impl Read for ErrorAfterChunk {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if let Some(chunk) = self.chunk.take() {
                buf[..chunk.len()].copy_from_slice(&chunk);
                return Ok(chunk.len());
            }
            Err(std::io::Error::other("stream failed"))
        }
    }

    #[test]
    fn read_article_head_returns_partial_head_on_read_error() {
        let mut reader = ErrorAfterChunk {
            chunk: Some(b"<html><head><meta name='author' content='Jane Doe'>".to_vec()),
        };
        let head = read_article_head(&mut reader, Instant::now() + Duration::from_secs(5));
        assert_eq!(
            String::from_utf8(head).unwrap(),
            "<html><head><meta name='author' content='Jane Doe'>"
        );
    }

    #[test]
    fn generic_logos_placeholders_and_non_raster_are_rejected() {
        for bad in [
            "https://s.yimg.com/uu/api/res/1.2/yahoo_default_logo.png",
            "https://example.com/default_logo.png",
            "https://example.com/default-logo.jpg",
            "https://example.com/generic_logo.png",
            "https://example.com/img/placeholder.jpg",
            "https://example.com/logo-placeholder.png",
            "https://example.com/blank.gif",
            "https://example.com/spacer.gif",
            "https://example.com/pixel.gif",
            "https://example.com/1x1.png",
            "https://example.com/favicon.ico",
            "https://example.com/logo.png",
            "https://example.com/site-logo.svg",
            "https://example.com/photo.svg",
            "https://example.com/photo.ico",
        ] {
            assert!(!is_usable_image_url(bad), "{bad} must be rejected");
        }
        for good in [
            "https://img.example.com/a.jpg?w=640&h=360",
            "https://image.cnbcfm.com/api/v1/image/105.jpg?w=1920&h=1080",
            "https://media.example.com/photo.webp",
            "https://cdn.example.com/story-image",
        ] {
            assert!(is_usable_image_url(good), "{good} must be accepted");
        }
    }

    #[test]
    fn cnbc_url_rewrites_to_small_square_but_other_hosts_do_not() {
        let cnbc = "https://image.cnbcfm.com/api/v1/image/123.jpg?quality=85&w=1920&h=1080&resize=cover";
        let rewritten = preferred_image_url(cnbc);
        let parsed = reqwest::Url::parse(&rewritten).unwrap();
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(pairs.contains(&("w".into(), "160".into())));
        assert!(pairs.contains(&("h".into(), "160".into())));
        assert!(pairs.contains(&("resize".into(), "cover".into())));
        assert!(pairs.contains(&("quality".into(), "85".into())));
        assert_eq!(preferred_image_url(&rewritten), rewritten, "idempotent");

        let yahoo = "https://s.yimg.com/uu/api/res/1.2/abc.png?w=1200";
        assert_eq!(preferred_image_url(yahoo), yahoo);
        let other = "https://img.example.com/a.jpg?w=1200&h=600";
        assert_eq!(preferred_image_url(other), other);
    }

    #[test]
    fn safe_public_url_policy_blocks_private_and_non_http_targets() {
        for good in [
            "https://finance.yahoo.com/news/apple-shares-rise.html",
            "http://example.com/a",
            "https://image.cnbcfm.com:443/api/v1/image/1.jpg",
            "https://[2606:4700:4700::1111]/a.jpg",
        ] {
            assert!(is_safe_public_url(good), "{good} should be allowed");
        }
        for bad in [
            "ftp://example.com/a",
            "javascript:alert(1)",
            "file:///C:/Windows/win.ini",
            "http://localhost/a",
            "http://127.0.0.1/a",
            "http://10.0.0.5/a",
            "http://192.168.1.2/a",
            "http://172.16.0.1/a",
            "http://169.254.169.254/latest/meta-data",
            "http://0.0.0.0/a",
            "http://100.64.0.1/a",
            "http://198.18.0.1/a",
            "http://224.0.0.1/a",
            "http://[::1]/a",
            "http://[fc00::1]/a",
            "http://[fe80::1]/a",
            "http://[::ffff:127.0.0.1]/a",
            "http://user:pass@example.com/a",
            "https://example.com:8443/a",
            "http://intranet/a",
            "http://printer.local/a",
            "http://service.internal/a",
            "",
            "not a url",
        ] {
            assert!(!is_safe_public_url(bad), "{bad} must be rejected");
        }
        assert!(redirect_target_allowed(0, "https://example.com/next"));
        assert!(!redirect_target_allowed(0, "http://127.0.0.1/next"));
        assert!(
            !redirect_target_allowed(MAX_REDIRECTS, "https://example.com/next"),
            "redirect loop bound enforced"
        );
    }

    #[test]
    fn source_caps_bound_pixels_and_dimensions() {
        assert!(within_source_caps(1200, 674));
        assert!(within_source_caps(2560, 1440));
        assert!(!within_source_caps(3024, 4032), "12.2 MP exceeds the cap");
        assert!(!within_source_caps(9000, 16), "over an axis cap");
        assert!(!within_source_caps(0, 100));
    }

    fn test_jpeg(width: u32, height: u32) -> Vec<u8> {
        let img = image::RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([(x % 251) as u8, (y % 241) as u8, 110])
        });
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut cursor, image::ImageFormat::Jpeg)
            .unwrap();
        cursor.into_inner()
    }

    #[test]
    fn normalizes_jpeg_and_png_artwork_to_160px() {
        let source = test_jpeg(800, 400);
        let out = normalize_thumb_bytes(&source).expect("normalized jpeg");
        assert_eq!(sniff_image_ext(&out), Some("jpg"));
        assert!(out.len() <= MAX_NORMALIZED_BYTES);
        let decoded = image::load_from_memory(&out).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (THUMB_SIZE, THUMB_SIZE));

        // Alpha artwork stays PNG and is still bounded.
        let rgba = image::RgbaImage::from_fn(300, 200, |x, y| {
            image::Rgba([(x % 255) as u8, (y % 255) as u8, 50, 255])
        });
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(rgba)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        let png_out = normalize_thumb_bytes(&cursor.into_inner()).expect("normalized png");
        assert_eq!(sniff_image_ext(&png_out), Some("png"));
        assert!(png_out.len() <= MAX_NORMALIZED_BYTES);
        let decoded = image::load_from_memory(&png_out).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (THUMB_SIZE, THUMB_SIZE));
    }

    #[test]
    fn normalization_rejects_tiny_icons_and_non_images() {
        let tiny = test_jpeg(32, 32);
        assert_eq!(normalize_thumb_bytes(&tiny), None, "icon-sized image");
        assert_eq!(normalize_thumb_bytes(b"<html>not an image</html>"), None);
        assert_eq!(normalize_thumb_bytes(b""), None);
    }

    #[test]
    fn cache_index_recovers_when_a_cached_file_vanishes() {
        let dir = TempDir::new("vanish");
        let cache = ThumbCache::new(dir.path.clone());
        let url = "https://img.example.com/vanishing.jpg";
        let path = cache.store(url, JPEG_STUB).expect("stored");
        assert_eq!(cache.cached_path(url), Some(path.clone()));
        fs::remove_file(&path).unwrap();
        assert_eq!(cache.cached_path(url), None, "deleted file is not served");
        // Storing again works after the index rebuild.
        let again = cache.store(url, JPEG_STUB).expect("restored");
        assert_eq!(cache.cached_path(url), Some(again));
    }

    #[test]
    fn fetch_thumb_serves_only_normalized_cache_entries() {
        let dir = TempDir::new("legacy-cache");
        let cache = ThumbCache::new(dir.path.clone());
        let url = "https://img.example.com/legacy.jpg";
        // A legacy oversized cache entry (pretend an original was cached).
        let oversized = vec![0xFF, 0xD8, 0xFF, 0xE0];
        let mut big = oversized.clone();
        big.resize(MAX_NORMALIZED_BYTES + 1, 0);
        fs::create_dir_all(&dir.path).unwrap();
        let hash = hash_url(url);
        fs::write(
            dir.path.join(format!("0000000000001-{hash}.jpg")),
            &big,
        )
        .unwrap();
        let client = offline_client();
        // The oversized entry is not returned; the offline fetch fails cleanly.
        assert_eq!(fetch_thumb(&client, &cache, url), None);
    }
}
