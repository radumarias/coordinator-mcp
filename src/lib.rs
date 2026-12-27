//! A local coordinator for coding agents.
//!
//! A lead agent talks to it over MCP. It keeps the plan, starts coders and reviewers through an
//! [`runner::AgentRunner`], keeps the three reviews of a commit sealed until all are in, and
//! merges only what was reviewed and approved. A local Vercel Board holds the tasks and the
//! agents' discussions.

pub mod board;
pub mod config;
pub mod coordinator;
pub mod git;
pub mod mcp;
pub mod model;
pub mod panel;
pub mod prompts;
pub mod review;
pub mod runner;
pub mod server;
pub mod store;
pub mod text;
