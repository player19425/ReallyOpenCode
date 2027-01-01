//! ReallyOpenCode native server: OpenCode's HTTP API, session runner and tools, in Rust.

pub mod agents;
pub mod api;
pub mod commands;
pub mod config;
pub mod convert;
pub mod credential;
pub mod dubias;
pub mod error;
pub mod events;
pub mod integrations;
pub mod jobs;
pub mod legacy;
pub mod mcp;
pub mod model_settings;
pub mod pairing;
pub mod permission;
pub mod providers;
pub mod remote_tunnel;
pub mod runner;
pub mod service;
pub mod session;
pub mod skills;
pub mod ssh_device;
pub mod state;
pub mod store;
pub mod tools;
pub mod util;
pub mod worker;

pub use state::{AppState, ServerOptions};
