//! What the lead, the coders and the person can ask for.
//!
//! Every command changes the saved state, and with it what Board and other agents should hear. The
//! background work in [`drive`] then does what the state calls for, so a crash loses nothing.

mod board_sync;
mod board_view;
mod drive;
mod panel;
mod seat;

use std::collections::{BTreeSet, HashSet};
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
    Action, Approval, Feature, FeatureState, FindingStatus, LEAD, Lead, MERGED_WITH, Phase, PlanDraft, Provider,
    Recipient, Round, State, Task, Watch, new_uid,
};
use crate::past;
use crate::prompts;
use crate::review::{ReviewFolder, Severity};
use crate::runner::{AgentRunner, Defaults, McpAccess, Place, StartSpec};
use crate::server::{Accept, LeadThere};
use crate::store::Store;
use crate::text::plain;
use seat::Seat;

/// The profile the coordinator writes under on Board.
const COORDINATOR: &str = "coordinator";
const NO_SANDBOX: &str = "Termic didn't use its own sandbox. If this project runs in Docker by default, turn that off \
                          in the project's settings in Termic";
/// How many finished plans `status` lists, and how many past tasks a search finds.
const PAST_SHOWN: usize = 10;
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

fn names(providers: &[Provider]) -> String {
    providers.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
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
    let worker = seat.find_mut(s).context("your work is reported. The lead writes to you when something is left")?;
    ensure!(worker.question.is_none(), "your last question is still waiting for the lead");
    worker.question = Some(question.into());
    let lead = s.feature(&seat.feature)?.lead.clone();
    s.tell_lead(&lead, prompts::question(&seat.feature, &seat.address(), question));
    Ok(())
}

/// Passes a message on to another coder. One that has reported gets it when its work comes back,
/// because it shouldn't start on anything now, and the lead hears about it.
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
            if t.phase == Phase::Coding
                && let Some(coder) = t.worker.agent.clone()
            {
                t.worker.watch = fresh_watch();
                s.tell(Recipient::Coder(coder), prompts::accepted(finding));
            }
            let f = s.feature(feature)?.clone();
            let text = format!("The person accepted {finding} in {task} as it is: {reason}");
            board_view::say(s, &f, COORDINATOR, None, text);
        }
        Action::Merge { .. } => {}
    }
    Ok(())
}

fn started_text(feature: &str) -> String {
    format!("{feature} has started. Messages arrive here when something needs you.")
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

    /// Whether the person agreed to have this feature's tasks merged without a question for each.
    fn merges_unasked(&self, f: &Feature) -> bool {
        f.auto_merge || self.config.auto_merge
    }

    /// Who may review: those in the settings, without the ones that aren't there.
    async fn reviewers(&self) -> Result<Vec<Provider>> {
        let mut reviewers = self.config.reviewers.clone();
        if self.config.only_available_agents {
            let there = self.runner.available().await?;
            reviewers.retain(|r| there.contains(r));
        }
        Ok(reviewers)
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
    /// `accept` is about the repository's git settings as they are now.
    pub async fn add_lead(&self, repo: PathBuf, target: Option<String>, accept: Accept) -> Result<LeadThere> {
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
        // Each worktree lists those of the repository too.
        let new: BTreeSet<_> = settings.iter().filter(|s| before.is_some_and(|b| !b.contains(s))).collect();
        let count = new.len();
        let new: String = new.into_iter().map(|s| format!("\n{s:?}")).collect();
        let changed = (count > 0).then(|| {
            format!(
                "{count} git setting(s) of the repository changed since the lead was started, and an agent may have \
                 done that:\n{new}"
            )
        });
        let accept = match accept {
            Accept::Nothing => false,
            Accept::All => true,
            Accept::Shown(text) => changed.as_ref() == Some(&text),
        };
        let accepted = match &changed {
            Some(_) if accept => format!("\n\nThese git settings are accepted:\n{new}"),
            _ => String::new(),
        };
        let changed = changed.filter(|_| !accept);
        if let Some(lead) = &known {
            // Without an id, the coordinator went down while Termic opened the tab.
            let agent = lead.agent.as_ref().map_or_else(|| lead_tab(lead), |a| a.id.clone());
            if let Some(found) = self.runner.find(&agent).await? {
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
                self.show(&agent).await;
                let said = format!("The lead for this repository {how}, in the Termic tab {tab}.{accepted}");
                return Ok(LeadThere { said: Some(said), changed });
            }
        }
        let target =
            target.or(current).context("no branch is checked out. Name the one to merge into with --target")?;
        if changed.is_some() {
            return Ok(LeadThere { said: None, changed });
        }
        let Defaults { sandbox, yolo } = self.runner.defaults(&repo).await?.for_worker();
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
                sandbox,
                yolo,
                edits: false,
            })
            .await?;
        if !self.runner.is_sandboxed(&agent, sandbox).await? {
            self.runner.stop(&agent).await?;
            self.runner.remove(&agent).await?;
            bail!(NO_SANDBOX);
        }
        let (id, name) = (agent.id.clone(), agent.name.clone());
        self.change(|s| {
            if let Some(l) = s.leads.iter_mut().find(|l| l.id == lead.id) {
                l.agent = Some(agent);
            }
            Ok(())
        })
        .await?;
        self.show(&id).await;
        let said = format!("The lead is running in the Termic tab {name}. It merges into {}.{accepted}", lead.target);
        Ok(LeadThere { said: Some(said), changed: None })
    }

    /// Brings a lead's tab to the front. It is there without that too.
    async fn show(&self, agent: &str) {
        if let Err(e) = self.runner.show(agent).await {
            tracing::warn!("its tab didn't come to the front: {e:#}");
        }
    }

    // The plan.

    pub async fn draft_plan(&self, lead: &str, draft: PlanDraft) -> Result<Value> {
        let only = self.config.only_available_agents;
        let there = if only { self.runner.available().await? } else { Provider::ALL.to_vec() };
        let feature = self
            .store
            .update(|s| {
                let id = format!("f{}", s.features.len() + 1);
                let f = Feature::from_draft(id, new_uid(), lead.into(), draft)?;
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
            "merges_without_asking": self.merges_unasked(&feature),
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
            for t in f.tasks.iter_mut().filter(|t| t.phase != Phase::Merged) {
                // One that was opened again is what it was before.
                t.phase = if t.merged.is_some() { Phase::Merged } else { Phase::Cancelled };
                if let Some(coder) = t.worker.agent.take() {
                    t.archived = Some(coder);
                }
            }
            let all_merged = f.tasks.iter().all(|t| t.phase == Phase::Merged);
            f.state = if all_merged { FeatureState::Done } else { FeatureState::Cancelled };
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

    /// What to say when the person has approved this meanwhile, in the panel for example, while the chat
    /// was still asking: the plan's start, or the merge of `task`.
    pub async fn approved_before(&self, lead: &str, feature: &str, task: Option<&str>) -> Option<String> {
        self.store
            .read(|s| {
                let f = owned(s, lead, feature).ok()?;
                let Some(task) = task else {
                    return (f.state == FeatureState::Running).then(|| format!("{feature} has already started."));
                };
                let t = f.task(task).ok().filter(|t| t.phase == Phase::Merged)?;
                Some(format!("{task} is already merged, as {}.", t.merged.as_deref()?))
            })
            .await
    }

    /// Starts a plan, or nothing when the person has to be asked. A yes to a plan that merges without a
    /// question covers those merges, so that one only they can start.
    pub async fn start_unasked(&self, lead: &str, feature: &str) -> Option<Result<String>> {
        let must_ask = |f: &Feature| self.config.ask_before_start || f.auto_merge && !self.config.auto_merge;
        let target = self
            .store
            .read(|s| {
                let free = owned(s, lead, feature).is_ok_and(|f| !must_ask(f));
                free.then(|| s.lead(lead).ok().map(|l| l.target.clone())).flatten()
            })
            .await?;
        let action = Action::Start { feature: feature.into(), target };
        let started = self
            .change(|s| {
                s.check(&action)?;
                // One that was asked before this was turned off.
                s.approvals.retain(|a| !matches!(&a.action, Action::Start { feature: f, .. } if f == feature));
                carry_out(s, &action)
            })
            .await;
        Some(started.map(|()| started_text(feature)))
    }

    pub async fn propose_start(&self, lead: &str, feature: &str) -> Result<Approval> {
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
                let target = s.lead(lead)?.target.clone();
                q += "\n\nThe lead decides how the work is reviewed, as your instructions say. ";
                q += &if self.merges_unasked(f) {
                    format!(
                        "Finished work is merged into {target} WITHOUT asking you again, unless a blocking finding is open."
                    )
                } else {
                    format!("You are asked before anything is merged into {target}.")
                };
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
        let reported = t.round().map(|r| r.commit.clone()).unwrap_or_default();
        t.merge_gate(&reported, true, &target)?;
        let agent = t.worker.agent.as_ref().context("the coder is gone")?;
        if !agent.path.exists() {
            // Its tab was archived. What was reported can't have changed.
            return Ok((t, reported, target));
        }
        self.check_git_settings(lead, &agent.path).await?;
        let clean = git::is_clean(&agent.path).await?;
        let commit = t.merge_gate(&git::head(&agent.path).await?, clean, &target)?;
        Ok((t, commit, target))
    }

    pub async fn propose_merge(&self, lead: &str, feature: &str, task: &str) -> Result<Approval> {
        let (t, commit, target) = self.mergeable(lead, feature, task).await?;
        let reviews: usize =
            t.rounds.iter().filter(|r| r.commit == commit && r.target == target).map(|r| r.reviews.len()).sum();
        let mut question = format!(
            "Merge {task} ({}) into {target}?\n\nReviews of commit {commit}: {}.",
            t.title,
            if reviews == 0 { "none".into() } else { reviews.to_string() }
        );
        for f in t.open_blockers() {
            question += &format!("\nA blocking finding is open, {}: {}", f.id, f.title);
        }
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

    /// Merges a task that the person agreed to have merged without a question. Nothing when they have to
    /// be asked.
    pub async fn merge_unasked(self: &Arc<Self>, lead: &str, feature: &str, task: &str) -> Option<Result<String>> {
        if !self.store.read(|s| owned(s, lead, feature).is_ok_and(|f| self.merges_unasked(f))).await {
            return None;
        }
        let (t, commit, target) = match self.mergeable(lead, feature, task).await {
            Ok(mergeable) => mergeable,
            Err(refused) => return Some(Err(refused)),
        };
        if !t.open_blockers().is_empty() {
            return None;
        }
        Some(self.merge_to_the_end(lead.into(), feature.into(), task.into(), commit, target, false).await)
    }

    /// On its own, because whoever waits for the answer may hang up. `asked` says that the person
    /// approved this very merge.
    async fn merge_to_the_end(
        self: &Arc<Self>,
        lead: String,
        feature: String,
        task: String,
        commit: String,
        target: String,
        asked: bool,
    ) -> Result<String> {
        let this = self.clone();
        tokio::spawn(async move { this.merge(&lead, &feature, &task, &commit, &target, asked).await }).await?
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
                let i = i.with_context(|| format!("question {id} has changed, or was answered elsewhere"))?;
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
            Action::Start { feature, .. } => Ok(started_text(&feature)),
            Action::Merge { feature, task, commit, target } => {
                self.merge_to_the_end(approval.lead, feature, task, commit, target, true).await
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

    async fn merge(
        &self,
        lead: &str,
        feature: &str,
        task: &str,
        commit: &str,
        target: &str,
        asked: bool,
    ) -> Result<String> {
        let _one_at_a_time = self.merging.lock().await;
        let (t, now, _) = self.mergeable(lead, feature, task).await?;
        ensure!(now == commit, "the coder reported another commit meanwhile");
        ensure!(
            asked || t.open_blockers().is_empty(),
            "a blocking finding is open. Call merge again to ask the person"
        );
        let (l, f) = self.store.read(|s| anyhow::Ok((s.lead(lead)?.clone(), s.feature(feature)?.clone()))).await?;
        let trailer = format!("Coordinator-Task: {}/{task}", f.channel());
        let message = format!("Merge {task}: {}\n\n{}\n\n{trailer}", t.title, f.title);
        self.check_git_settings(lead, &l.repo).await?;
        if let Some(dir) = git::worktree_of(&l.repo, target).await?.filter(|dir| dir.exists()) {
            self.check_git_settings(lead, &dir).await?;
        }
        let files = git::changed_files(&l.repo, &git::merge_base(&l.repo, target, commit).await?, commit).await?;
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
                // The question named them, and a yes accepted them.
                for finding in t.findings.iter_mut().filter(|f| f.is_open(Severity::Blocking)) {
                    finding.status = FindingStatus::Waived { reason: MERGED_WITH.into() };
                }
                t.phase = Phase::Merged;
                t.merged = Some(merged.clone());
                t.files.extend(files);
                t.files.sort();
                t.files.dedup();
                let coder = t.worker.agent.take();
                t.archived = coder.clone();
                f.release_tasks();
                let finished = f.is_over();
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
                    "report": t.report,
                    "round": round.number,
                    "commit": round.commit,
                    "reviews": reviews,
                    "open_blocking": t.open_blockers(),
                    "open_minor": t.open_minor(),
                }))
            })
            .await
    }

    /// Has reviewers look at what the coder reported: these, or all there are.
    pub async fn start_reviews(
        &self,
        lead: &str,
        feature: &str,
        task: &str,
        mut reviewers: Vec<Provider>,
        brief: Option<String>,
    ) -> Result<String> {
        self.check_isolation()?;
        let there = self.reviewers().await?;
        ensure!(!there.is_empty(), "none of the reviewers in config.toml is available in Termic");
        if reviewers.is_empty() {
            reviewers.clone_from(&there);
        }
        if let Some(missing) = reviewers.iter().find(|r| !there.contains(r)) {
            bail!("{missing} can't review here. The person allows: {}", names(&there));
        }
        // A merge that has begun is finished first.
        let _no_merge = self.merging.lock().await;
        let (round, who) = self
            .change(|s| {
                owned(s, lead, feature)?;
                let round = s.feature_mut(feature)?.task_mut(task)?.start_reviews(&reviewers, brief)?.clone();
                s.withdraw_merge(feature, task);
                let f = s.feature(feature)?.clone();
                board_view::reviews_started(s, &f, f.task(task)?, &round);
                Ok((round.number, round.by_provider().map(|slot| slot.provider).collect::<Vec<_>>()))
            })
            .await?;
        Ok(format!(
            "{} review {task}, round {round}. None of them sees another's work. A message arrives here when all reviews are in.",
            names(&who)
        ))
    }

    /// Goes on without the reviews that aren't in yet.
    pub async fn stop_reviews(&self, lead: &str, feature: &str, task: &str) -> Result<String> {
        self.change(|s| {
            owned(s, lead, feature)?;
            let before = s.feature(feature)?.clone();
            let stopped = s.feature_mut(feature)?.task_mut(task)?.stop_reviews()?;
            let f = s.feature(feature)?.clone();
            let (was, t) = (before.task(task)?, f.task(task)?);
            let mut seats = vec![];
            for slot in &stopped {
                let seat = Seat::reviewer(&before, was, slot.provider);
                if let Some(agent) = seat.agent(&before, &slot.worker) {
                    s.retire(lead, agent, true);
                }
                seats.push(seat);
            }
            board_view::reviews_stopped(s, &f, t, &seats);
            board_view::opened(s, &f, t)?;
            let left = t.round().map_or(0, |r| r.reviews.len());
            Ok(format!("{} reviews of {task} are stopped. {left} are in, and read_reviews shows them.", stopped.len()))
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
                s.withdraw_merge(feature, task);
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
        Ok(format!("{task} is back with its coder, with {count} findings. A message arrives here when it reports."))
    }

    // Past work.

    /// The past tasks that fit these words, files or commits best.
    pub async fn find_tasks(&self, lead: &str, query: &str) -> Value {
        self.store
            .read(|s| {
                let found = past::find(s, lead, query).into_iter().take(PAST_SHOWN).map(|(f, t)| {
                    json!({
                        "feature": f.id, "title": f.title, "task": t.key, "task_title": t.title, "phase": t.phase,
                        "merged": t.merged, "report": t.report, "files": t.files, "opened_again_for": t.reopened,
                    })
                });
                json!({
                    "tasks": found.collect::<Vec<_>>(),
                    "next": "When an issue belongs to a merged one, call reopen_task. Its coder still knows the work.",
                })
            })
            .await
    }

    /// Gives a merged task back to its coder, because of something that came up since.
    pub async fn reopen_task(&self, lead: &str, feature: &str, task: &str, issue: &str) -> Result<String> {
        self.change(|s| {
            let f = owned(s, lead, feature)?.clone();
            let before = f.task(task)?;
            let leaving = |r: &crate::model::Retired| before.archived.as_ref().is_some_and(|a| a.name == r.agent.name);
            ensure!(!s.retired.iter().any(leaving), "its coder's tab is still being closed. Try again in a moment");
            let f = s.feature_mut(feature)?;
            f.task_mut(task)?.reopen(issue)?;
            f.state = FeatureState::Running;
            // What the person agreed to was the plan, and not this.
            f.auto_merge = false;
            let f = f.clone();
            board_view::reopened(s, &f, f.task(task)?, issue);
            Ok(())
        })
        .await?;
        Ok(format!("{task} is open again, and its coder gets the issue. A message arrives here when it reports."))
    }

    // Conversation.

    pub async fn message_agent(&self, lead: &str, feature: &str, agent: &str, text: &str) -> Result<String> {
        ensure!(!text.trim().is_empty(), "the message is empty");
        self.change(|s| {
            let f = owned(s, lead, feature)?.clone();
            let seat = Seat::parse(&f, agent)?;
            let worker = seat
                .find_mut(s)
                .with_context(|| format!("{agent} isn't working now. request_changes sends a coder back to work"))?;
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
                t.decisions.push(decision);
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
        ensure!(t.phase == Phase::Coding, "you have already reported. The lead decides what is next");
        let agent = t.worker.agent.context(NOT_KNOWN_YET)?;
        let lead = self.store.read(|s| s.lead(&f.lead).cloned()).await?;
        self.check_git_settings(&f.lead, &agent.path).await?;
        let commit = git::head(&agent.path).await?;
        ensure!(
            git::merge_base(&agent.path, &lead.target, &commit).await? != commit,
            "there is no new commit. Commit your work first. If nothing has to change, call ask_lead and say why"
        );
        ensure!(
            git::is_clean(&agent.path).await?,
            "you have uncommitted changes. Commit them, or remove what doesn't belong, and report again"
        );
        self.change(|s| {
            let me = Seat::coder(&f, f.task(&who.task)?);
            let t = s.feature_mut(&who.feature)?.task_mut(&who.task)?;
            t.worker.watch = Watch::default();
            t.worker.prompt = None;
            let new = t.report(&commit, &lead.target, summary)?;
            let text = prompts::reported(&f.id, t, new);
            board_view::reported(s, &f, &me, &commit, summary);
            s.tell_lead(&f.lead, text);
            Ok(())
        })
        .await?;
        Ok(format!(
            "The lead has your report on {commit}. Stop here and change nothing: what is left to do is typed to you."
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
                let theirs: Vec<_> = s.features.iter().filter(|f| lead.is_none_or(|l| l == f.lead)).collect();
                let over = |f: &Feature| matches!(f.state, FeatureState::Done | FeatureState::Cancelled);
                // find_tasks has the older ones.
                let old = theirs.iter().filter(|f| over(f)).count().saturating_sub(PAST_SHOWN);
                let old: Vec<_> = theirs.iter().filter(|f| over(f)).take(old).map(|f| &f.id).collect();
                for f in theirs.iter().filter(|f| !old.contains(&&f.id)) {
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
    if t.phase == Phase::Reported {
        needs.push(format!("{} ({}): its coder is done, and the lead decides what is next", t.key, f.id));
        v["open_blocking"] = json!(t.open_blockers().len());
    }
    if let Some(sha) = &t.merged {
        v["merged"] = json!(sha);
    }
    v
}
