//! Retrofetch overhauled Operate-mode Ratatui TUI.

pub mod app;
pub mod backend;
pub mod chrome;
pub mod dir_picker;
pub mod format;
pub mod fuzzy;
pub mod hit_map;
pub mod modals;
pub mod screens;
pub mod state;
pub mod terminal;
pub mod theme;

pub use app::{RetrofetchTui, run_tui};
pub use backend::{BackendCmd, BackendEvent, TuiBackend};
