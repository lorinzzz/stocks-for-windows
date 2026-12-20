slint::include_modules!();

mod app;
mod data;
mod sort;
mod store;

fn main() {
    app::run().unwrap();
}
