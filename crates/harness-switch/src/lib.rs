//! `harness-switch` runs a vendor CLI on the subscription account with the most usage left and
//! moves a running session to the next account when one hits its usage limit.
//!
//! It is a process wrapper. It has no network code: it only sets the CLI's home environment
//! variable and starts the real binary, and it never opens a file inside an account home.

#![deny(clippy::disallowed_methods)]

pub(crate) mod accounts;
pub mod adapter;
pub(crate) mod antigravity;
pub mod app;
pub(crate) mod claude;
pub(crate) mod cli;
pub mod clock;
pub(crate) mod codex;
pub mod config;
pub(crate) mod help;
pub(crate) mod ids;
pub(crate) mod launch;
pub(crate) mod machine;
pub(crate) mod observe;
pub mod paths;
mod plan_usage;
pub(crate) mod private;
pub(crate) mod proc;
pub(crate) mod rank;
pub(crate) mod refresh;
pub mod remote;
pub(crate) mod rewrite;
#[cfg(test)]
mod scratch;
pub(crate) mod session_models;
pub mod sessions;
pub(crate) mod setup_log;
pub(crate) mod status;
pub mod store;
pub(crate) mod supervise;
pub mod usage;
