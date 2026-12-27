//! What the lead, the coders and the person can ask for.
//!
//! Every command changes the saved state first and queues what Board should show. The background
//! work in [`drive`] then does what the state calls for, so a crash loses nothing.

mod board_sync;
mod drive;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use crate::board::{Board, Message};
use crate::config::{Config, Isolation};
use crate::git::{self, MergeError};
use crate::model::{
    Action, AgentRef, Approval, BoardOp, Feature, FeatureState, FindingStatus, Lead, Phase, PlanDraft, Provider,
    Retired, State, Task, Watch,
};
use crate::prompts;
use crate::review::Severity;
use crate::runner::{AgentRunner, McpAccess, Place, StartSpec};
use crate::store::Store;

/// The profile the coordinator writes under on Board.
const COORDINATOR: &str = "coordinator";
const LEAD: &str = "lead";

pub struct Coordinator {
    home: PathBuf,
    config: Config,
    store: Store,
    board: Board,
    runner: Arc<dyn AgentRunner>,
    /// Wakes the background work before its next tick.
    wake: Notify,
    /// Background jobs that are running, by name.
    busy: Mutex<HashSet<String>>,
    syncing: tokio::sync::Mutex<()>,
    merging: tokio::sync::Mutex<()>,
    /// What went wrong the last time Board was needed.
    board_problem: Mutex<Option<String>>,
}

/// The coder behind a call: its feature and its task.
#[derive(Debug, Clone)]
pub struct CoderId {
    pub feature: String,
    pub task: String,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn fresh_watch() -> Watch {
    Watch { since: now(), ..Watch::default() }
}

/// A secret nobody can guess.
pub fn new_token() -> String {
    rand::random::<[u8; 32]>().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn token_sha(token: &str) -> String {
    Sha256::digest(token).iter().map(|b| format!("{b:02x}")).collect()
}

fn new_uid() -> String {
    format!("{:06x}", rand::random::<u32>() & 0xff_ffff)
}

fn code_key(f: &Feature, task: &str, round: u32) -> String {
    format!("{}/{task}/code/{round}", f.id)
}

fn review_key(f: &Feature, task: &str, round: u32, provider: Provider) -> String {
    format!("{}/{task}/review/{round}/{}", f.id, provider.slug())
}

fn merge_key(f: &Feature, task: &str) -> String {
    format!("{}/{task}/merge", f.id)
}

/// The number of the round the coder is working towards, or that is being reviewed.
fn current_round(t: &Task) -> u32 {
    t.rounds.len() as u32 + u32::from(matches!(t.phase, Phase::Waiting | Phase::Coding))
}

fn say(s: &mut State, f: &Feature, who: &str, to: Option<String>, text: String) {
    s.queue(BoardOp::Say { thread: f.id.clone(), channel: f.channel(), who: who.into(), to, text });
}

fn owned<'a>(s: &'a State, lead: &str, feature: &str) -> Result<&'a Feature> {
    s.feature(feature).ok().filter(|f| f.lead == lead).with_context(|| format!("there is no feature {feature}"))
}

impl Coordinator {
    pub fn new(
        home: PathBuf,
        config: Config,
        store: Store,
        board: Board,
        runner: Arc<dyn AgentRunner>,
    ) -> Arc<Coordinator> {
        Arc::new(Coordinator {
            home,
            config,
            store,
            board,
            runner,
            wake: Notify::new(),
            busy: Mutex::default(),
            syncing: tokio::sync::Mutex::default(),
            merging: tokio::sync::Mutex::default(),
            board_problem: Mutex::default(),
        })
    }

    fn mcp_access(&self, door: &str, token: String) -> McpAccess {
        McpAccess { url: format!("{}/{door}", self.config.url()), token, dir: self.home.join("agents") }
    }

    /// Types a message into the lead's tab. When that fails, `status` still shows what matters.
    fn tell_lead(self: &Arc<Self>, lead: &str, text: String) {
        let this = self.clone();
        let lead = lead.to_string();
        tokio::spawn(async move {
            let agent = this.store.read(|s| s.lead(&lead).ok().and_then(|l| l.agent.clone())).await;
            if let Some(agent) = agent
                && let Err(e) = this.runner.send(&agent.id, &text).await
            {
                tracing::warn!("couldn't tell the lead: {e:#}");
            }
        });
    }

    // Who is calling.

    pub async fn lead_by_token(&self, token: &str) -> Option<String> {
        let sha = token_sha(token);
        self.store.read(|s| s.leads.iter().find(|l| l.token_sha == sha).map(|l| l.id.clone())).await
    }

    pub async fn coder_by_token(&self, token: &str) -> Option<CoderId> {
        let sha = token_sha(token);
        self.store
            .read(|s| {
                s.features.iter().find_map(|f| {
                    let t = f.tasks.iter().find(|t| t.token_sha.as_ref() == Some(&sha))?;
                    Some(CoderId { feature: f.id.clone(), task: t.key.clone() })
                })
            })
            .await
    }

    // Leads.

    /// Starts a lead for a repository, or finds the one that is already running.
    pub async fn add_lead(self: &Arc<Self>, repo: PathBuf, target: Option<String>) -> Result<String> {
        let (repo, current) = git::checkout(&repo).await?;
        if let Some(target) = &target {
            ensure!(git::is_branch(&repo, target).await?, "there is no branch {target}");
        }
        let known = self.store.read(|s| s.leads.iter().find(|l| l.repo == repo).cloned()).await;
        if let Some(agent) = known.as_ref().and_then(|l| l.agent.as_ref())
            && self.runner.find(&agent.name, &repo).await?.is_some()
        {
            return Ok(format!("The lead for this repository is already running, in the Termic tab {}.", agent.name));
        }
        let token = new_token();
        let lead = self
            .store
            .update(|s| {
                let next = format!("l{}", s.leads.len() + 1);
                let lead = Lead {
                    id: known.as_ref().map_or(next, |l| l.id.clone()),
                    uid: new_uid(),
                    repo: repo.clone(),
                    target: target.or(known.map(|l| l.target)).unwrap_or(current),
                    token_sha: token_sha(&token),
                    agent: None,
                };
                s.leads.retain(|l| l.id != lead.id);
                s.leads.push(lead.clone());
                Ok(lead)
            })
            .await?;
        let agent = self
            .runner
            .start(&StartSpec {
                name: format!("coord-lead-{}-{}", lead.id, lead.uid),
                repo: lead.repo.clone(),
                provider: Provider::Claude,
                prompt: prompts::lead(&lead),
                place: Place::MainCheckout,
                mcp: Some(self.mcp_access("lead", token)),
                sandboxed: false,
                yolo: false,
            })
            .await?;
        let name = agent.name.clone();
        self.store
            .update(|s| {
                if let Some(l) = s.leads.iter_mut().find(|l| l.id == lead.id) {
                    l.agent = Some(agent);
                }
                Ok(())
            })
            .await?;
        Ok(format!("The lead is running in the Termic tab {name}. It merges into {}.", lead.target))
    }

    // The plan.

    pub async fn draft_plan(&self, lead: &str, draft: PlanDraft) -> Result<Value> {
        let feature = self
            .store
            .update(|s| {
                let id = format!("f{}", s.features.len() + 1);
                let f = Feature::from_draft(id, new_uid(), lead.into(), draft)?;
                s.features.push(f.clone());
                Ok(f)
            })
            .await?;
        Ok(json!({
            "feature": feature.id,
            "title": feature.title,
            "tasks": feature.tasks.iter().map(|t| json!({"key": t.key, "title": t.title, "coder": t.coder, "needs": t.needs})).collect::<Vec<_>>(),
            "reviewers": feature.reviewers,
            "next": "Nothing runs yet. Show the person the plan, then call start_plan.",
        }))
    }

    /// Queues Board's view of a plan that has just been approved.
    fn begin(s: &mut State, id: &str) -> Result<String> {
        let f = s.feature_mut(id)?;
        ensure!(f.state == FeatureState::Draft, "{id} has already started or was cancelled");
        f.state = FeatureState::Running;
        let f = f.clone();
        s.queue(BoardOp::Thread {
            key: f.id.clone(),
            channel: f.channel(),
            text: format!("**{}**\n\n{}", f.title, f.request),
        });
        for t in &f.tasks {
            let code = code_key(&f, &t.key, 1);
            s.queue(BoardOp::Task {
                key: code.clone(),
                channel: f.channel(),
                who: f.coder_profile(&t.key),
                step: "code".into(),
                text: format!("**{}: {}**\n\n{}", t.key, t.title, t.instructions),
                needs: t.needs.iter().map(|n| merge_key(&f, n)).collect(),
            });
            s.queue(BoardOp::Task {
                key: merge_key(&f, &t.key),
                channel: f.channel(),
                who: COORDINATOR.into(),
                step: "merge".into(),
                text: format!("Merge {}", t.key),
                needs: vec![code],
            });
        }
        Ok(format!("{id} has started. Messages arrive here when something needs you."))
    }

    pub async fn cancel_plan(self: &Arc<Self>, lead: &str, feature: &str) -> Result<String> {
        let f = self.store.read(|s| owned(s, lead, feature).cloned()).await?;
        let mut kept = vec![];
        for t in f.tasks.iter().filter(|t| t.phase != Phase::Merged) {
            // Stopping an agent removes its worktree, and with it whatever isn't committed.
            if let Some(agent) = &t.agent
                && agent.path.exists()
                && !git::is_clean(&agent.path).await.unwrap_or(false)
            {
                kept.push(agent.clone());
            }
        }
        self.store
            .update(|s| {
                let f = s.feature_mut(feature)?;
                ensure!(
                    matches!(f.state, FeatureState::Draft | FeatureState::Running),
                    "{feature} is already finished or cancelled"
                );
                let started = f.state == FeatureState::Running;
                f.state = FeatureState::Cancelled;
                let before = f.clone();
                let mut stop = vec![];
                for t in f.tasks.iter_mut().filter(|t| t.phase != Phase::Merged) {
                    stop.extend(t.agent.iter().filter(|a| !kept.contains(a)).map(|a| (a.clone(), false)));
                    stop.extend(
                        t.rounds
                            .last()
                            .into_iter()
                            .flat_map(|r| &r.reviews)
                            .filter_map(|r| r.agent.clone().filter(|_| r.review.is_none()).map(|a| (a, true))),
                    );
                    t.phase = Phase::Cancelled;
                    t.question = None;
                    t.watch.attention = None;
                }
                for (agent, reviewer) in stop {
                    retire(s, &before, agent, reviewer);
                }
                s.approvals.retain(|a| a.action.feature() != feature);
                for t in before.tasks.iter().filter(|t| started && t.phase != Phase::Merged) {
                    let round = current_round(t);
                    let mut open = vec![merge_key(&before, &t.key)];
                    match t.phase {
                        Phase::Waiting | Phase::Coding => open.push(code_key(&before, &t.key, round)),
                        Phase::Reviewing => open.extend(
                            t.rounds
                                .last()
                                .into_iter()
                                .flat_map(|r| &r.reviews)
                                .filter(|r| r.review.is_none())
                                .map(|r| review_key(&before, &t.key, round, r.provider)),
                        ),
                        _ => {}
                    }
                    for key in open {
                        s.queue(BoardOp::Cancel { key, reason: "the plan was cancelled".into() });
                    }
                }
                Ok(())
            })
            .await?;
        self.wake.notify_one();
        let mut text = format!("{feature} is cancelled, and its agents are being stopped. Their branches stay.");
        for a in kept {
            text += &format!(
                " The coder in the Termic tab {} has uncommitted work, so it was left as it is, in {}.",
                a.name,
                a.path.display()
            );
        }
        Ok(text)
    }

    // Decisions only the person makes.

    /// Checks that `action` is possible now, and returns the question to ask. The same question
    /// keeps its number.
    async fn propose(&self, lead: &str, action: Action, question: String) -> Result<Approval> {
        self.store
            .update(|s| {
                owned(s, lead, action.feature())?;
                if let Some(a) = s.approvals.iter().find(|a| a.action == action) {
                    return Ok(a.clone());
                }
                // A merge of an older commit is no longer on offer.
                if let Action::Merge { feature, task, .. } = &action {
                    s.approvals.retain(|a| !matches!(&a.action, Action::Merge { feature: f, task: t, .. } if f == feature && t == task));
                }
                s.next_approval += 1;
                let approval = Approval { id: s.next_approval, lead: lead.into(), action, question, nonce: new_token() };
                s.approvals.push(approval.clone());
                Ok(approval)
            })
            .await
    }

    pub async fn propose_start(&self, lead: &str, feature: &str) -> Result<Approval> {
        if self.config.reviewer_isolation == Isolation::Required && !cfg!(target_os = "macos") {
            bail!(
                "the three reviewers can't be kept apart here, because Termic's sandbox exists only on macOS. To go on \
                 without it, the person can set reviewer_isolation = \"best-effort\" in {}",
                self.home.join("config.toml").display()
            );
        }
        let question = self
            .store
            .read(|s| {
                let f = owned(s, lead, feature)?;
                ensure!(f.state == FeatureState::Draft, "{feature} has already started or was cancelled");
                let mut q = format!("Start \"{}\"?\n", f.title);
                for t in &f.tasks {
                    q += &format!("\n- {}: {} (written by {})", t.key, t.title, t.coder);
                    if !t.needs.is_empty() {
                        q += &format!(", after {}", t.needs.join(", "));
                    }
                }
                let reviewers: Vec<_> = f.reviewers.iter().map(|r| r.to_string()).collect();
                q += &format!(
                    "\n\n{} review every commit. Finished work is merged into {}.",
                    reviewers.join(", "),
                    s.lead(lead)?.target
                );
                Ok(q)
            })
            .await?;
        self.propose(lead, Action::Start { feature: feature.into() }, question).await
    }

    /// The commit of a task that may be merged right now.
    async fn mergeable(&self, lead: &str, feature: &str, task: &str) -> Result<(Task, String)> {
        let t = self.store.read(|s| owned(s, lead, feature)?.task(task).cloned()).await?;
        // The rules that need no look at the worktree come first: theirs are the clearer refusals.
        let reviewed = t.round().map(|r| r.commit.clone()).unwrap_or_default();
        t.merge_gate(&reviewed, true)?;
        let agent = t.agent.as_ref().context("the coder is gone")?;
        let commit = t.merge_gate(&git::head(&agent.path).await?, git::is_clean(&agent.path).await?)?;
        Ok((t, commit))
    }

    pub async fn propose_merge(&self, lead: &str, feature: &str, task: &str) -> Result<Approval> {
        let (t, commit) = self.mergeable(lead, feature, task).await?;
        let target = self.store.read(|s| s.lead(lead).map(|l| l.target.clone())).await?;
        let mut question = format!(
            "Merge {task} ({}) into {target}?\n\nCommit {commit} has all three reviews, and no blocking finding is open.",
            t.title
        );
        let minor =
            t.findings.iter().filter(|f| f.severity == Severity::Minor && f.status == FindingStatus::Open).count();
        if minor > 0 {
            question += &format!("\nMinor findings not acted on: {minor}.");
        }
        for f in &t.findings {
            if let FindingStatus::Waived { reason } = &f.status {
                question += &format!("\nYou accepted {}: {} ({reason})", f.id, f.title);
            }
        }
        self.propose(lead, Action::Merge { feature: feature.into(), task: task.into(), commit }, question).await
    }

    pub async fn propose_waive(
        &self,
        lead: &str,
        feature: &str,
        task: &str,
        finding: &str,
        reason: &str,
    ) -> Result<Approval> {
        let question = self
            .store
            .read(|s| {
                let mut t = owned(s, lead, feature)?.task(task)?.clone();
                let f = t.blocker(finding)?.clone();
                t.waive(finding, reason)?;
                Ok::<_, anyhow::Error>(format!(
                    "Accept this blocking finding in {task} as it is?\n\n{f}\n\nThe lead's reason: {reason}"
                ))
            })
            .await?;
        let action = Action::Waive {
            feature: feature.into(),
            task: task.into(),
            finding: finding.into(),
            reason: reason.into(),
        };
        self.propose(lead, action, question).await
    }

    /// Carries out what the person decided. `nonce` ties an answer from the chat to the question
    /// it was given for.
    pub async fn decide(self: &Arc<Self>, id: u32, nonce: Option<&str>, approved: bool) -> Result<String> {
        let approval = self
            .store
            .update(|s| {
                let i = s
                    .approvals
                    .iter()
                    .position(|a| a.id == id && nonce.is_none_or(|n| n == a.nonce))
                    .with_context(|| format!("question {id} isn't waiting for an answer"))?;
                Ok(s.approvals.remove(i))
            })
            .await?;
        if !approved {
            return Ok(format!("The person said no to question {id}."));
        }
        match approval.action {
            Action::Start { feature } => {
                let text = self.store.update(|s| Self::begin(s, &feature)).await?;
                self.wake.notify_one();
                Ok(text)
            }
            Action::Merge { feature, task, commit } => self.merge(&approval.lead, &feature, &task, &commit).await,
            Action::Waive { feature, task, finding, reason } => {
                self.store
                    .update(|s| {
                        s.feature_mut(&feature)?.task_mut(&task)?.waive(&finding, &reason)?;
                        let f = s.feature(&feature)?.clone();
                        say(
                            s,
                            &f,
                            COORDINATOR,
                            None,
                            format!("The person accepted {finding} in {task} as it is: {reason}"),
                        );
                        Ok(())
                    })
                    .await?;
                self.wake.notify_one();
                Ok(format!("{finding} is accepted as it is."))
            }
        }
    }

    /// The person's answer from a terminal. The lead hears about it in its chat.
    pub async fn decide_from_terminal(self: &Arc<Self>, id: u32, approved: bool) -> Result<String> {
        let lead = self.store.read(|s| s.approvals.iter().find(|a| a.id == id).map(|a| a.lead.clone())).await;
        let result = self.decide(id, None, approved).await;
        if let Some(lead) = lead {
            let news = match &result {
                Ok(text) if approved => format!("The person approved question {id}. {text}"),
                Ok(text) => text.clone(),
                Err(e) => format!("The person approved question {id}, but it didn't work: {e:#}"),
            };
            self.tell_lead(&lead, format!("[coordinator] {news}"));
        }
        result
    }

    pub async fn approvals(&self) -> Vec<Approval> {
        self.store.read(|s| s.approvals.clone()).await
    }

    async fn merge(self: &Arc<Self>, lead: &str, feature: &str, task: &str, commit: &str) -> Result<String> {
        let _one_at_a_time = self.merging.lock().await;
        let (t, now) = self.mergeable(lead, feature, task).await?;
        ensure!(now == commit, "the code changed since the person approved the merge");
        let (l, f) = self.store.read(|s| anyhow::Ok((s.lead(lead)?.clone(), s.feature(feature)?.clone()))).await?;
        let message = format!("Merge {}: {}\n\n{}\n\nCoordinator-Task: {}/{task}", task, t.title, f.title, f.channel());
        let scratch = self.home.join("worktrees").join(format!("merge-{}", f.coder_name(task)));
        let merged = git::merge(&l.repo, &l.target, commit, &message, &scratch).await.map_err(|e| match e {
            MergeError::Dirty(dir) => anyhow::anyhow!(
                "{} is checked out in {} with uncommitted changes. The person has to commit or stash them first",
                l.target,
                dir.display()
            ),
            MergeError::Conflict(files) => anyhow::anyhow!(
                "it conflicts with {} in {files}. Nothing was changed. Use request_changes with a note asking the coder to merge {} into its branch and resolve that",
                l.target,
                l.target
            ),
            MergeError::Other(e) => e,
        })?;
        let finished = self
            .store
            .update(|s| {
                let f = s.feature_mut(feature)?;
                let t = f.task_mut(task)?;
                t.phase = Phase::Merged;
                t.merged = Some(merged.clone());
                let agent = t.agent.take();
                let finished = f.tasks.iter().all(|t| t.phase == Phase::Merged);
                if finished {
                    f.state = FeatureState::Done;
                }
                let f = f.clone();
                if let Some(agent) = agent {
                    retire(s, &f, agent, false);
                }
                s.queue(BoardOp::Complete {
                    key: merge_key(&f, task),
                    who: COORDINATOR.into(),
                    result: format!("merged as {merged}"),
                });
                say(s, &f, COORDINATOR, None, format!("Merged {task} into {} as {merged}.", l.target));
                Ok(finished)
            })
            .await?;
        self.wake.notify_one();
        let next = if finished { " That was the last task." } else { "" };
        Ok(format!("Merged {task} into {} as {merged}.{next}", l.target))
    }

    // Reviews.

    pub async fn read_reviews(&self, lead: &str, feature: &str, task: &str) -> Result<Value> {
        self.store
            .read(|s| {
                let t = owned(s, lead, feature)?.task(task)?;
                let reviews = t.unsealed_reviews()?;
                let round = t.round().context("no round")?;
                Ok(json!({
                    "round": round.number,
                    "commit": round.commit,
                    "reviews": reviews,
                    "open_blocking": t.open_blockers(),
                    "other_open": t.findings.iter().filter(|f| f.severity == Severity::Minor && f.status == FindingStatus::Open).collect::<Vec<_>>(),
                }))
            })
            .await
    }

    pub async fn request_changes(
        self: &Arc<Self>,
        lead: &str,
        feature: &str,
        task: &str,
        findings: &[String],
        note: Option<&str>,
    ) -> Result<String> {
        let (agent, text, count) = self
            .store
            .update(|s| {
                owned(s, lead, feature)?;
                let t = s.feature_mut(feature)?.task_mut(task)?;
                let send = t.request_changes(findings, note)?;
                t.watch = fresh_watch();
                let agent = t.agent.clone().context("the coder is gone")?;
                let round = current_round(t);
                let text = prompts::changes(&send, note);
                let f = s.feature(feature)?.clone();
                let key = code_key(&f, task, round);
                let who = f.coder_profile(task);
                say(s, &f, LEAD, Some(who.clone()), text.clone());
                s.queue(BoardOp::Task {
                    key: key.clone(),
                    channel: f.channel(),
                    who: who.clone(),
                    step: "code".into(),
                    text: format!("{task}: changes after round {}", round - 1),
                    needs: vec![],
                });
                s.queue(BoardOp::Claim { key: key.clone(), who });
                s.queue(BoardOp::Needs { key: merge_key(&f, task), needs: vec![key] });
                Ok((agent, text, send.len()))
            })
            .await?;
        self.wake.notify_one();
        self.runner
            .send(&agent.id, &text)
            .await
            .context("the task is open for changes again, but the coder couldn't be told. Try message_agent")?;
        Ok(format!("{task} is back with its coder, with {count} findings. The next commit gets three new reviews."))
    }

    // Conversation.

    pub async fn message_agent(self: &Arc<Self>, lead: &str, feature: &str, agent: &str, text: &str) -> Result<String> {
        ensure!(!text.trim().is_empty(), "the message is empty");
        let (task, reviewer) = match agent.split_once('/') {
            Some((task, provider)) => (task, Some(provider)),
            None => (agent, None),
        };
        let t = self.store.read(|s| owned(s, lead, feature)?.task(task).cloned()).await?;
        if let Some(reviewer) = reviewer {
            let slot = t.round().and_then(|r| r.reviews.iter().find(|r| r.provider.slug() == reviewer));
            let slot = slot.with_context(|| format!("{task} has no reviewer {reviewer} right now"))?;
            let asked = t.phase == Phase::Reviewing && slot.question.is_some();
            ensure!(
                asked,
                "{agent} is a reviewer and hasn't asked anything. Reviewers hear from nobody while they work"
            );
            let running = slot.agent.clone().context("that reviewer isn't running")?;
            let provider = slot.provider;
            let _ = std::fs::remove_file(running.path.join(prompts::QUESTION_FILE));
            self.runner.send(&running.id, &prompts::answer(text)).await?;
            self.store
                .update(|s| {
                    if let Some(slot) = s.feature_mut(feature)?.task_mut(task)?.slot_mut(provider) {
                        slot.question = None;
                        slot.watch = fresh_watch();
                    }
                    Ok(())
                })
                .await?;
        } else {
            ensure!(
                t.phase == Phase::Coding,
                "the coder of {task} isn't working now. After the reviews, use request_changes"
            );
            let running = t.agent.context("the coder isn't running")?;
            self.runner.send(&running.id, &prompts::answer(text)).await?;
            self.store
                .update(|s| {
                    let t = s.feature_mut(feature)?.task_mut(task)?;
                    t.watch = fresh_watch();
                    let answered = t.question.take().is_some();
                    let round = current_round(t);
                    let f = s.feature(feature)?.clone();
                    let who = f.coder_profile(task);
                    say(s, &f, LEAD, Some(who.clone()), text.into());
                    if answered {
                        let key = code_key(&f, task, round);
                        s.queue(BoardOp::Unblock { key: key.clone() });
                        s.queue(BoardOp::Claim { key, who });
                    }
                    Ok(())
                })
                .await?;
        }
        self.wake.notify_one();
        Ok(format!("Sent to {agent}."))
    }

    pub async fn read_thread(&self, lead: Option<&str>, feature: &str) -> Result<Vec<Message>> {
        let thread = self
            .store
            .read(|s| {
                if let Some(lead) = lead {
                    owned(s, lead, feature)?;
                }
                ensure!(
                    s.feature(feature)?.state != FeatureState::Draft,
                    "{feature} hasn't started, so it has no thread yet"
                );
                anyhow::Ok(())
            })
            .await;
        thread?;
        self.sync_board().await;
        let id = self.store.read(|s| s.board_ids.get(feature).cloned()).await;
        Ok(self.board.thread(&id.context("Board can't be reached, so the thread isn't there yet")?).await?)
    }

    // The coders' side.

    /// The coder's task, if the plan is still running.
    async fn coder_task(&self, who: &CoderId) -> Result<(Feature, Task)> {
        self.store
            .read(|s| {
                let f = s.feature(&who.feature)?;
                ensure!(f.state == FeatureState::Running, "this plan is no longer running. Stop here");
                Ok((f.clone(), f.task(&who.task)?.clone()))
            })
            .await
    }

    pub async fn post(self: &Arc<Self>, who: &CoderId, text: &str, to: Option<&str>) -> Result<String> {
        ensure!(!text.trim().is_empty(), "the message is empty");
        let (f, _) = self.coder_task(who).await?;
        let from = f.coder_profile(&who.task);
        let mut to_profile = None;
        let mut recipients: Vec<AgentRef> = vec![];
        match to {
            Some(LEAD) => {
                to_profile = Some(LEAD.to_string());
                self.tell_lead(&f.lead, prompts::relayed(&who.task, text));
            }
            Some(key) => {
                let other = f.task(key).ok().filter(|t| t.key != who.task && t.agent.is_some());
                let other = other.with_context(|| format!("there is no other coder called {key} right now"))?;
                to_profile = Some(f.coder_profile(key));
                recipients.extend(other.agent.clone().filter(|_| other.phase == Phase::Coding));
            }
            None => {
                let others = f.tasks.iter().filter(|t| t.key != who.task && t.phase == Phase::Coding);
                recipients.extend(others.filter_map(|t| t.agent.clone()));
            }
        }
        self.store
            .update(|s| {
                say(s, &f, &from, to_profile, text.into());
                Ok(())
            })
            .await?;
        self.wake.notify_one();
        let note = prompts::relayed(&who.task, text);
        for agent in recipients {
            let (this, note) = (self.clone(), note.clone());
            tokio::spawn(async move {
                if let Err(e) = this.runner.send(&agent.id, &note).await {
                    tracing::warn!("couldn't pass a message to {}: {e:#}", agent.name);
                }
            });
        }
        Ok("Posted.".into())
    }

    pub async fn inbox(&self, who: &CoderId) -> Result<Vec<Message>> {
        let (f, _) = self.coder_task(who).await?;
        self.sync_board().await;
        Ok(self.board.inbox(&f.coder_profile(&who.task)).await?)
    }

    pub async fn ask_lead(self: &Arc<Self>, who: &CoderId, question: &str) -> Result<String> {
        ensure!(!question.trim().is_empty(), "the question is empty");
        self.coder_task(who).await?;
        let lead = self
            .store
            .update(|s| {
                let t = s.feature_mut(&who.feature)?.task_mut(&who.task)?;
                ensure!(t.phase == Phase::Coding, "your work is with the reviewers. Wait for their findings");
                ensure!(t.question.is_none(), "your last question is still waiting for the lead");
                t.question = Some(question.into());
                let round = current_round(t);
                let f = s.feature(&who.feature)?.clone();
                let me = f.coder_profile(&who.task);
                say(s, &f, &me, Some(LEAD.into()), question.into());
                s.queue(BoardOp::Block { key: code_key(&f, &who.task, round), who: me, question: question.into() });
                Ok(f.lead)
            })
            .await?;
        self.wake.notify_one();
        let how = format!("\n\nAnswer with message_agent: feature {}, agent {}.", who.feature, who.task);
        self.tell_lead(&lead, prompts::relayed(&who.task, question) + &how);
        Ok("The lead has your question. Stop here: the answer is typed to you.".into())
    }

    pub async fn report_done(self: &Arc<Self>, who: &CoderId, summary: &str) -> Result<String> {
        let (f, t) = self.coder_task(who).await?;
        ensure!(t.question.is_none(), "your question is still waiting for the lead");
        ensure!(t.phase == Phase::Coding, "your work is already with the reviewers");
        let agent = t.agent.context("the coordinator doesn't know this coder")?;
        let target = self.store.read(|s| s.lead(&f.lead).map(|l| l.target.clone())).await?;
        let commit = git::head(&agent.path).await?;
        ensure!(
            git::merge_base(&agent.path, &target, &commit).await? != commit,
            "there is no new commit to review. Commit your work first"
        );
        ensure!(
            git::is_clean(&agent.path).await?,
            "you have uncommitted changes. Commit them, or remove what doesn't belong, and report again"
        );
        self.store
            .update(|s| {
                let reviewers = s.feature(&who.feature)?.reviewers.clone();
                let t = s.feature_mut(&who.feature)?.task_mut(&who.task)?;
                let round = t.open_round(&commit, &reviewers)?.number;
                t.watch = Watch::default();
                let f = s.feature(&who.feature)?.clone();
                let me = f.coder_profile(&who.task);
                let code = code_key(&f, &who.task, round);
                say(s, &f, &me, None, format!("Finished round {round} at {commit}: {summary}"));
                s.queue(BoardOp::Complete { key: code.clone(), who: me, result: format!("commit {commit}") });
                for p in &reviewers {
                    s.queue(BoardOp::Task {
                        key: review_key(&f, &who.task, round, *p),
                        channel: f.channel(),
                        who: f.reviewer_profile(&who.task, *p),
                        step: "review".into(),
                        text: format!("Review {} at {commit} ({p})", who.task),
                        needs: vec![code.clone()],
                    });
                }
                let needs = reviewers.iter().map(|p| review_key(&f, &who.task, round, *p)).collect();
                s.queue(BoardOp::Needs { key: merge_key(&f, &who.task), needs });
                Ok(())
            })
            .await?;
        self.wake.notify_one();
        Ok(format!(
            "Three reviewers are checking {commit}. Stop here and change nothing: what they find is typed to you."
        ))
    }

    // Status.

    /// What runs and what waits for the person: for one lead, or for all.
    pub async fn status(&self, lead: Option<&str>) -> Value {
        let problem = self.board_problem.lock().unwrap().clone();
        self.store
            .read(|s| {
                let mut needs: Vec<String> = vec![];
                for a in s.approvals.iter().filter(|a| lead.is_none_or(|l| l == a.lead)) {
                    let question = a.question.lines().next().unwrap_or_default();
                    needs.push(format!("Question {}: {question} Answer in the chat, or run: coord approve {}", a.id, a.id));
                }
                let mut features = vec![];
                for f in s.features.iter().filter(|f| lead.is_none_or(|l| l == f.lead)) {
                    let tasks: Vec<_> = f.tasks.iter().map(|t| task_status(f, t, &mut needs)).collect();
                    features.push(json!({"id": f.id, "title": f.title, "state": f.state, "tasks": tasks}));
                }
                json!({"needs_you": needs, "features": features, "board": problem.unwrap_or_else(|| self.board.url().into())})
            })
            .await
    }
}

/// One task's line in `status`. It says which reviews are in, and never what they say.
fn task_status(f: &Feature, t: &Task, needs: &mut Vec<String>) -> Value {
    let mut v = json!({"key": t.key, "title": t.title, "phase": t.phase, "coder": t.coder});
    if let Some(a) = &t.agent {
        v["tab"] = json!(a.name);
    }
    if let Some(q) = &t.question {
        needs.push(format!("{}/{} asks the lead: {q}", f.id, t.key));
    }
    if let Some(a) = &t.watch.attention {
        needs.push(format!("{}/{}: the coder {a}", f.id, t.key));
    }
    if t.phase == Phase::Reviewed {
        needs.push(format!("{}/{}: all three reviews are in, and it waits for a decision", f.id, t.key));
    }
    if let Some(r) = t.round() {
        v["round"] = json!(r.number);
        v["commit"] = json!(r.commit);
        let mut reviews: Vec<_> = r.reviews.iter().collect();
        reviews.sort_by_key(|s| s.provider);
        for slot in reviews {
            v["reviews"][slot.provider.slug()] = json!(match (&slot.review, &slot.question, &slot.agent) {
                (Some(_), ..) => "received",
                (_, Some(_), _) => "asked a question",
                (_, _, Some(_)) => "working",
                _ => "starting",
            });
            if t.phase == Phase::Reviewing {
                let name = format!("{}/{}/{}", f.id, t.key, slot.provider.slug());
                needs.extend(slot.question.iter().map(|q| format!("{name} asks the lead: {q}")));
                needs.extend(slot.watch.attention.iter().map(|a| format!("{name}: the reviewer {a}")));
            }
        }
    }
    if t.phase == Phase::Reviewed {
        v["open_blocking"] = json!(t.open_blockers().len());
    }
    if let Some(sha) = &t.merged {
        v["merged"] = json!(sha);
    }
    v
}

/// Puts an agent on the list to stop. `reviewer` agents work in a worktree the coordinator made.
fn retire(s: &mut State, f: &Feature, agent: AgentRef, reviewer: bool) {
    let repo = s.lead(&f.lead).ok().map(|l| l.repo.clone());
    s.retired.push(Retired { agent, review_of: repo.filter(|_| reviewer), attempts: 0 });
}
