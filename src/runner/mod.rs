//! Starting agents and talking to them. Termic is the first implementation; anything that can
//! start an agent in a folder, type to it and say when it stops can be another.

pub mod termic;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;

use crate::model::{AgentRef, Provider};

/// Where an agent works.
#[derive(Debug, Clone)]
pub enum Place {
    /// A new worktree on a new branch, cut from `base`.
    NewWorktree { base: String },
    /// A folder that is already there, and is listed as a worktree of the repository.
    Existing { path: PathBuf },
    /// The repository's own checkout.
    MainCheckout,
}

/// How an agent reaches the coordinator's tools.
#[derive(Debug, Clone)]
pub struct McpAccess {
    pub url: String,
    pub token: String,
}

#[derive(Debug, Clone)]
pub struct StartSpec {
    /// Unique among live agents.
    pub name: String,
    pub repo: PathBuf,
    pub provider: Provider,
    pub prompt: String,
    pub place: Place,
    pub mcp: Option<McpAccess>,
    /// Keep the agent away from everything outside its worktree.
    pub sandboxed: bool,
    /// Let it work without asking for permission at each step.
    pub yolo: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    /// It isn't doing anything now. That doesn't mean its work is done.
    Stopped,
    /// It is waiting for a person, at a permission prompt for example.
    NeedsInput,
    Running,
}

#[derive(Debug, Clone)]
pub struct Found {
    pub agent: AgentRef,
    /// Whether its tab is open. A message opens a closed one again.
    pub open: bool,
}

#[async_trait]
pub trait AgentRunner: Send + Sync {
    async fn start(&self, spec: &StartSpec) -> Result<AgentRef>;
    /// The agent with this id or name, unless it was never started or is archived. A person can
    /// change its name.
    async fn find(&self, agent: &str) -> Result<Option<Found>>;
    /// Types a message to the agent once it has finished its current step. `reopen` brings back one
    /// whose tab was closed.
    async fn send(&self, agent: &str, text: &str, reopen: bool) -> Result<()>;
    async fn wait(&self, agent: &str, limit: Duration) -> Result<WaitOutcome>;
    /// Stops the agent and removes its worktree and token. Its branch stays. One that is already
    /// archived is fine.
    async fn stop(&self, agent: &AgentRef) -> Result<()>;
    /// Whether this agent runs in the sandbox, where there is one.
    async fn is_sandboxed(&self, agent: &AgentRef) -> Result<bool>;
    /// Whether `sandboxed` keeps agents out of each other's folders on this machine.
    fn isolates(&self) -> bool;
}
