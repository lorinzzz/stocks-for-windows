use crate::data::session::ChangeMode;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::path::Path;

pub(crate) const MAX_WINDOW_WIDTH: f32 = 3840.0;
pub(crate) const MAX_WINDOW_HEIGHT: f32 = 2160.0;

#[derive(Default, Deserialize, Serialize)]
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
}
