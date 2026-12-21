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
    // Args are best-effort: invalid unicode or unknown flags fall back to the
    // default window behavior instead of failing the launch.
    let launch = cli::parse_args(
        std::env::args_os().map(|arg| arg.to_string_lossy().into_owned()),
    );
    app::run(launch).unwrap();
}
