//! Human-first `clap` v4 CLI client for `rust-code-mcp`.

mod cli;
mod complete;
mod config;
mod format;
mod policy;
mod record;
mod render;
mod repl;
mod request;
mod run;
mod session;
mod state;
mod target;

pub use run::{Exit, run};
