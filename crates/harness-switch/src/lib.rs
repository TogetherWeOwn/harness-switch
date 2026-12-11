//! `harness-switch` runs a vendor CLI on the subscription account with the most usage left and
//! moves a running session to the next account when one hits its usage limit.
//!
//! It is a process wrapper. It has no network code: it only sets the CLI's home environment
//! variable and starts the real binary, and it never opens a file inside an account home.

pub mod accounts;
pub mod adapter;
pub mod antigravity;
pub mod app;
pub mod claude;
pub mod cli;
pub mod clock;
pub mod codex;
pub mod config;
pub mod help;
pub mod launch;
pub mod machine;
pub mod observe;
pub mod paths;
pub mod private;
pub mod proc;
pub mod rank;
pub mod refresh;
pub mod rewrite;
pub mod sessions;
pub mod status;
pub mod store;
pub mod supervise;
pub mod usage;
