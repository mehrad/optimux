//! omx-core: the engine behind `omx`. Routing between a cheap and a strong
//! model, the agent loop, memory, usage and cost. No UI: the `omx` crate
//! drives it.
//!
//! The Python backend in `optimux_backend/` is the reference implementation;
//! each module says which Python file it ports.

pub mod agent;
pub mod config;
pub mod error;
pub mod github;
pub mod import;
pub mod llm;
pub mod memory;
pub mod paths;
pub mod pricing;
pub mod project;
pub mod prompt;
pub mod providers;
pub mod router;
pub mod security;
pub mod store;
pub mod tiers;
pub mod tools;
pub mod usage;

pub use error::{Error, Result};
