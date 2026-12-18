//! WP2-B OWNED FILE (session logic + display formatting). Replace the stub
//! below. Do NOT edit any other file.
//!
//! Contract (orchestrator-fixed):
//!   pub fn classify_session(now_ms: i64, windows: &SessionWindows) -> MarketSession;
//!   pub fn format_change_pct(v: f64) -> String;            // "+1.25%" / "-0.60%" / "—"
//!   pub fn format_change_abs(v: f64, currency: &str) -> String;  // "+2.86 USD"? NO — plain "+2.86"
//!   pub fn format_price(v: f64) -> String;                 // 231.45 (2 dp, thousands separators)
//!   pub fn format_market_cap(v: Option<f64>) -> String;    // "2.4T" / "812.5B" / "—"
//!   pub fn format_hover(t_ms: i64, range: ChartRange) -> String; // 1D/1W: "Mon Dec 15, 4:00 PM · 231.45"; others: "Dec 15, 2025 · 231.45" — use chrono, ET formatting
//!   pub fn secondary_line(q: &QuoteSnapshot) -> String;    // "After hours −0.60%" / "Pre-market +0.31%" / "" — uses q.session + extended_change_pct()
//!   pub fn row_display(q: &QuoteSnapshot, mode: ChangeMode) -> RowDisplay;
//!
//!   pub enum ChangeMode { PriceChange, PercentageChange, MarketCap }  // Apple's cycling order
//!   pub struct RowDisplay { pub change: String, pub gain: bool, pub secondary: String }
//!
//! Acceptance tests REQUIRED (#[cfg(test)]), encoding this scenario:
//!   A stock closes at +2.4% (regular). After hours it moves −0.6%.
//!   -> row_display(primary) MUST show "+2.4%", gain=true;
//!   -> secondary_line MUST show the after-hours −0.6%;
//!   -> classify at 21:00 ET with typical windows -> PostMarket.
//! Also test: pre-open (session PreMarket, extended in secondary), regular
//! hours (secondary empty), weekend (Closed), windows with None fields, and
//! pct/abs formatting incl. negative and zero.
//! Note MarketSession derives Default = Closed; QuoteSnapshot::regular_change_pct
//! already implements the math in types.rs — reuse it, don't duplicate.
//! Use chrono (already in Cargo.toml). Do not modify any other file.

use super::types::{MarketSession, SessionWindows};

/// Replace with the real implementation per the contract above.
pub fn classify_session(_now_ms: i64, _windows: &SessionWindows) -> MarketSession {
    MarketSession::Closed
}
