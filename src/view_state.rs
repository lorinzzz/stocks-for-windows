use crate::data::session::ChangeMode;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::path::Path;

pub(crate) const MAX_WINDOW_WIDTH: f32 = 3840.0;
pub(crate) const MAX_WINDOW_HEIGHT: f32 = 2160.0;

// Pane layout limits shared with the Slint dividers (ui/main.slint clamps the
// watchlist to 200..460 while leaving the detail pane at least 450 wide).
pub(crate) const MIN_SIDEBAR_WIDTH: f32 = 200.0;
pub(crate) const MAX_SIDEBAR_WIDTH: f32 = 460.0;
pub(crate) const DEFAULT_SIDEBAR_WIDTH: f32 = 260.0;
// The News feed's share of the chart/news split. The UI additionally clamps
// by pixels (chart >= ~240, news >= ~120); this is only a sanity range so a
// hand-edited file cannot pin the split to an extreme.
pub(crate) const MIN_NEWS_SHARE: f32 = 0.1;
pub(crate) const MAX_NEWS_SHARE: f32 = 0.9;
pub(crate) const DEFAULT_NEWS_SHARE: f32 = 0.4;

#[derive(Deserialize, Serialize)]
#[serde(default)]
pub struct ViewState {
    pub tabs: Vec<String>,
    pub active_tab: usize,
    pub sort_key: usize,
    pub sort_ascending: Option<bool>,
    pub change_mode: ChangeMode,
    pub range: usize,
    pub show_currency: bool,
    pub size: Option<(f32, f32)>,
    pub position: Option<(i32, i32)>,
    pub maximized: bool,
    #[serde(deserialize_with = "lenient_f32")]
    pub sidebar_width: f32,
    #[serde(deserialize_with = "lenient_f32")]
    pub news_share: f32,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            tabs: Vec::new(),
            active_tab: 0,
            sort_key: 0,
            sort_ascending: None,
            change_mode: ChangeMode::default(),
            range: 0,
            show_currency: false,
            size: None,
            position: None,
            maximized: false,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            news_share: DEFAULT_NEWS_SHARE,
        }
    }
}

/// A wrong type or null for one of the pane-layout fields must not discard
/// every other setting in an old file. NaN means "fall back to the default";
/// load() normalizes it (serde_json would write it as null).
fn lenient_f32<'de, D>(deserializer: D) -> Result<f32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<f32>::deserialize(deserializer)
        .ok()
        .flatten()
        .unwrap_or(f32::NAN))
}

fn clamp_sidebar_width(width: f32) -> f32 {
    if width.is_nan() {
        DEFAULT_SIDEBAR_WIDTH
    } else {
        width.clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH)
    }
}

fn clamp_news_share(share: f32) -> f32 {
    if share.is_nan() {
        DEFAULT_NEWS_SHARE
    } else {
        share.clamp(MIN_NEWS_SHARE, MAX_NEWS_SHARE)
    }
}

impl ViewState {
    pub fn load(path: &Path) -> Self {
        let mut state: Self = fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        state.tabs.truncate(64);
        state.active_tab = state.active_tab.min(state.tabs.len().saturating_sub(1));
        state.size = state.size.filter(|(w, h)| {
            (450.0..=MAX_WINDOW_WIDTH).contains(w) && (400.0..=MAX_WINDOW_HEIGHT).contains(h)
        });
        state.sidebar_width = clamp_sidebar_width(state.sidebar_width);
        state.news_share = clamp_news_share(state.news_share);
        state
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let temporary = path.with_extension("tmp");
        fs::write(&temporary, serde_json::to_vec_pretty(self)?)?;
        fs::rename(temporary, path)
    }
}

/// Windows releases this exclusive handle even when a process is terminated.
/// A secondary window can never overwrite the main window's session.
pub fn claim(path: &Path) -> Option<File> {
    if std::env::var_os("STOCKS_SECONDARY_WINDOW").is_some() {
        return None;
    }
    fs::create_dir_all(path.parent()?).ok()?;
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    options.open(path.with_extension("lock")).ok()
}

#[cfg(windows)]
pub fn position_is_visible(x: i32, y: i32) -> bool {
    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MonitorFromPoint(point: Point, flags: u32) -> *mut std::ffi::c_void;
    }
    // Zero means return null instead of guessing a replacement monitor.
    unsafe { !MonitorFromPoint(Point { x, y }, 0).is_null() }
}

#[cfg(not(windows))]
pub fn position_is_visible(_: i32, _: i32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchlist_preferences_round_trip_with_the_session() {
        let state = ViewState {
            sort_key: 2,
            sort_ascending: Some(false),
            change_mode: ChangeMode::PercentageChange,
            show_currency: true,
            maximized: true,
            tabs: vec!["AAPL".into(), "NVDA".into()],
            active_tab: 1,
            ..Default::default()
        };
        let restored: ViewState =
            serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        assert_eq!(restored.sort_key, 2);
        assert_eq!(restored.sort_ascending, Some(false));
        assert_eq!(restored.change_mode, ChangeMode::PercentageChange);
        assert!(restored.show_currency);
        assert!(restored.maximized);
        assert_eq!(restored.tabs[restored.active_tab], "NVDA");
    }

    #[test]
    fn old_or_unknown_change_mode_keeps_other_settings() {
        for json in [
            r#"{"sort_key":4,"show_currency":true}"#,
            r#"{"sort_key":4,"show_currency":true,"change_mode":"future_mode"}"#,
        ] {
            let restored: ViewState = serde_json::from_str(json).unwrap();
            assert_eq!(restored.change_mode, ChangeMode::PriceChange);
            assert_eq!(restored.sort_key, 4);
            assert!(restored.show_currency);
            assert!(!restored.maximized);
        }
    }

    fn load_json(name: &str, json: &str) -> ViewState {
        let path = std::env::temp_dir().join(format!(
            "stocks-view-state-{}-{name}.json",
            std::process::id()
        ));
        fs::write(&path, json).unwrap();
        let state = ViewState::load(&path);
        let _ = fs::remove_file(path);
        state
    }

    #[test]
    fn pane_layout_round_trips_with_the_session() {
        let state = ViewState {
            sidebar_width: 320.0,
            news_share: 0.55,
            sort_key: 1,
            ..Default::default()
        };
        let restored: ViewState =
            serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        assert_eq!(restored.sidebar_width, 320.0);
        assert_eq!(restored.news_share, 0.55);
        assert_eq!(restored.sort_key, 1);
    }

    #[test]
    fn pane_layout_loads_with_sane_clamps() {
        let wide = load_json("wide", r#"{"sidebar_width":9999,"news_share":-3}"#);
        assert_eq!(wide.sidebar_width, MAX_SIDEBAR_WIDTH);
        assert_eq!(wide.news_share, MIN_NEWS_SHARE);

        let narrow = load_json("narrow", r#"{"sidebar_width":10,"news_share":7}"#);
        assert_eq!(narrow.sidebar_width, MIN_SIDEBAR_WIDTH);
        assert_eq!(narrow.news_share, MAX_NEWS_SHARE);

        let huge = load_json("huge", r#"{"sidebar_width":1e39,"news_share":1e39}"#);
        assert_eq!(huge.sidebar_width, MAX_SIDEBAR_WIDTH);
        assert_eq!(huge.news_share, MAX_NEWS_SHARE);
    }

    #[test]
    fn missing_or_malformed_pane_layout_keeps_other_settings() {
        let old = load_json("old", r#"{"sort_key":4,"show_currency":true}"#);
        assert_eq!(old.sidebar_width, DEFAULT_SIDEBAR_WIDTH);
        assert_eq!(old.news_share, DEFAULT_NEWS_SHARE);
        assert_eq!(old.sort_key, 4);
        assert!(old.show_currency);

        let malformed = load_json(
            "malformed",
            r#"{"sort_key":5,"show_currency":true,"sidebar_width":"wide","news_share":null}"#,
        );
        assert_eq!(malformed.sidebar_width, DEFAULT_SIDEBAR_WIDTH);
        assert_eq!(malformed.news_share, DEFAULT_NEWS_SHARE);
        assert_eq!(malformed.sort_key, 5);
        assert!(malformed.show_currency);
    }
}
