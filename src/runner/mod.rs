//! Starting agents and talking to them. Termic is the first implementation; anything that can
//! start an agent in a folder, type to it and say when it stops can be another.

pub mod termic;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;
use tokio::sync::{mpsc, watch};

use crate::model::{AgentRef, Provider};
use crate::panel::Panel;

/// Where an agent works.
#[derive(Debug, Clone, PartialEq, Eq)]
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

/// What an agent is kept from. Its files are its own folder and what its program needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sandbox {
    /// Nothing.
    Off,
    /// Nothing, but what a sandbox would have stopped is noted.
    Watched,
    /// Other files. It can reach the network, and so the coordinator.
    Files,
    /// Other files and the network, except what its program needs.
    Full,
}

#[derive(Debug, Clone)]
pub struct StartSpec {
    /// Unique among live agents.
    pub name: String,
    pub repo: PathBuf,
    pub provider: Provider,
    /// The agent it belongs to, and is listed with where that is possible.
    pub beside: Option<String>,
    pub prompt: String,
    pub place: Place,
    pub mcp: Option<McpAccess>,
    pub sandbox: Sandbox,
    /// Let it work without asking for permission at each step. In a sandbox the runner decides that.
    pub yolo: bool,
    /// Whether it gets tools to edit files. Only Claude can go without them.
    pub edits: bool,
}

/// How the person has new agents started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Defaults {
    pub sandbox: Sandbox,
    pub yolo: bool,
}

impl Defaults {
    /// For the lead and the coders, who reach the coordinator over the network.
    pub fn for_worker(self) -> Defaults {
        match self.sandbox {
            Sandbox::Full => Defaults { sandbox: Sandbox::Files, ..self },
            _ => self,
        }
    }

    /// For a reviewer. Where there is a sandbox, it keeps them apart, whatever the person set.
    pub fn for_reviewer(self, isolates: bool) -> Defaults {
        if isolates { Defaults { sandbox: Sandbox::Full, yolo: false } } else { self }
    }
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
    /// Whether its program runs. It doesn't when its tab was closed or the program ended.
    pub open: bool,
}

/// A button the person pressed in a panel.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Press {
    pub item: String,
    pub version: String,
    pub button: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelEnd {
    /// Nobody has lists for it any more.
    LetGo,
    /// This version of the runner has no panels.
    Unsupported,
}

#[async_trait]
pub trait AgentRunner: Send + Sync {
    async fn start(&self, spec: &StartSpec) -> Result<AgentRef>;
    /// Brings back an agent that was removed, in the worktree it had, with a token and keys as in
    /// `spec`. Its conversation goes on with the next message. Nothing when it can't come back.
    async fn restore(&self, agent: &AgentRef, spec: &StartSpec) -> Result<Option<AgentRef>>;
    /// What the person set for new agents in this repository.
    async fn defaults(&self, repo: &Path) -> Result<Defaults>;
    /// Gets ready what agents that are already there need to sign and push.
    async fn open_keys(&self, repo: &Path);
    /// The agent with this id or name, unless it was never started or is archived. A person can
    /// change its name.
    async fn find(&self, agent: &str) -> Result<Option<Found>>;
    /// Types a message to the agent once it has finished its current step, and returns when it was
    /// typed. `reopen` brings back one whose program doesn't run. Returns `false`, and sends nothing,
    /// while its tab asks the person something, because the message would answer that.
    async fn send(&self, agent: &str, text: &str, reopen: bool) -> Result<bool>;
    async fn wait(&self, agent: &str, limit: Duration) -> Result<WaitOutcome>;
    /// Ends the agent's program and takes its token away. Its files stay. Returns the agent as it is
    /// known now, or nothing when it was never started or is archived.
    async fn stop(&self, agent: &AgentRef) -> Result<Option<AgentRef>>;
    /// Removes a stopped agent and its worktree. Its branch stays.
    async fn remove(&self, agent: &AgentRef) -> Result<()>;
    /// Brings the agent's tab to the front.
    async fn show(&self, agent: &str) -> Result<()>;
    /// Shows a list beside an agent for as long as `lists` is there, and passes on what the person
    /// presses in it.
    async fn panel(
        &self,
        beside: &str,
        lists: watch::Receiver<Panel>,
        presses: mpsc::Sender<Press>,
    ) -> Result<PanelEnd>;
    /// Whether an agent that asks something before it has begun is seen to wait for input, and
    /// `send` refuses to type into that question.
    async fn sees_questions(&self) -> bool;
    /// The providers that agents can be started from now.
    async fn available(&self) -> Result<Vec<Provider>>;
    /// Whether this agent runs in this sandbox, where there is one.
    async fn is_sandboxed(&self, agent: &AgentRef, sandbox: Sandbox) -> Result<bool>;
    /// Whether [`Sandbox::Full`] keeps agents out of each other's folders on this machine.
    fn isolates(&self) -> bool;
}
