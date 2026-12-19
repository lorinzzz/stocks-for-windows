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
//! Failures (bad symbol, HTTP error, timeout, garbage body) degrade to an
//! empty `Vec` — this module never panics on network input.
//!
//! NOTE: `src/data/mod.rs` does not declare `pub mod news;` yet (that file is
//! orchestrator-owned); the module is otherwise self-contained.

use chrono::{DateTime, Datelike, Utc};
use std::time::Duration;

/// Browser-like User-Agent: Yahoo's public endpoints reject/limit the
/// default reqwest agent (same rationale as `search.rs`).
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
     AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const FEED_ENDPOINT: &str = "https://feeds.finance.yahoo.com/rss/2.0/headline";

/// Mirrors the macOS Stocks news card: at most five headlines per symbol.
const MAX_ITEMS: usize = 5;

/// Short request budget so a dead feed never stalls the UI for long.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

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

    let response = client
        .get(&url)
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
    let window = &s[..s.len().min(12)];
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
}
