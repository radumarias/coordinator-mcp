//! What the lead, the coders and the person can ask for.
//!
//! Every command changes the saved state, and with it what Board and other agents should hear. The
//! background work in [`drive`] then does what the state calls for, so a crash loses nothing.

mod board_sync;
mod board_view;
mod drive;
mod panel;
mod seat;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use crate::board::{Board, Message};
use crate::config::{self, Config, Isolation};
use crate::git::{self, MergeError};
use crate::model::{
    Action, Approval, Feature, FeatureState, FindingStatus, LEAD, Lead, Phase, PlanDraft, Provider, Recipient, Round,
    State, Task, Watch, new_uid,
};
use crate::prompts;
use crate::review::ReviewFolder;
use crate::runner::{AgentRunner, McpAccess, Place, Sandbox, StartSpec};
use crate::store::Store;
use crate::text::plain;
use seat::Seat;

/// The profile the coordinator writes under on Board.
const COORDINATOR: &str = "coordinator";
const NO_SANDBOX: &str = "Termic didn't use its own sandbox. If this project runs in Docker by default, turn that off \
                          in the project's settings in Termic";
const NOT_KNOWN_YET: &str = "the coordinator doesn't know this coder yet. Try again in a moment";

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
    adding_lead: tokio::sync::Mutex<()>,
    merging: tokio::sync::Mutex<()>,
    board_problem: Mutex<Option<BoardProblem>>,
}

/// Why Board can't be reached.
struct BoardProblem {
    why: String,
    since: Instant,
    leads_know: bool,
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
    format!("{:x}", Sha256::digest(token))
}

/// The coder's feature and task, if the plan is still running.
fn coder_task(s: &State, who: &CoderId) -> Result<(Feature, Task)> {
    let f = s.feature(&who.feature)?;
    ensure!(f.state == FeatureState::Running, "this plan is no longer running. Stop here");
    Ok((f.clone(), f.task(&who.task)?.clone()))
}

fn owned<'a>(s: &'a State, lead: &str, feature: &str) -> Result<&'a Feature> {
    s.feature(feature).ok().filter(|f| f.lead == lead).with_context(|| format!("there is no feature {feature}"))
}

/// Puts a question to the lead. The agent isn't watched until the answer comes.
fn ask(s: &mut State, seat: &Seat, question: &str) -> Result<()> {
    let worker = seat.find_mut(s).context("your work is with the reviewers. Wait for their findings")?;
    ensure!(worker.question.is_none(), "your last question is still waiting for the lead");
    worker.question = Some(question.into());
    let lead = s.feature(&seat.feature)?.lead.clone();
    s.tell_lead(&lead, prompts::question(&seat.feature, &seat.address(), question));
    Ok(())
}

/// Passes a message on to another coder. One whose work is with the reviewers gets it with the
/// changes they ask for, because it shouldn't start on anything now, and the lead hears about it.
fn tell_coder(s: &mut State, f: &Feature, t: &Task, from: &str, text: &str) -> Result<()> {
    let note = prompts::relayed(from, text);
    match t.worker.agent.clone() {
        Some(agent) if t.phase == Phase::Coding => s.tell(Recipient::Coder(agent), note),
        _ => {
            s.feature_mut(&f.id)?.task_mut(&t.key)?.mail.push(note);
            s.tell_lead(&f.lead, prompts::held_back(&f.id, &t.key, from, text));
        }
    }
    Ok(())
}

/// Does what the person approved, except for a merge, which takes longer.
fn carry_out(s: &mut State, action: &Action) -> Result<()> {
    match action {
        Action::Start { feature, .. } => {
            let f = s.feature_mut(feature)?;
            f.state = FeatureState::Running;
            let waiting = f.clone();
            f.release_tasks();
            board_view::started(s, &waiting);
        }
        Action::Waive { feature, task, finding, reason } => {
            let t = s.feature_mut(feature)?.task_mut(task)?;
            t.waive(finding, reason)?;
            if t.is_settled()
                && let Some(coder) = t.worker.agent.clone()
            {
                t.worker.watch = fresh_watch();
                s.tell(Recipient::Coder(coder), prompts::nothing_left(finding));
            }
            let f = s.feature(feature)?.clone();
            let text = format!("The person accepted {finding} in {task} as it is: {reason}");
            board_view::say(s, &f, COORDINATOR, None, text);
        }
        Action::Merge { .. } => {}
    }
    Ok(())
}

fn lead_tab(lead: &Lead) -> String {
    format!("coord-lead-{}-{}", lead.id, lead.uid)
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
            adding_lead: tokio::sync::Mutex::default(),
            merging: tokio::sync::Mutex::default(),
            board_problem: Mutex::default(),
        })
    }

    /// Changes the state and has the background work look at it at once.
    async fn change<T>(&self, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        let value = self.store.update(f).await?;
        self.wake.notify_one();
        Ok(value)
    }

    /// Reviewers can't be kept from each other's work everywhere.
    fn check_isolation(&self) -> Result<()> {
        ensure!(
            self.config.reviewer_isolation == Isolation::BestEffort || self.runner.isolates(),
            "the reviewers can't be kept apart here, because Termic's sandbox exists only on macOS. To go on \
             without it, the person can set reviewer_isolation = \"best-effort\" in {}",
            self.home.join("config.toml").display()
        );
        Ok(())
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
    /// `accept` has the repository's git settings stand as they are now.
    pub async fn add_lead(&self, repo: PathBuf, target: Option<String>, accept: bool) -> Result<String> {
        let _one_at_a_time = self.adding_lead.lock().await;
        let (repo, current) = git::checkout(&repo).await?;
        if let Some(target) = &target {
            ensure!(git::is_branch(&repo, target).await?, "there is no branch {target}");
        }
        let known = self.store.read(|s| s.leads.iter().find(|l| l.repo == repo).cloned()).await;
        let into = target.as_ref().or(known.as_ref().map(|l| &l.target)).or(current.as_ref());
        let mut settings = git::settings(&repo).await?;
        if let Some(into) = into
            && let Some(dir) = git::worktree_of(&repo, into).await?.filter(|dir| dir.exists())
        {
            settings.extend(git::settings(&dir).await?);
        }
        let before = known.as_ref().and_then(|l| l.git_settings.as_ref());
        let new: Vec<_> = settings.iter().filter(|s| before.is_some_and(|b| !b.contains(s))).collect();
        let new: String = new.into_iter().map(|s| format!("\n{s:?}")).collect();
        let news = match (new.is_empty(), accept) {
            (true, _) => String::new(),
            (_, true) => format!("\n\nThese git settings are accepted:\n{new}"),
            (_, false) => format!(
                "\n\nThe repository's git settings changed since the lead was started, and an agent may have done \
                 that:\n{new}\n\nRemove what isn't yours. To accept the rest, add --accept-git-settings."
            ),
        };
        if let Some(lead) = &known {
            // Without an id, the coordinator went down while Termic opened the tab.
            let agent = lead.agent.as_ref().map_or_else(|| lead_tab(lead), |a| a.id.clone());
            if let Some(found) = self.runner.find(&agent).await? {
                ensure!(
                    self.runner.is_sandboxed(&found.agent, Sandbox::Files).await?,
                    "the lead in the Termic tab {} runs without a sandbox. Archive it there, and run this again",
                    found.agent.name
                );
                let tab = found.agent.name.clone();
                let moved = target.is_some_and(|t| t != lead.target);
                ensure!(!moved, "the lead in the Termic tab {tab} merges into {}. Archive it first", lead.target);
                self.change(|s| {
                    if let Some(l) = s.leads.iter_mut().find(|l| l.id == lead.id) {
                        l.agent.get_or_insert(found.agent);
                        if accept {
                            l.git_settings = Some(settings);
                        }
                    }
                    if !found.open {
                        let text = "The person is back. Call status and say where things are.";
                        s.tell_lead(&lead.id, prompts::notice(text));
                    }
                    Ok(())
                })
                .await?;
                let how = if found.open { "is already running" } else { "is coming back" };
                return Ok(format!("The lead for this repository {how}, in the Termic tab {tab}.{news}"));
            }
        }
        let target =
            target.or(current).context("no branch is checked out. Name the one to merge into with --target")?;
        ensure!(accept || new.is_empty(), "no new lead is started.{news}");
        let token = new_token();
        let (lead, busy) = self
            .store
            .update(|s| {
                let next = format!("l{}", s.leads.len() + 1);
                let lead = Lead {
                    id: known.as_ref().map_or(next, |l| l.id.clone()),
                    uid: new_uid(),
                    repo: repo.clone(),
                    target,
                    token_sha: token_sha(&token),
                    git_settings: Some(settings),
                    agent: None,
                };
                s.leads.retain(|l| l.id != lead.id);
                s.leads.push(lead.clone());
                let busy = s.features.iter().any(|f| f.lead == lead.id && f.state == FeatureState::Running);
                Ok((lead, busy))
            })
            .await?;
        let agent = self
            .runner
            .start(&StartSpec {
                name: lead_tab(&lead),
                repo: lead.repo.clone(),
                provider: Provider::Claude,
                beside: None,
                prompt: prompts::lead(&lead, busy),
                place: Place::MainCheckout,
                mcp: Some(McpAccess { url: format!("{}/lead", self.config.url()), token }),
                sandbox: Sandbox::Files,
                yolo: false,
            })
            .await?;
        if !self.runner.is_sandboxed(&agent, Sandbox::Files).await? {
            self.runner.stop(&agent).await?;
            self.runner.remove(&agent).await?;
            bail!(NO_SANDBOX);
        }
        let name = agent.name.clone();
        self.change(|s| {
            if let Some(l) = s.leads.iter_mut().find(|l| l.id == lead.id) {
                l.agent = Some(agent);
            }
            Ok(())
        })
        .await?;
        Ok(format!("The lead is running in the Termic tab {name}. It merges into {}.{news}", lead.target))
    }

    // The plan.

    pub async fn draft_plan(&self, lead: &str, draft: PlanDraft) -> Result<Value> {
        let only = self.config.only_available_agents;
        let there = if only { self.runner.available().await? } else { Provider::ALL.to_vec() };
        let reviewers: Vec<_> = self.config.reviewers.iter().copied().filter(|r| there.contains(r)).collect();
        ensure!(!reviewers.is_empty(), "none of the reviewers in config.toml is available in Termic");
        let feature = self
            .store
            .update(|s| {
                let id = format!("f{}", s.features.len() + 1);
                let f = Feature::from_draft(id, new_uid(), lead.into(), draft, &reviewers)?;
                if let Some(t) = f.tasks.iter().find(|t| !there.contains(&t.coder)) {
                    bail!("{} isn't available in Termic, so it can't write task {}", t.coder, t.key);
                }
                s.features.push(f.clone());
                Ok(f)
            })
            .await?;
        let tasks = feature.tasks.iter();
        let tasks = tasks.map(|t| json!({"key": t.key, "title": t.title, "coder": t.coder, "needs": t.needs}));
        Ok(json!({
            "feature": feature.id,
            "title": feature.title,
            "tasks": tasks.collect::<Vec<_>>(),
            "reviewers": feature.reviewers,
            "next": "Nothing runs yet. Show the person the plan, then call start_plan.",
        }))
    }

    pub async fn cancel_plan(&self, lead: &str, feature: &str) -> Result<String> {
        // A merge that has begun is finished first.
        let _no_merge = self.merging.lock().await;
        self.change(|s| {
            owned(s, lead, feature)?;
            let f = s.feature_mut(feature)?;
            let started = f.state == FeatureState::Running;
            ensure!(started || f.state == FeatureState::Draft, "{feature} is already finished or cancelled");
            let before = f.clone();
            f.state = FeatureState::Cancelled;
            for t in f.tasks.iter_mut().filter(|t| t.phase != Phase::Merged) {
                t.phase = Phase::Cancelled;
            }
            for t in before.tasks.iter().filter(|t| t.phase != Phase::Merged) {
                if let Some(coder) = Seat::coder(&before, t).agent(&before, &t.worker) {
                    s.retire(lead, coder, false);
                }
                for slot in t.round().into_iter().flat_map(Round::pending) {
                    if let Some(agent) = Seat::reviewer(&before, t, slot.provider).agent(&before, &slot.worker) {
                        s.retire(lead, agent, true);
                    }
                }
            }
            if started {
                board_view::cancelled(s, &before);
            }
            Ok(())
        })
        .await?;
        Ok(format!(
            "{feature} is cancelled, and its agents are being stopped. Their branches stay. You hear about it if a \
             coder had work that is on no branch."
        ))
    }

    // Decisions only the person makes.

    /// Notes a question for the person. The same one keeps its number, and those that no longer
    /// fit the plan are dropped.
    async fn propose(&self, lead: &str, action: Action, question: String) -> Result<Approval> {
        self.store
            .update(|s| {
                owned(s, lead, action.feature())?;
                s.check(&action)?;
                let question = plain(&question);
                s.approvals = s.open_questions().cloned().collect();
                if let Some(a) = s.approvals.iter_mut().find(|a| a.action == action) {
                    if a.question != question {
                        // What the person should know has changed since, so an answer to the old text doesn't count.
                        a.question = question;
                        a.nonce = new_token();
                    }
                    return Ok(a.clone());
                }
                s.next_approval += 1;
                let approval =
                    Approval { id: s.next_approval, lead: lead.into(), action, question, nonce: new_token() };
                s.approvals.push(approval.clone());
                Ok(approval)
            })
            .await
    }

    pub async fn propose_start(&self, lead: &str, feature: &str) -> Result<Approval> {
        self.check_isolation()?;
        let (question, target) = self
            .store
            .read(|s| {
                let f = owned(s, lead, feature)?;
                let mut q = format!("Start \"{}\"?\n", f.title);
                for t in &f.tasks {
                    q += &format!("\n- {}: {} (written by {})", t.key, t.title, t.coder);
                    if !t.needs.is_empty() {
                        q += &format!(", after {}", t.needs.join(", "));
                    }
                }
                let reviewers: Vec<_> = f.reviewers.iter().map(|r| r.to_string()).collect();
                let target = s.lead(lead)?.target.clone();
                q += &format!(
                    "\n\n{} review every commit. Finished work is merged into {target}.",
                    reviewers.join(", ")
                );
                anyhow::Ok((q, target))
            })
            .await?;
        self.propose(lead, Action::Start { feature: feature.into(), target }, question).await
    }

    /// The commit of a task that may be merged right now, and the branch it goes to.
    async fn mergeable(&self, lead: &str, feature: &str, task: &str) -> Result<(Task, String, String)> {
        let (t, target) = self
            .store
            .read(|s| anyhow::Ok((owned(s, lead, feature)?.task(task)?.clone(), s.lead(lead)?.target.clone())))
            .await?;
        // The rules that need no look at the worktree come first: theirs are the clearer refusals.
        let reviewed = t.round().map(|r| r.commit.clone()).unwrap_or_default();
        t.merge_gate(&reviewed, true, &target)?;
        let agent = t.worker.agent.as_ref().context("the coder is gone")?;
        if !agent.path.exists() {
            // Its tab was archived. What was reviewed can't have changed.
            return Ok((t, reviewed, target));
        }
        self.check_git_settings(lead, &agent.path).await?;
        let clean = git::is_clean(&agent.path).await?;
        let commit = t.merge_gate(&git::head(&agent.path).await?, clean, &target)?;
        Ok((t, commit, target))
    }

    pub async fn propose_merge(&self, lead: &str, feature: &str, task: &str) -> Result<Approval> {
        let (t, commit, target) = self.mergeable(lead, feature, task).await?;
        let mut question = format!(
            "Merge {task} ({}) into {target}?\n\nCommit {commit} has all its reviews, and no blocking \
             finding is open.",
            t.title
        );
        let minor = t.open_minor().len();
        if minor > 0 {
            question += &format!("\nMinor findings not acted on: {minor}.");
        }
        if !t.mail.is_empty() {
            question += &format!("\nMessages from other coders that its coder hasn't seen: {}.", t.mail.len());
        }
        for f in &t.findings {
            if let FindingStatus::Waived { reason } = &f.status {
                question += &format!("\nYou accepted {}: {} ({reason})", f.id, f.title);
            }
        }
        let action = Action::Merge { feature: feature.into(), task: task.into(), commit, target };
        self.propose(lead, action, question).await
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
                let f = owned(s, lead, feature)?.task(task)?.blocker(finding)?;
                anyhow::Ok(format!(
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

    /// Carries out what the person decided. `nonce` ties the answer to the text they read.
    pub async fn decide(self: &Arc<Self>, id: u32, nonce: Option<&str>, approved: bool) -> Result<String> {
        let approval = self
            .change(|s| {
                let asked = |a: &Approval| a.id == id && nonce.is_none_or(|n| n == a.nonce);
                let i = s.approvals.iter().position(asked);
                let i = i.with_context(|| format!("question {id} has changed, or isn't waiting for an answer"))?;
                if approved {
                    s.check(&s.approvals[i].action)?;
                }
                let approval = s.approvals.remove(i);
                if approved {
                    carry_out(s, &approval.action)?;
                }
                Ok(approval)
            })
            .await?;
        if !approved {
            return Ok(format!("The person said no to question {id}."));
        }
        match approval.action {
            Action::Start { feature, .. } => {
                Ok(format!("{feature} has started. Messages arrive here when something needs you."))
            }
            Action::Merge { feature, task, commit, target } => {
                // On its own, because whoever waits for the answer may hang up.
                let this = self.clone();
                tokio::spawn(async move { this.merge(&approval.lead, &feature, &task, &commit, &target).await }).await?
            }
            Action::Waive { finding, .. } => Ok(format!("{finding} is accepted as it is.")),
        }
    }

    /// The person's answer from a terminal or the panel. The lead hears about it in its chat.
    pub async fn decide_outside_chat(
        self: &Arc<Self>,
        id: u32,
        nonce: Option<String>,
        approved: bool,
    ) -> Result<String> {
        ensure!(nonce.is_some() || !approved, "a yes needs the nonce of the question that was read");
        let read = |a: &&Approval| a.id == id && nonce.as_ref().is_none_or(|n| *n == a.nonce);
        let lead = self.store.read(|s| s.approvals.iter().find(read).map(|a| a.lead.clone())).await;
        let result = self.decide(id, nonce.as_deref(), approved).await;
        if let Some(lead) = lead {
            let news = match &result {
                Ok(text) if approved => format!("The person approved question {id}. {text}"),
                Ok(text) => text.clone(),
                Err(e) => format!("The person answered question {id}, but it didn't work: {e:#}"),
            };
            self.change(|s| {
                s.tell_lead(&lead, prompts::notice(&news));
                Ok(())
            })
            .await?;
        }
        result
    }

    pub async fn approvals(&self) -> Vec<Approval> {
        self.store.read(|s| s.open_questions().cloned().collect()).await
    }

    /// Waits for a merge that is running, and lets no other one begin.
    pub async fn finish(&self) {
        std::mem::forget(self.merging.lock().await);
    }

    async fn merge(&self, lead: &str, feature: &str, task: &str, commit: &str, target: &str) -> Result<String> {
        let _one_at_a_time = self.merging.lock().await;
        let (t, now, _) = self.mergeable(lead, feature, task).await?;
        ensure!(now == commit, "the code changed since the person approved the merge");
        let (l, f) = self.store.read(|s| anyhow::Ok((s.lead(lead)?.clone(), s.feature(feature)?.clone()))).await?;
        let trailer = format!("Coordinator-Task: {}/{task}", f.channel());
        let message = format!("Merge {task}: {}\n\n{}\n\n{trailer}", t.title, f.title);
        self.check_git_settings(lead, &l.repo).await?;
        if let Some(dir) = git::worktree_of(&l.repo, target).await?.filter(|dir| dir.exists()) {
            self.check_git_settings(lead, &dir).await?;
        }
        let merged = git::merge(&l.repo, target, commit, &message).await.map_err(|e| match e {
            MergeError::Dirty(dir) => anyhow::anyhow!(
                "{} is checked out in {} with uncommitted changes. The person has to commit or stash them first",
                target,
                dir.display()
            ),
            MergeError::Conflict(files) => anyhow::anyhow!(
                "it conflicts with {0} in {files}. Nothing was changed. Use request_changes with a note asking the \
                 coder to merge {0} into its branch and resolve that",
                target
            ),
            MergeError::Other(e) => e,
        })?;
        let finished = self
            .change(|s| {
                let f = s.feature_mut(feature)?;
                let t = f.task_mut(task)?;
                t.phase = Phase::Merged;
                t.merged = Some(merged.clone());
                let coder = t.worker.agent.take();
                f.release_tasks();
                let finished = f.tasks.iter().all(|t| t.phase == Phase::Merged);
                if finished {
                    f.state = FeatureState::Done;
                }
                let f = f.clone();
                if let Some(coder) = coder {
                    s.retire(lead, coder, false);
                }
                board_view::merged(s, &f, task, target, &merged);
                Ok(finished)
            })
            .await?;
        let next = if finished { " That was the last task." } else { "" };
        Ok(format!("Merged {task} into {} as {merged}.{next}", target))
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
                    "open_minor": t.open_minor(),
                }))
            })
            .await
    }

    pub async fn request_changes(
        &self,
        lead: &str,
        feature: &str,
        task: &str,
        findings: &[String],
        note: Option<&str>,
    ) -> Result<String> {
        // A merge that has begun is finished first.
        let _no_merge = self.merging.lock().await;
        let count = self
            .change(|s| {
                owned(s, lead, feature)?;
                let t = s.feature_mut(feature)?.task_mut(task)?;
                let send = t.request_changes(findings, note)?;
                let mail = std::mem::take(&mut t.mail);
                t.worker.watch = fresh_watch();
                let agent = t.worker.agent.clone().context("the coder is gone")?;
                let f = s.feature(feature)?.clone();
                let text = prompts::changes(&send, note, &mail);
                board_view::changes_requested(s, &f, &Seat::coder(&f, f.task(task)?), text.clone());
                s.tell(Recipient::Coder(agent), text);
                Ok(send.len())
            })
            .await?;
        Ok(format!("{task} is back with its coder, with {count} findings. The next commit gets new reviews."))
    }

    // Conversation.

    pub async fn message_agent(&self, lead: &str, feature: &str, agent: &str, text: &str) -> Result<String> {
        ensure!(!text.trim().is_empty(), "the message is empty");
        self.change(|s| {
            let f = owned(s, lead, feature)?.clone();
            let seat = Seat::parse(&f, agent)?;
            let worker = seat.find_mut(s).with_context(|| {
                format!("{agent} isn't working now. Send a coder new work with request_changes, after the reviews")
            })?;
            let running = worker.agent.clone().with_context(|| format!("{agent} isn't running yet"))?;
            let question = worker.question.take();
            let answered = question.is_some();
            worker.watch = fresh_watch();
            if seat.reviewer.is_some() {
                ensure!(
                    answered,
                    "{agent} is a reviewer and hasn't asked anything. Reviewers hear from nobody while they work"
                );
                // Before the reviewer is watched again, so the question isn't taken twice.
                ReviewFolder(running.path.clone()).clear_question();
            } else {
                let decision = question.map_or_else(|| text.into(), |q| format!("Asked \"{q}\": {text}"));
                let t = s.feature_mut(feature)?.task_mut(&seat.task)?;
                if answered {
                    // By itself, an answer asks for no change.
                    t.decisions.push(decision);
                } else {
                    t.decide(decision);
                }
                board_view::told(s, &f, &seat, text, answered);
            }
            s.tell(seat.recipient(running), prompts::answer(text));
            Ok(())
        })
        .await?;
        Ok(format!("{agent} gets it as soon as its current step is done."))
    }

    pub async fn read_thread(&self, lead: Option<&str>, feature: &str) -> Result<Vec<Message>> {
        self.store
            .read(|s| {
                if let Some(lead) = lead {
                    owned(s, lead, feature)?;
                }
                let started = s.feature(feature)?.state != FeatureState::Draft;
                ensure!(started, "{feature} hasn't started, so it has no thread yet");
                Ok(())
            })
            .await?;
        self.sync_board().await;
        let id = self.store.read(|s| s.board_ids.get(feature).cloned()).await;
        Ok(self.board.thread(&id.context("Board can't be reached, so the thread isn't there yet")?).await?)
    }

    // The coders' side.

    async fn coder_task(&self, who: &CoderId) -> Result<(Feature, Task)> {
        self.store.read(|s| coder_task(s, who)).await
    }

    pub async fn post(&self, who: &CoderId, text: &str, to: Option<&str>) -> Result<String> {
        ensure!(!text.trim().is_empty(), "the message is empty");
        self.change(|s| {
            let (f, me) = coder_task(s, who)?;
            let mut others = f.tasks.iter().filter(|t| t.key != who.task && t.worker.agent.is_some());
            let to = match to {
                Some(LEAD) => {
                    s.tell_lead(&f.lead, prompts::relayed(&who.task, text));
                    Some(LEAD.to_string())
                }
                Some(key) => {
                    let other = others.find(|t| t.key == key);
                    let other = other.with_context(|| format!("there is no other coder called {key} right now"))?;
                    tell_coder(s, &f, other, &who.task, text)?;
                    Some(Seat::coder(&f, other).profile())
                }
                None => {
                    others.try_for_each(|t| tell_coder(s, &f, t, &who.task, text))?;
                    None
                }
            };
            board_view::say(s, &f, &Seat::coder(&f, &me).profile(), to, text.into());
            Ok(())
        })
        .await?;
        Ok("Posted.".into())
    }

    pub async fn inbox(&self, who: &CoderId) -> Result<Vec<Message>> {
        let (f, me) = self.coder_task(who).await?;
        self.sync_board().await;
        Ok(self.board.inbox(&Seat::coder(&f, &me).profile()).await?)
    }

    pub async fn ask_lead(&self, who: &CoderId, question: &str) -> Result<String> {
        ensure!(!question.trim().is_empty(), "the question is empty");
        let (f, me) = self.coder_task(who).await?;
        ensure!(me.worker.agent.is_some(), NOT_KNOWN_YET);
        let seat = Seat::coder(&f, &me);
        self.change(|s| {
            ask(s, &seat, question)?;
            board_view::asked(s, &f, &seat, question);
            Ok(())
        })
        .await?;
        Ok("The lead has your question. Stop here: the answer is typed to you.".into())
    }

    pub async fn report_done(&self, who: &CoderId, summary: &str) -> Result<String> {
        let (f, t) = self.coder_task(who).await?;
        ensure!(t.worker.question.is_none(), "your question is still waiting for the lead");
        ensure!(t.phase == Phase::Coding, "your work is already with the reviewers");
        let agent = t.worker.agent.context(NOT_KNOWN_YET)?;
        let lead = self.store.read(|s| s.lead(&f.lead).cloned()).await?;
        self.check_git_settings(&f.lead, &agent.path).await?;
        let commit = git::head(&agent.path).await?;
        ensure!(
            git::merge_base(&agent.path, &lead.target, &commit).await? != commit,
            "there is no new commit to review. Commit your work first"
        );
        ensure!(
            git::is_clean(&agent.path).await?,
            "you have uncommitted changes. Commit them, or remove what doesn't belong, and report again"
        );
        let settled = self
            .change(|s| {
                let me = Seat::coder(&f, f.task(&who.task)?);
                let t = s.feature_mut(&who.feature)?.task_mut(&who.task)?;
                t.worker.watch = Watch::default();
                t.worker.prompt = None;
                if t.settle(&commit, &lead.target) {
                    board_view::settled(s, &f, &me, &commit);
                    let text =
                        format!("The coder of {} ({}) has nothing left to change. merge is next.", me.task, f.id);
                    s.tell_lead(&f.lead, prompts::notice(&text));
                    return Ok(true);
                }
                let round = t.open_round(&commit, &lead.target, &f.reviewers)?.clone();
                let f = s.feature(&who.feature)?.clone();
                board_view::reported(s, &f, f.task(&who.task)?, &round, summary);
                Ok(false)
            })
            .await?;
        if settled {
            return Ok(format!("{commit} has its reviews already, so it is ready as it is. Stop here."));
        }
        Ok(format!(
            "The reviewers are checking {commit}. Stop here and change nothing: what they find is typed to you."
        ))
    }

    // Status.

    fn board_trouble(&self) -> Option<String> {
        let problem = self.board_problem.lock().unwrap();
        problem.as_ref().map(|p| format!("Board can't be reached, so nothing new starts: {}", p.why))
    }

    /// A `coord` command for the person to run.
    pub fn command(&self, args: &str) -> String {
        config::command(&self.home, args)
    }

    /// What runs and what waits for the person: for one lead, or for all.
    pub async fn status(&self, lead: Option<&str>) -> Value {
        let mut needs: Vec<String> = self.board_trouble().into_iter().collect();
        self.store
            .read(|s| {
                for a in s.open_questions().filter(|a| lead.is_none_or(|l| l == a.lead)) {
                    let question = a.question.lines().next().unwrap_or_default();
                    let approve = self.command(&format!("approve {}", a.id));
                    needs.push(format!("Question {}: {question} Answer in the chat, or run: {approve}", a.id));
                }
                let mut features = vec![];
                for f in s.features.iter().filter(|f| lead.is_none_or(|l| l == f.lead)) {
                    let tasks: Vec<_> = f.tasks.iter().map(|t| task_status(s, f, t, &mut needs)).collect();
                    features.push(json!({"id": f.id, "title": f.title, "state": f.state, "tasks": tasks}));
                }
                json!({"needs_you": needs, "features": features, "board": self.board.url()})
            })
            .await
    }
}

/// One task's line in `status`. It says which reviews are in, and never what they say.
fn task_status(s: &State, f: &Feature, t: &Task, needs: &mut Vec<String>) -> Value {
    let mut v = json!({"key": t.key, "title": t.title, "phase": t.phase, "coder": t.coder});
    if let Some(a) = &t.worker.agent {
        v["tab"] = json!(a.name);
    }
    let mut seats = vec![Seat::coder(f, t)];
    if let Some(r) = t.round() {
        v["round"] = json!(r.number);
        v["commit"] = json!(r.commit);
        for slot in r.by_provider() {
            let provider = slot.provider;
            let state = match (&slot.review, &slot.worker.question, &slot.worker.agent) {
                (Some(_), ..) => "received",
                (_, Some(_), _) => "asked a question",
                (_, _, Some(_)) => "working",
                _ => "starting",
            };
            v["reviews"][provider.slug()] = json!({"state": state});
            if let Some(a) = &slot.worker.agent {
                v["reviews"][provider.slug()]["tab"] = json!(a.name);
            }
            seats.push(Seat::reviewer(f, t, provider));
        }
    }
    for seat in seats {
        let Some(worker) = seat.find(s) else { continue };
        needs.extend(worker.question.iter().map(|q| format!("{seat} asks the lead: {q}")));
        needs.extend(worker.watch.attention.iter().map(|a| format!("{seat} {a}")));
    }
    if t.phase == Phase::Reviewed {
        needs.push(format!("{} ({}): all reviews are in, and it waits for a decision", t.key, f.id));
        v["open_blocking"] = json!(t.open_blockers().len());
    }
    if let Some(sha) = &t.merged {
        v["merged"] = json!(sha);
    }
    v
}
