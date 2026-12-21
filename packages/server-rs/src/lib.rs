//! ReallyOpenCode native server: OpenCode's HTTP API, session runner and tools, in Rust.

pub mod api;
pub mod config;
pub mod error;
pub mod events;
pub mod permission;
pub mod providers;
pub mod runner;
pub mod session;
pub mod state;
pub mod store;
pub mod tools;
pub mod util;

pub use state::{AppState, ServerOptions};
