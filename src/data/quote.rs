//! Optional detail-pane statistics from Yahoo's v7 quote endpoint.

use chrono::NaiveDate;
use reqwest::blocking::Client;
use reqwest::header::{COOKIE, SET_COOKIE, USER_AGENT};
use serde_json::Value;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

// Match the browser user agent in the chart client.
const BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const COOKIE_URL: &str = "https://fc.yahoo.com";
const CRUMB_URL: &str = "https://query1.finance.yahoo.com/v1/test/getcrumb";
const QUOTE_URL: &str = "https://query1.finance.yahoo.com/v7/finance/quote";
// Beta is omitted from the default field set. Request both names for Open and EPS.
// Price/Change/Currency power the search-result rows (audit FW2 fix).
const QUOTE_FIELDS: &str = concat!(
    "open,regularMarketOpen,regularMarketDayHigh,regularMarketDayLow,regularMarketVolume,",
    "trailingPE,marketCap,averageDailyVolume3Month,fiftyTwoWeekHigh,fiftyTwoWeekLow,",
    "trailingAnnualDividendYield,beta,trailingEps,epsTrailingTwelveMonths,",
    "regularMarketPrice,regularMarketChange,currency,",
    "earningsDate,earningsTimestamp,earningsTimestampStart,earningsTimestampEnd"
);

#[derive(Debug, Clone, PartialEq)]
pub struct QuoteStats {
    pub symbol: String,
    pub open: Option<f64>,
    pub day_high: Option<f64>,
    pub day_low: Option<f64>,
    pub volume: Option<f64>,
    pub pe_ratio: Option<f64>,
    pub market_cap: Option<f64>,
    pub avg_vol_3m: Option<f64>,
    pub fifty_two_week_high: Option<f64>,
    pub fifty_two_week_low: Option<f64>,
    /// Already in percent units: 0.32 means 0.32%.
    pub yield_pct: Option<f64>,
    pub beta: Option<f64>,
    pub eps: Option<f64>,
    /// Last trade price + signed absolute change + quote currency — used
    /// by the search-result rows.
    pub price: Option<f64>,
    pub change_abs: Option<f64>,
    pub currency: Option<String>,
    /// Next earnings report date, already human-readable ("Oct 30, 2026").
    /// Prefers Yahoo's formatted `earningsDate`, else converts the first
    /// available earnings epoch timestamp (seconds, UTC) to a date.
    pub earnings_date: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum QuoteError {
    #[error("Yahoo quote request failed: {0}")]
    Request(#[source] reqwest::Error),
    #[error("Yahoo did not set a quote authentication cookie")]
    MissingCookie,
    #[error("Yahoo returned an invalid quote crumb")]
    InvalidCrumb,
    #[error("invalid JSON in Yahoo quote response: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Yahoo quote API error: {0}")]
    Api(String),
    #[error("Yahoo quote response has no result array")]
    MissingResult,
}

impl From<reqwest::Error> for QuoteError {
    fn from(error: reqwest::Error) -> Self {
        // The quote request URL contains the authentication crumb.
        Self::Request(error.without_url())
    }
}

/// How long a Yahoo cookie + crumb pair is reused before a fresh handshake.
/// Short enough that a rotated cookie recovers quickly, long enough that a
/// batch of refreshes and previews shares one authentication round-trip.
const AUTH_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
struct YahooAuth {
    cookie: String,
    crumb: String,
    fetched_at: Instant,
}

/// Cookie + crumb cache shared by every quote-stats caller. Keeping the pair
/// here means the batched stats call, previews and search enrichment all reuse
/// one handshake instead of paying for two extra HTTP requests each time.
#[derive(Debug, Default)]
struct AuthCache {
    entry: Option<YahooAuth>,
}

impl AuthCache {
    /// The cached pair when it is still inside [`AUTH_TTL`] at `now`.
    fn get(&self, now: Instant) -> Option<(String, String)> {
        let entry = self.entry.as_ref()?;
        (now.saturating_duration_since(entry.fetched_at) < AUTH_TTL)
            .then(|| (entry.cookie.clone(), entry.crumb.clone()))
    }

    fn store(&mut self, cookie: String, crumb: String, now: Instant) {
        self.entry = Some(YahooAuth {
            cookie,
            crumb,
            fetched_at: now,
        });
    }

    fn invalidate(&mut self) {
        self.entry = None;
    }
}

fn auth_cache() -> &'static Mutex<AuthCache> {
    static CACHE: OnceLock<Mutex<AuthCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(AuthCache::default()))
}

/// True when the quote request itself failed because Yahoo rejected the
/// cookie/crumb pair (expired session, rotated crumb), so a retry with a fresh
/// handshake can succeed.
fn is_auth_failure(error: &QuoteError) -> bool {
    match error {
        QuoteError::InvalidCrumb => true,
        QuoteError::Request(error) => matches!(
            error.status(),
            Some(reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN)
        ),
        QuoteError::Api(message) => {
            let message = message.to_ascii_lowercase();
            message.contains("crumb") || message.contains("unauthorized")
        }
        _ => false,
    }
}

/// Fetch the available stats in one batched quote request after obtaining a cookie and crumb.
///
/// Missing symbols are omitted from the returned rows. Match results by `symbol`, since Yahoo
/// controls the response order.
///
/// The cookie/crumb pair is cached for [`AUTH_TTL`]; a request rejected with
/// an auth error drops the cached pair and retries once with a fresh
/// handshake. With no cached pair the behavior is unchanged: one handshake
/// then one quote request.
pub fn fetch_quote_stats(
    client: &Client,
    symbols: &[String],
) -> Result<Vec<QuoteStats>, QuoteError> {
    let symbols = symbols
        .iter()
        .map(|symbol| symbol.trim())
        .filter(|symbol| !symbol.is_empty())
        .collect::<Vec<_>>()
        .join(",");
    if symbols.is_empty() {
        return Ok(Vec::new());
    }

    let cached = auth_cache().lock().unwrap().get(Instant::now());
    let had_cached_auth = cached.is_some();
    let (cookie, crumb) = match cached {
        Some(auth) => auth,
        None => fetch_auth(client)?,
    };

    match request_quote_stats(client, &symbols, &cookie, &crumb) {
        // Cached credentials were rejected: drop them and retry once with a
        // fresh handshake. A freshly fetched pair is not retried, so a broken
        // auth endpoint cannot cause a request loop.
        Err(error) if is_auth_failure(&error) => {
            auth_cache().lock().unwrap().invalidate();
            if !had_cached_auth {
                return Err(error);
            }
            let (cookie, crumb) = fetch_auth(client)?;
            request_quote_stats(client, &symbols, &cookie, &crumb)
        }
        result => result,
    }
}

/// Obtain a Yahoo cookie and crumb and cache the pair.
fn fetch_auth(client: &Client) -> Result<(String, String), QuoteError> {
    // fc.yahoo.com sets the cookie even when its response status is 404.
    let cookie_response = client
        .get(COOKIE_URL)
        .header(USER_AGENT, BROWSER_USER_AGENT)
        .send()?;
    let cookies = cookie_response
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .filter_map(|header| header.split(';').next())
        .map(str::trim)
        .filter(|pair| pair.contains('='))
        .collect::<Vec<_>>()
        .join("; ");
    if cookies.is_empty() {
        return Err(QuoteError::MissingCookie);
    }
    drop(cookie_response);

    let crumb_body = client
        .get(CRUMB_URL)
        .header(USER_AGENT, BROWSER_USER_AGENT)
        .header(COOKIE, &cookies)
        .send()?
        .error_for_status()?
        .text()?;
    let crumb = crumb_body.trim();
    if crumb.is_empty() || !crumb.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(QuoteError::InvalidCrumb);
    }

    let auth = (cookies, crumb.to_owned());
    auth_cache()
        .lock()
        .unwrap()
        .store(auth.0.clone(), auth.1.clone(), Instant::now());
    Ok(auth)
}

/// One authenticated v7 quote request.
fn request_quote_stats(
    client: &Client,
    symbols: &str,
    cookie: &str,
    crumb: &str,
) -> Result<Vec<QuoteStats>, QuoteError> {
    let body = client
        .get(QUOTE_URL)
        .header(USER_AGENT, BROWSER_USER_AGENT)
        .header(COOKIE, cookie)
        .query(&[
            ("symbols", symbols),
            ("fields", QUOTE_FIELDS),
            ("crumb", crumb),
        ])
        .send()?
        .error_for_status()?
        .bytes()?;
    parse_quote_stats(&serde_json::from_slice(&body)?)
}

fn parse_quote_stats(payload: &Value) -> Result<Vec<QuoteStats>, QuoteError> {
    let response = payload
        .get("quoteResponse")
        .ok_or(QuoteError::MissingResult)?;
    let result = response.get("result").and_then(Value::as_array);
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        if result.is_none_or(Vec::is_empty) {
            let description = error
                .get("description")
                .or_else(|| error.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(QuoteError::Api(description.to_owned()));
        }
    }
    let result = result.ok_or(QuoteError::MissingResult)?;
    Ok(result.iter().filter_map(parse_quote).collect())
}

fn parse_quote(result: &Value) -> Option<QuoteStats> {
    let symbol = result.get("symbol")?.as_str()?.trim();
    if symbol.is_empty() {
        return None;
    }
    let number = |key: &str| {
        let value = result.get(key)?;
        let value = value.get("raw").unwrap_or(value);
        let number = value
            .as_f64()
            .or_else(|| value.as_str()?.trim().parse::<f64>().ok())?;
        number.is_finite().then_some(number)
    };
    Some(QuoteStats {
        symbol: symbol.to_owned(),
        open: number("open").or_else(|| number("regularMarketOpen")),
        day_high: number("regularMarketDayHigh"),
        day_low: number("regularMarketDayLow"),
        volume: number("regularMarketVolume"),
        pe_ratio: number("trailingPE"),
        market_cap: number("marketCap"),
        avg_vol_3m: number("averageDailyVolume3Month"),
        fifty_two_week_high: number("fiftyTwoWeekHigh"),
        fifty_two_week_low: number("fiftyTwoWeekLow"),
        yield_pct: number("trailingAnnualDividendYield")
            .map(|ratio| ratio * 100.0)
            .filter(|pct| pct.is_finite()),
        beta: number("beta"),
        eps: number("trailingEps").or_else(|| number("epsTrailingTwelveMonths")),
        price: number("regularMarketPrice"),
        change_abs: number("regularMarketChange"),
        currency: result
            .get("currency")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        earnings_date: earnings_date(result),
    })
}

/// How close an earnings date must be before it is shown above the chart.
/// Apple's guide only says the date appears "shortly before" the report;
/// two weeks is a bounded approximation (it never shows months in advance).
pub const EARNINGS_LOOKAHEAD_DAYS: i64 = 14;

/// Build the banner text only when the earnings date is coming up:
/// today through [`EARNINGS_LOOKAHEAD_DAYS`] from `today`. Past dates and
/// dates further out return `None`, so the banner stays hidden.
pub fn upcoming_earnings_banner(date: Option<&str>, today: NaiveDate) -> Option<String> {
    let text = date?.trim();
    let reported = upcoming_earnings_date(text, today)?;
    let label = match reported.signed_duration_since(today).num_days() {
        0 => "Today".to_owned(),
        1 => "Tomorrow".to_owned(),
        _ => text.to_owned(),
    };
    Some(format!("Earnings Report {label}"))
}

pub fn upcoming_earnings_date(date: &str, today: NaiveDate) -> Option<NaiveDate> {
    let reported = NaiveDate::parse_from_str(date, "%b %d, %Y")
        .or_else(|_| NaiveDate::parse_from_str(date, "%B %d, %Y"))
        .or_else(|_| NaiveDate::parse_from_str(date, "%Y-%m-%d")).ok()?;
    let days_away = reported.signed_duration_since(today).num_days();
    (0..=EARNINGS_LOOKAHEAD_DAYS)
        .contains(&days_away)
        .then_some(reported)
}

/// Next earnings date as display text.
///
/// Priority: `earningsDate.fmt` (Yahoo's preformatted string), then
/// `earningsDate.raw` when it is itself a string, then the first available
/// epoch-seconds timestamp among `earningsTimestampStart`,
/// `earningsTimestamp`, `earningsTimestampEnd`.
fn earnings_date(result: &Value) -> Option<String> {
    if let Some(entry) = result.get("earningsDate").and_then(first_entry) {
        if let Some(text) = entry
            .get("fmt")
            .unwrap_or(entry)
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return Some(text.to_owned());
        }
        if let Some(text) = entry
            .get("raw")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return Some(text.to_owned());
        }
    }
    ["earningsTimestampStart", "earningsTimestamp", "earningsTimestampEnd"]
        .iter()
        .find_map(|key| {
            let value = result.get(*key)?;
            let value = value.get("raw").unwrap_or(value);
            let seconds = value
                .as_i64()
                .or_else(|| {
                    value
                        .as_f64()
                        .filter(|number| number.is_finite())
                        .map(|number| number as i64)
                })
                .or_else(|| value.as_str()?.trim().parse::<i64>().ok())?;
            civil_date_from_epoch_seconds(seconds)
        })
}

/// Yahoo sometimes wraps `earningsDate` in a single-element array.
fn first_entry(value: &Value) -> Option<&Value> {
    match value {
        Value::Array(items) => items.first(),
        other => Some(other),
    }
}

/// Convert Unix epoch seconds (UTC) to "Mon DD, YYYY".
///
/// Self-contained civil-from-days conversion (Howard Hinnant's algorithm),
/// so no date crate is needed here. Negative or non-representable timestamps
/// yield `None`.
fn civil_date_from_epoch_seconds(seconds: i64) -> Option<String> {
    if seconds < 0 {
        return None;
    }
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = seconds.div_euclid(86_400);
    // civil_from_days: shift the epoch to 0000-03-01 so leap days land at the end.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // day of era [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // day of year [0, 365]
    let mp = (5 * doy + 2) / 153; // month index, March-based [0, 11]
    let day = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    let month = usize::try_from(month - 1).ok()?;
    Some(format!("{} {day:02}, {year}", MONTHS[month]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_live_aapl_and_msft_fixture() {
        // Yahoo query1 v7 quote, captured 2026-12-18 20:29 UTC with QUOTE_FIELDS.
        let payload =
            serde_json::from_str(include_str!("../../tests/fixtures/quote_aapl_msft.json"))
                .unwrap();
        let stats = parse_quote_stats(&payload).unwrap();
        assert_eq!(stats.len(), 2);
        let aapl = stats.iter().find(|quote| quote.symbol == "AAPL").unwrap();
        assert_eq!(aapl.open, Some(331.94));
        assert_eq!(aapl.day_high, Some(338.6));
        assert_eq!(aapl.day_low, Some(326.33));
        assert_eq!(aapl.volume, Some(53_445_615.0));
        assert_eq!(aapl.pe_ratio, Some(37.558464));
        assert_eq!(aapl.market_cap, Some(4_901_341_495_296.0));
        assert_eq!(aapl.avg_vol_3m, Some(42_693_530.0));
        assert_eq!(aapl.fifty_two_week_high, Some(360.83));
        assert_eq!(aapl.fifty_two_week_low, Some(243.42));
        assert!((aapl.yield_pct.unwrap() - 0.32245305).abs() < 1e-9);
        assert_eq!(aapl.beta, Some(1.071));
        assert_eq!(aapl.eps, Some(8.98));
        assert!(stats.iter().any(|quote| quote.symbol == "MSFT"));
    }

    #[test]
    fn tolerates_missing_fields_and_skips_rows_without_symbols() {
        let payload = json!({"quoteResponse": {"result": [
            null,
            {"beta": 1.0},
            {"symbol": " "},
            {"symbol": 42},
            {
                "symbol": "PARTIAL",
                "open": {"raw": "12.50"},
                "regularMarketOpen": 99.0,
                "regularMarketDayHigh": "invalid",
                "regularMarketVolume": null,
                "beta": "NaN",
                "trailingEps": "2.5",
                "epsTrailingTwelveMonths": 9.0
            }
        ], "error": null}});
        let stats = parse_quote_stats(&payload).unwrap();
        assert_eq!(stats.len(), 1);
        let partial = &stats[0];
        assert_eq!(partial.symbol, "PARTIAL");
        assert_eq!(partial.open, Some(12.50));
        assert_eq!(partial.eps, Some(2.5));
        assert_eq!(partial.day_high, None);
        assert_eq!(partial.day_low, None);
        assert_eq!(partial.volume, None);
        assert_eq!(partial.market_cap, None);
        assert_eq!(partial.beta, None);
    }

    #[test]
    fn earnings_banner_only_when_coming_up() {
        use super::{upcoming_earnings_banner, EARNINGS_LOOKAHEAD_DAYS};
        let today = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();

        // 40 days out (AAPL's "Jan 28, 2027" seen in December) stays hidden.
        assert_eq!(upcoming_earnings_banner(Some("Jan 28, 2027"), today), None);
        // Exactly at the window edge is still "coming up".
        let edge = today + chrono::Duration::days(EARNINGS_LOOKAHEAD_DAYS);
        assert!(upcoming_earnings_banner(Some("Jan 2, 2027"), today).is_some());
        assert!(upcoming_earnings_banner(Some(&edge.format("%b %d, %Y").to_string()), today).is_some());
        // One day past the window, and dates already past, are hidden.
        let too_far = today + chrono::Duration::days(EARNINGS_LOOKAHEAD_DAYS + 1);
        assert_eq!(
            upcoming_earnings_banner(Some(&too_far.format("%b %d, %Y").to_string()), today),
            None
        );
        assert_eq!(upcoming_earnings_banner(Some("Dec 18, 2026"), today), None);
        // Same-day and next-day reports use Apple's relative wording.
        assert_eq!(
            upcoming_earnings_banner(Some("Dec 19, 2026"), today).as_deref(),
            Some("Earnings Report Today")
        );
        assert_eq!(
            upcoming_earnings_banner(Some("Dec 20, 2026"), today).as_deref(),
            Some("Earnings Report Tomorrow")
        );
        // Dates further out keep the formatted date.
        let banner = upcoming_earnings_banner(Some("Dec 21, 2026"), today);
        assert_eq!(banner.as_deref(), Some("Earnings Report Dec 21, 2026"));
        assert!(upcoming_earnings_banner(Some("2026-12-25"), today).is_some());
        // Missing / blank / unparseable text is hidden.
        assert_eq!(upcoming_earnings_banner(None, today), None);
        assert_eq!(upcoming_earnings_banner(Some("  "), today), None);
        assert_eq!(upcoming_earnings_banner(Some("not a date"), today), None);
    }

    #[test]
    fn earnings_date_prefers_formatted_field() {
        // 2026-10-30 00:00 UTC
        let payload = json!({"quoteResponse": {"result": [{
            "symbol": "AAPL",
            "earningsDate": {"raw": 1_793_318_400i64, "fmt": " Oct 30, 2026 "},
            "earningsTimestampStart": 1_793_318_400i64
        }], "error": null}});
        let stats = parse_quote_stats(&payload).unwrap();
        assert_eq!(stats[0].earnings_date.as_deref(), Some("Oct 30, 2026"));

        // Yahoo sometimes wraps the date in a single-element array; the raw
        // string is used when fmt is absent.
        let wrapped = json!({"symbol": "AAPL",
            "earningsDate": [{"raw": "2026-10-30", "fmt": null}]});
        assert_eq!(
            parse_quote(&wrapped).unwrap().earnings_date.as_deref(),
            Some("2026-10-30")
        );
    }

    #[test]
    fn earnings_date_falls_back_to_epoch_timestamps() {
        // 2026-10-30 00:00 UTC, numeric start wins over the other stamps.
        let start = json!({"symbol": "MSFT",
            "earningsTimestampStart": 1_793_318_400i64,
            "earningsTimestamp": 1_735_689_600i64});
        assert_eq!(
            parse_quote(&start).unwrap().earnings_date.as_deref(),
            Some("Oct 30, 2026")
        );

        // 2025-01-01 00:00 UTC: falls back to earningsTimestamp.
        let timestamp = json!({"symbol": "MSFT", "earningsTimestamp": 1_735_689_600i64});
        assert_eq!(
            parse_quote(&timestamp).unwrap().earnings_date.as_deref(),
            Some("Jan 01, 2025")
        );

        // 2000-03-01 00:00 UTC: falls back to earningsTimestampEnd, as a string.
        let end = json!({"symbol": "MSFT", "earningsTimestampEnd": "951868800"});
        assert_eq!(
            parse_quote(&end).unwrap().earnings_date.as_deref(),
            Some("Mar 01, 2000")
        );

        // Leap day is handled by the civil-from-days conversion.
        assert_eq!(
            civil_date_from_epoch_seconds(1_709_251_199),
            Some("Feb 29, 2024".to_owned())
        );
        assert_eq!(
            civil_date_from_epoch_seconds(0),
            Some("Jan 01, 1970".to_owned())
        );
    }

    #[test]
    fn earnings_date_missing_is_none() {
        let quote = parse_quote(&json!({"symbol": "NVDA"})).unwrap();
        assert_eq!(quote.earnings_date, None);

        let empty = json!({"symbol": "NVDA", "earningsDate": {}, "earningsTimestampStart": null});
        assert_eq!(parse_quote(&empty).unwrap().earnings_date, None);

        let blank = json!({"symbol": "NVDA", "earningsDate": {"fmt": "  "}});
        assert_eq!(parse_quote(&blank).unwrap().earnings_date, None);
    }

    #[test]
    fn earnings_date_rejects_invalid_timestamps() {
        let negative = json!({"symbol": "TSLA", "earningsTimestampStart": -1});
        assert_eq!(parse_quote(&negative).unwrap().earnings_date, None);

        let garbage = json!({"symbol": "TSLA",
            "earningsTimestampStart": "not-a-date",
            "earningsTimestamp": "NaN",
            "earningsTimestampEnd": {}});
        assert_eq!(parse_quote(&garbage).unwrap().earnings_date, None);

        let boolean = json!({"symbol": "TSLA", "earningsTimestampStart": true});
        assert_eq!(parse_quote(&boolean).unwrap().earnings_date, None);
    }

    #[test]
    fn empty_symbols_skip_authentication_and_quote_requests() {
        // Port zero ensures an accidental request cannot succeed.
        let client = Client::builder()
            .proxy(reqwest::Proxy::all("http://127.0.0.1:0").unwrap())
            .build()
            .unwrap();
        assert!(fetch_quote_stats(&client, &[]).unwrap().is_empty());
        assert!(fetch_quote_stats(&client, &["  ".into()])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn auth_cache_expires_after_ttl_and_invalidates() {
        let now = Instant::now();
        let mut cache = AuthCache::default();
        assert_eq!(cache.get(now), None, "empty cache");

        cache.store("cookie=1".into(), "crumb1".into(), now);
        assert_eq!(
            cache.get(now),
            Some(("cookie=1".into(), "crumb1".into()))
        );

        // Still inside the TTL one second before it expires.
        let just_before = now
            .checked_add(AUTH_TTL)
            .and_then(|t| t.checked_sub(Duration::from_secs(1)))
            .unwrap();
        assert!(cache.get(just_before).is_some());

        // At the TTL boundary the pair is stale.
        let at_ttl = now.checked_add(AUTH_TTL).unwrap();
        assert_eq!(cache.get(at_ttl), None);

        // Re-storing refreshes the timestamp; invalidate drops it.
        cache.store("cookie=2".into(), "crumb2".into(), at_ttl);
        assert!(cache.get(at_ttl).is_some());
        cache.invalidate();
        assert_eq!(cache.get(at_ttl), None);
    }

    #[test]
    fn auth_failures_are_recognized() {
        assert!(is_auth_failure(&QuoteError::InvalidCrumb));
        assert!(is_auth_failure(&QuoteError::Api("Invalid Crumb".into())));
        assert!(is_auth_failure(&QuoteError::Api("Unauthorized".into())));
        assert!(!is_auth_failure(&QuoteError::Api("delayed quote".into())));
        assert!(!is_auth_failure(&QuoteError::MissingResult));
        assert!(!is_auth_failure(&QuoteError::MissingCookie));
        let json = serde_json::from_str::<Value>("{").unwrap_err();
        assert!(!is_auth_failure(&QuoteError::Json(json)));
    }

    /// Live-network probe (run explicitly with `cargo test live -- --ignored`).
    /// Uses the SAME client the app passes in (search::default_client) and the
    /// FULL default symbol list, mirroring the bridge call exactly.
    #[test]
    #[ignore = "live network probe"]
    fn live_quote_smoke_app_path() {
        let client = crate::data::search::default_client();
        let symbols = [
            "AAPL", "MSFT", "NVDA", "TSLA", "^GSPC", "^IXIC", "MU", "SNDK",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>();
        let result = fetch_quote_stats(&client, &symbols);
        eprintln!("live_quote_smoke result: {result:?}");
        assert!(result.is_ok());
    }
}
