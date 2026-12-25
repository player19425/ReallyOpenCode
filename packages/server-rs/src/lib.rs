//! ReallyOpenCode native server: OpenCode's HTTP API, session runner and tools, in Rust.

pub mod api;
pub mod commands;
pub mod config;
pub mod convert;
pub mod credential;
pub mod error;
pub mod events;
pub mod integrations;
pub mod jobs;
pub mod legacy;
pub mod mcp;
pub mod pairing;
pub mod permission;
pub mod providers;
pub mod runner;
pub mod service;
pub mod session;
pub mod skills;
pub mod state;
pub mod store;
pub mod tools;
pub mod util;
pub mod worker;

pub use state::{AppState, ServerOptions};
