//! The double-clickable app: the window only, with no console behind it.
#![windows_subsystem = "windows"]

fn main() {
    if let Err(e) = heicshift::gui::run(heicshift::gui::Dev::default()) {
        eprintln!("could not open the window: {e}");
        std::process::exit(1);
    }
}
