pub mod backup;
pub mod caffeine;
pub mod cli;
pub mod codex_config;
pub mod command;
pub mod doctor;
mod exclusions;
pub mod fsutil;
mod git;
mod hooks;
pub mod launcher;
pub mod models;
pub mod notify;
pub mod paths;
pub mod profiles;
pub mod state;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
