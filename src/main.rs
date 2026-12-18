slint::include_modules!();

mod app;
mod data;
mod store;

fn main() {
    app::run().unwrap();
}
