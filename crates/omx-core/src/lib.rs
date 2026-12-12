//! omx-core: the engine behind `omx`. Routing between a cheap and a strong
//! model, the agent loop, memory, usage and cost. No UI: the `omx` crate
//! drives it.
//!
//! It started as a port of Optimux's Python backend
//! (<https://github.com/optiware-ai/optimux>, `optimux_backend/`); each module
//! says which Python file it came from.

pub mod agent;
pub mod background;
pub mod bench;
pub mod config;
pub mod error;
pub mod github;
pub mod import;
pub mod keycheck;
pub mod llm;
pub mod memory;
pub mod paths;
pub mod pricing;
pub mod project;
pub mod prompt;
pub mod providers;
pub mod quality;
pub mod report;
pub mod router;
pub mod security;
pub mod spec;
pub mod store;
pub mod suggest;
pub mod team;
pub mod tiers;
pub mod tools;
pub mod usage;

pub use error::{Error, Result};
