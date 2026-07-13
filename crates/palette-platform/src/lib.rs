//! OS abstraction layer.
//!
//! Traits live here; Linux (KDE/Wayland-first) implementations live in
//! submodules. Nothing in this crate touches GTK — the UI crate consumes
//! these abstractions, never the reverse.

pub mod clipboard;
pub mod env;
pub mod filemanager;
pub mod hotkey;
pub mod notify;
pub mod system;
pub mod terminal;
pub mod windows;
