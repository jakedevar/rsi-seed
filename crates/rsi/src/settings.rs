//! User settings: moved to `rsi_tui_base::settings` (#4228 slice 4); the
//! old path re-exports it. Tests that need `rsi` stay here.

pub use rsi_tui_base::settings::*;

#[cfg(test)]
mod tests;
