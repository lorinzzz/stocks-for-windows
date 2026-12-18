slint::include_modules!();

mod data;
mod store;

fn main() {
    let app = MainWindow::new().unwrap();
    app.run().unwrap();
}
