#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
mod app;
mod command;
mod engine_setup;
mod engine_setup_state;
pub mod file_icons;
pub mod gui_history;
pub mod image_editor;
pub mod media_editor;
pub mod media_options_ui;
mod pdf_canvas;
mod pdf_editor;
pub mod pdf_merge_app;
pub mod pdf_merge_ui;
pub mod profile_manager;
pub mod settings_ui;
pub mod theme;
fn main() {
    command::main();
}
