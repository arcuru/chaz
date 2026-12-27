//! chaz-core — the library half of chaz.
//!
//! Holds the runtime, tool system, extensions, session model, security
//! surface, MCP bridge, backends, and command dispatcher. The binary
//! crate (`chaz`) brings the bridge implementations (Matrix, TUI,
//! CLI) and the entrypoint.

pub mod agent;
pub mod agent_bundle;
pub mod agent_db;
pub mod agent_diff;
pub mod agent_folder;
mod agent_record;
pub mod anthropic;
pub mod backends;
pub mod bridge;
pub mod bridge_db;
pub mod bridge_identity;
pub mod bubblewrap_host;
pub mod cache;
pub mod commands;
pub mod config;
pub mod context;
pub mod db_kind;
pub mod defaults;
pub mod embedding;
pub mod error;
pub mod executor_db;
pub mod extension;
pub mod extensions;
pub mod grants;
pub mod hosted_index;
pub mod inspection;
pub mod instance;
pub mod keyed_sync;
pub mod mcp;
pub mod memory_bank_db;
pub mod model_info_store;
mod native_doc;
pub mod openai;
mod output_contract;
pub mod prompt_store;
pub mod provider_db;
pub mod responses;
pub mod role_db;
pub mod routine;
pub mod runtime;
pub mod security;
pub mod server;
pub mod session;
pub mod skill_bank_db;
pub mod tool;
pub mod tool_host;
pub mod tools;
pub mod types;
pub mod util;
pub mod wasm_host;

#[cfg(test)]
pub mod test_support;

#[cfg(test)]
mod routing_guard;
