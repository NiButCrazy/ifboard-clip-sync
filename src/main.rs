#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if let Err(e) = ifboard_clip_sync::gui::run_app() {
        eprintln!("IfboardClipSync GUI exited with error: {e}");
    }
}
