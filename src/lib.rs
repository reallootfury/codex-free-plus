//! Codex Free MCP bridge, ported to Rust.
//!
//! A local Streamable-HTTP MCP server exposing Codex-style agent tools over a
//! chosen work directory. See the module docs for the piece-by-piece port of the
//! original TypeScript.

pub mod apply_patch;
pub mod artifact_egress;
pub mod artifact_ingress;
mod audit;
pub mod auth;
pub mod bridge;
pub mod codex_config;
pub mod codex_mcp;
pub mod config;
pub mod compiler_cache;
pub mod command_journal;
#[cfg(unix)]
mod pty;
pub mod conversation_auth;
pub mod environment;
pub mod exec_policy;
pub mod exec_sessions;
pub mod ignore_rules;
pub mod instructions;
pub mod logging;
mod mcp_catalog;
pub mod memory;
mod memory_archive;
mod context_checkpoints;
mod context_snapshots;
mod context_index;
mod context_goal;
pub mod context_transcripts;
pub mod openai_tunnel;
pub mod output_budget;
mod output_accounting;
pub mod process_env;
pub mod project_bindings;
pub mod project_catalog;
pub mod project_clone;
pub mod project_doc;
pub mod quickstart;
mod redaction;
pub mod registry;
mod resource_pressure;
pub mod review;
pub mod review_ui;
pub mod safe_path;
pub mod server;
pub mod skills;
pub mod tls;
pub mod tool;
mod tool_logging;
pub mod tools;
pub mod types;
pub mod util;
pub mod worktrees;
