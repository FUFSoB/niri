pub(crate) use client::SyncData;
pub(crate) use fixture::Fixture;

mod client;
mod fixture;
mod server;
mod test_input_backend;

mod animations;
mod binds;
mod capture_block_out;
mod cursor_capture;
mod draw_cursor;
mod floating;
mod fullscreen;
mod keyboard_focus;
mod layer_shell;
mod mirror_layout;
mod pointer_warping;
mod remove_output;
mod screencast_portal;
mod touch_swipe;
mod transactions;
mod virtual_output;
mod virtual_pointer;
mod window_opening;
mod zoom;
