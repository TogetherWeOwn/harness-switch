//! `harness-switch-api` serves the wrapper's recorded account usage over a read-only HTTP API that
//! follows the CLIProxyAPI management routes, so a tool pointed at a CLIProxyAPI base URL and a
//! management key works unchanged.
//!
//! It reads only the wrapper's config and its own usage state files. It makes no outbound connection,
//! proxies no model traffic, and never opens a credential store.

pub mod api;
pub mod api_call;
pub mod entries;
pub mod http;
pub mod routes;
#[cfg(test)]
#[path = "../../harness-switch/src/scratch.rs"]
mod scratch;
pub mod server;
pub mod settings;
