#![windows_subsystem = "windows"]

fn main() {
    if let Err(e) = bluebat::app::run() {
        bluebat::app::report_fatal(&e);
    }
}
