//! Minimal, dependency-free command-line parsing.
//!
//! CLI contract:
//! ```text
//! stocks.exe --symbol AAPL
//! stocks.exe --symbol=AAPL
//! ```
//!
//! `--symbol` opens this window on that symbol (detail pane and first tab)
//! without touching the persisted watchlist selection. Everything else is
//! ignored: unknown flags, a missing value, and blank values all fall back to
//! the default behavior (the first symbol of the persisted watchlist).

/// Longest symbol token accepted from the command line. Real tickers are far
/// shorter; the cap just keeps a stray argument from becoming a quote request.
const MAX_SYMBOL_LEN: usize = 16;

/// Parsed launch options.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchArgs {
    /// Symbol requested with `--symbol`, normalized to uppercase.
    pub symbol: Option<String>,
}

/// Parse process arguments (argv, including the program name).
///
/// The first *valid* `--symbol` wins; later occurrences are ignored. An
/// invalid occurrence does not stop a later valid one from being used.
pub fn parse_args<I, S>(args: I) -> LaunchArgs
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut symbol = None;
    let mut args = args.into_iter();
    // argv[0] is the executable path.
    let _program = args.next();

    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        if let Some(value) = arg.strip_prefix("--symbol=") {
            if symbol.is_none() {
                symbol = normalize_symbol(value);
            }
        } else if arg == "--symbol" {
            let value = args.next();
            if symbol.is_none() {
                if let Some(value) = value {
                    symbol = normalize_symbol(value.as_ref());
                }
            }
        }
    }

    LaunchArgs { symbol }
}

/// Trim and uppercase a symbol token. Returns `None` for anything that cannot
/// be a ticker: blank text, interior whitespace/control characters, a token
/// that looks like another flag, or one that is absurdly long.
pub fn normalize_symbol(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_SYMBOL_LEN
        || trimmed.starts_with('-')
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(trimmed.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> LaunchArgs {
        parse_args(args.iter().copied())
    }

    #[test]
    fn no_arguments_means_default_behavior() {
        assert_eq!(parse(&["stocks.exe"]).symbol, None);
        assert_eq!(parse(&[]).symbol, None, "empty argv is tolerated");
    }

    #[test]
    fn symbol_is_taken_from_the_next_argument() {
        assert_eq!(
            parse(&["stocks.exe", "--symbol", "AAPL"]).symbol.as_deref(),
            Some("AAPL")
        );
    }

    #[test]
    fn equals_form_is_supported() {
        assert_eq!(
            parse(&["stocks.exe", "--symbol=NVDA"]).symbol.as_deref(),
            Some("NVDA")
        );
    }

    #[test]
    fn lowercase_is_normalized_to_uppercase() {
        assert_eq!(
            parse(&["stocks.exe", "--symbol", "aapl"]).symbol.as_deref(),
            Some("AAPL")
        );
        // Index symbols keep their caret.
        assert_eq!(
            parse(&["stocks.exe", "--symbol", "^gspc"])
                .symbol
                .as_deref(),
            Some("^GSPC")
        );
    }

    #[test]
    fn surrounding_whitespace_is_trimmed() {
        assert_eq!(
            parse(&["stocks.exe", "--symbol", "  msft  "])
                .symbol
                .as_deref(),
            Some("MSFT")
        );
    }

    #[test]
    fn blank_values_fall_back() {
        assert_eq!(parse(&["stocks.exe", "--symbol", ""]).symbol, None);
        assert_eq!(parse(&["stocks.exe", "--symbol", "   "]).symbol, None);
        assert_eq!(parse(&["stocks.exe", "--symbol="]).symbol, None);
        assert_eq!(parse(&["stocks.exe", "--symbol=   "]).symbol, None);
    }

    #[test]
    fn missing_value_falls_back() {
        assert_eq!(parse(&["stocks.exe", "--symbol"]).symbol, None);
        assert_eq!(parse(&["stocks.exe", "--symbol", "--help"]).symbol, None);
    }

    #[test]
    fn unknown_flags_are_ignored() {
        assert_eq!(
            parse(&["stocks.exe", "--verbose", "--symbol", "tsla", "--x"])
                .symbol
                .as_deref(),
            Some("TSLA")
        );
        assert_eq!(parse(&["stocks.exe", "--watchlist", "Tech"]).symbol, None);
        assert_eq!(
            parse(&["stocks.exe", "AAPL"]).symbol,
            None,
            "bare symbols are not accepted"
        );
    }

    #[test]
    fn first_valid_symbol_wins() {
        assert_eq!(
            parse(&["stocks.exe", "--symbol", "amd", "--symbol", "nvda"])
                .symbol
                .as_deref(),
            Some("AMD")
        );
        // An invalid first occurrence does not block a later valid one.
        assert_eq!(
            parse(&["stocks.exe", "--symbol", "", "--symbol", "amd"])
                .symbol
                .as_deref(),
            Some("AMD")
        );
    }

    #[test]
    fn normalize_rejects_non_tickers() {
        assert_eq!(normalize_symbol(""), None);
        assert_eq!(normalize_symbol("   "), None);
        assert_eq!(normalize_symbol("--flag"), None);
        assert_eq!(normalize_symbol("AA PL"), None);
        assert_eq!(normalize_symbol(&"A".repeat(MAX_SYMBOL_LEN + 1)), None);
        assert_eq!(normalize_symbol("BRK.B"), Some("BRK.B".to_string()));
        assert_eq!(normalize_symbol("btc-usd"), Some("BTC-USD".to_string()));
    }
}
