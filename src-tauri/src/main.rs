// Stops a console window opening alongside the app in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // Started by the app to unpack a RAR archive apart from it: no window, no app.
    if std::env::args().nth(1).as_deref() == Some(tributary_lib::RAR_HELPER_ARGUMENT) {
        std::process::exit(tributary_lib::rar_helper());
    }
    tributary_lib::run();
}
