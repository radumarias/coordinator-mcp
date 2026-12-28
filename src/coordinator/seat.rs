//! An agent's place in the plan, and everything that is named after it.

use anyhow::{Context, Result};

use crate::model::{AgentRef, Feature, FeatureState, Phase, Provider, Recipient, Round, State, Task, Worker};
use crate::runner::Sandbox;

/// The coder of a task, or a reviewer of it, for one round.
#[derive(Debug, Clone)]
pub struct Seat {
    pub feature: String,
    pub task: String,
    pub round: u32,
    pub reviewer: Option<Provider>,
}

impl Seat {
    pub fn coder(f: &Feature, t: &Task) -> Seat {
        Seat { feature: f.id.clone(), task: t.key.clone(), round: t.current_round(), reviewer: None }
    }

    pub fn reviewer(f: &Feature, t: &Task, provider: Provider) -> Seat {
        Seat { reviewer: Some(provider), ..Seat::coder(f, t) }
    }

    pub fn sandbox(&self) -> Sandbox {
        // A coder talks to the coordinator over the network. A reviewer only writes its review.
        if self.reviewer.is_some() { Sandbox::Full } else { Sandbox::Files }
    }

    /// The seat with this [`Seat::address`].
    pub fn parse(f: &Feature, address: &str) -> Result<Seat> {
        let Some((task, slug)) = address.split_once('/') else { return Ok(Seat::coder(f, f.task(address)?)) };
        let provider = Provider::ALL.into_iter().find(|p| p.slug() == slug);
        Ok(Seat::reviewer(f, f.task(task)?, provider.with_context(|| format!("there is no reviewer {slug}"))?))
    }

    /// What `message_agent` calls it.
    pub fn address(&self) -> String {
        self.reviewer.map_or_else(|| self.task.clone(), |p| format!("{}/{}", self.task, p.slug()))
    }

    /// The name it has on Board.
    pub fn profile(&self) -> String {
        let reviewer = self.reviewer.map(|p| format!("/{}", p.slug())).unwrap_or_default();
        format!("{}/{}{reviewer}", self.feature, self.task)
    }

    /// Our key for its task on Board.
    pub fn board_key(&self) -> String {
        match self.reviewer {
            None => format!("{}/{}/code/{}", self.feature, self.task, self.round),
            Some(p) => format!("{}/{}/review/{}/{}", self.feature, self.task, self.round, p.slug()),
        }
    }

    /// The name of its agent. A coder keeps its agent through all rounds. No task key holds a `_`.
    pub fn agent_name(&self, f: &Feature, w: &Worker) -> String {
        let reviewer = self.reviewer.map(|p| format!("_r{}-{}", self.round, p.slug())).unwrap_or_default();
        format!("{}-{}{reviewer}-{}{}", self.feature, self.task, f.uid, w.suffix)
    }

    /// The agent that sits here, or one that may have been started though the coordinator never heard.
    pub fn agent(&self, f: &Feature, w: &Worker) -> Option<AgentRef> {
        let unheard = || (w.prompt.is_some() || w.watch.attempts > 0).then(|| AgentRef::named(self.agent_name(f, w)));
        w.agent.clone().or_else(unheard)
    }

    pub fn recipient(&self, agent: AgentRef) -> Recipient {
        if self.reviewer.is_some() { Recipient::Reviewer(agent) } else { Recipient::Coder(agent) }
    }

    /// Who sits here, unless the plan has moved on.
    pub fn find<'a>(&self, s: &'a State) -> Option<&'a Worker> {
        let f = s.feature(&self.feature).ok().filter(|f| f.state == FeatureState::Running)?;
        let t = f.task(&self.task).ok().filter(|t| self.is_current(t))?;
        match self.reviewer {
            None => Some(&t.worker),
            Some(p) => {
                t.round().into_iter().flat_map(Round::pending).find(|slot| slot.provider == p).map(|r| &r.worker)
            }
        }
    }

    pub fn find_mut<'a>(&self, s: &'a mut State) -> Option<&'a mut Worker> {
        self.find(s)?;
        let t = s.feature_mut(&self.feature).ok()?.task_mut(&self.task).ok()?;
        match self.reviewer {
            None => Some(&mut t.worker),
            Some(p) => t.slot_mut(p).map(|slot| &mut slot.worker),
        }
    }

    fn is_current(&self, t: &Task) -> bool {
        let phase = if self.reviewer.is_some() { Phase::Reviewing } else { Phase::Coding };
        t.phase == phase && t.current_round() == self.round
    }
}

impl std::fmt::Display for Seat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.reviewer {
            None => write!(f, "the coder of {} ({})", self.task, self.feature),
            Some(p) => write!(f, "the {p} reviewer of {} ({})", self.task, self.feature),
        }
    }
}
