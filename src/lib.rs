//! craft-builder: sync, build and release the craft forks.
//!
//! Error convention: fallible steps return `anyhow::Result` whose `Display` has no
//! `Error: ` prefix; the caller prints it (`Error: {e:#}`) and then its own `WARNING:` line.

#[cfg(not(target_os = "linux"))]
compile_error!("craft-builder runs only on Linux; it still builds forks for Linux and Windows.");

pub mod build;
pub mod clean;
pub mod cli;
pub mod config;
pub mod context;
pub mod git;
pub mod gitenv;
pub mod github;
pub mod lock;
pub mod preview;
pub mod repo;
pub mod report;
pub mod sync;
#[cfg(test)]
mod testing;
pub mod token;
pub mod tools;
