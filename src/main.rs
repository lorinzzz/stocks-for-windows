// Release builds are a GUI app: no console window when launched from
// Explorer or a shortcut. Debug builds keep the console for logs.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

slint::include_modules!();

mod app;
mod cli;
mod data;
mod sort;
mod store;
mod view_state;
#[cfg(windows)]
mod window_size;

fn main() {
    install_panic_log();
    // Args are best-effort: invalid unicode or unknown flags fall back to the
    // default window behavior instead of failing the launch.
    let launch = cli::parse_args(
        std::env::args_os().map(|arg| arg.to_string_lossy().into_owned()),
    );
    app::run(launch).unwrap();
}

/// The packaged app has no console, so keep a panic's message and location
/// next to the app data. Best effort: logging must never panic itself.
fn install_panic_log() {
    use std::io::Write;

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        let path = store::WatchlistStore::path().with_file_name("panic.log");
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(
                file,
                "[{}] {info}\n",
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
            );
        }
    }));
}
