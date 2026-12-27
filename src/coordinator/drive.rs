//! The background work: starts agents when their turn comes, watches them, collects reviews,
//! delivers messages, and stops agents whose work is over.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use super::seat::Seat;
use super::{COORDINATOR, Coordinator, ask, board_view, fresh_watch, new_token, new_uid, now, token_sha};
use crate::git;
use crate::model::{
    AgentRef, Feature, FeatureState, Lead, Phase, Provider, Recipient, Retired, State, Task, Watch, Worker,
};
use crate::prompts;
use crate::review::{Answer, ReviewFolder};
use crate::runner::{McpAccess, Place, StartSpec, WaitOutcome};

/// How long to pause before an idle agent is looked at again, or a failed step is repeated.
const PAUSE: Duration = Duration::from_secs(5);
/// How many pauses to take at once where nothing changes until a person does something.
const LONG: u32 = 12;
/// A wait that took this long means the agent was working.
const WORKED: Duration = Duration::from_secs(1);
const STOP_ATTEMPTS: u32 = 5;

#[derive(Debug, Clone)]
enum Job {
    Start(Seat),
    Watch(Seat),
    Deliver(Recipient),
    Stop(Retired),
}

impl Job {
    fn name(&self) -> String {
        match self {
            Job::Start(seat) | Job::Watch(seat) => seat.board_key(),
            Job::Deliver(to) => format!("deliver to {to:?}"),
            Job::Stop(r) => format!("stop {}", r.agent.id),
        }
    }
}

/// Everything the state calls for now. A start that failed is tried again after `retry_ms`, and
/// then ever more rarely.
fn jobs(s: &State, retry_ms: u64) -> Vec<Job> {
    let mut jobs: Vec<Job> = s.retired.iter().cloned().map(Job::Stop).collect();
    // One is enough for all of a recipient's letters, and repeats are left out when they start.
    jobs.extend(s.letters.iter().map(|l| Job::Deliver(l.to.clone())));
    // An agent starts only once Board shows its task, with everything before it done.
    let may_start = s.board_ops.is_empty();
    let mut add = |seat: Seat, w: &Worker| match &w.agent {
        Some(_) if w.question.is_none() => jobs.push(Job::Watch(seat)),
        None if may_start && now() >= w.watch.since + retry_ms * ((1 << w.watch.attempts.min(5)) - 1) => {
            jobs.push(Job::Start(seat));
        }
        _ => {}
    };
    for f in s.features.iter().filter(|f| f.state == FeatureState::Running) {
        for t in &f.tasks {
            match (t.phase, t.round()) {
                (Phase::Coding, _) => add(Seat::coder(f, t), &t.worker),
                (Phase::Reviewing, Some(round)) => {
                    round.pending().for_each(|slot| add(Seat::reviewer(f, t, slot.provider), &slot.worker));
                }
                _ => {}
            }
        }
    }
    jobs
}

impl Coordinator {
    /// Runs until the program ends.
    pub async fn run(self: Arc<Self>) {
        loop {
            if let Err(e) = self.tick().await {
                tracing::error!("{e:#}");
            }
            let pause = tokio::time::sleep(Duration::from_millis(self.config.timing.tick_ms));
            tokio::select! {
                () = pause => {}
                () = self.wake.notified() => {}
            }
        }
    }

    async fn tick(self: &Arc<Self>) -> Result<()> {
        self.sync_board().await;
        self.renew_claims().await?;
        let retry_ms = self.config.timing.nudge_ms;
        for job in self.store.read(|s| jobs(s, retry_ms)).await {
            let name = job.name();
            if !self.busy.lock().unwrap().insert(name.clone()) {
                continue;
            }
            let this = self.clone();
            tokio::spawn(async move {
                let result = match job {
                    Job::Start(seat) => this.start(&seat).await,
                    Job::Watch(seat) => this.watch(&seat).await,
                    Job::Deliver(to) => this.deliver(&to).await,
                    Job::Stop(retired) => this.stop(&retired).await,
                };
                if let Err(e) = result {
                    tracing::error!("{name}: {e:#}");
                    tokio::time::sleep(this.pause()).await;
                }
                this.busy.lock().unwrap().remove(&name);
                this.wake.notify_one();
            });
        }
        Ok(())
    }

    fn pause(&self) -> Duration {
        PAUSE.min(Duration::from_millis(self.config.timing.nudge_ms))
    }

    // Starting.

    async fn start(&self, seat: &Seat) -> Result<()> {
        let place = self.store.read(|s| {
            let f = s.feature(&seat.feature).ok()?;
            Some((f.lead.clone(), AgentRef::named(seat.agent_name(f, seat.find(s)?))))
        });
        let Some((lead, unheard)) = place.await else { return Ok(()) };
        match self.try_start(seat, &unheard.name).await {
            Ok(()) => Ok(()),
            Err(e) => {
                let why = format!("couldn't be started: {e:#}");
                self.store
                    .update(|s| {
                        let Some(w) = seat.find_mut(s) else {
                            // The plan was cancelled in the meantime. It may have started all the same.
                            s.retire(&lead, unheard, seat.reviewer.is_some());
                            return Ok(());
                        };
                        w.watch.attempts += 1;
                        w.watch.since = now();
                        set_attention(s, seat, Some(why))
                    })
                    .await
            }
        }
    }

    async fn try_start(&self, seat: &Seat, name: &str) -> Result<()> {
        let (f, t, lead) = self
            .store
            .read(|s| {
                let f = s.feature(&seat.feature)?;
                anyhow::Ok((f.clone(), f.task(&seat.task)?.clone(), s.lead(&f.lead)?.clone()))
            })
            .await?;
        // It may be there already, if the coordinator went down just after starting it.
        let agent = match self.runner.find(name).await? {
            Some(found) => found.agent,
            None => {
                let spec = match seat.reviewer {
                    None => self.coder_spec(name.into(), &f, &t, &lead).await?,
                    Some(provider) => self.reviewer_spec(name.into(), &f, &t, &lead, provider).await?,
                };
                self.runner.start(&spec).await?
            }
        };
        if seat.reviewer.is_some() && !self.runner.is_sandboxed(&agent).await? {
            self.runner.stop(&agent).await?;
            bail!(
                "Termic didn't use its own sandbox. If this project runs in Docker by default, turn that off in the \
                 project's settings in Termic"
            );
        }
        self.store
            .update(|s| {
                match seat.find_mut(s) {
                    Some(worker) => {
                        worker.agent = Some(agent);
                        worker.watch = fresh_watch();
                        board_view::taken(s, seat);
                        if seat.reviewer.is_none() {
                            board_view::say(s, &f, COORDINATOR, None, format!("{} works on {}.", t.coder, t.key));
                        }
                    }
                    // The plan was cancelled in the meantime.
                    None => s.retire(&f.lead, agent, seat.reviewer.is_some()),
                }
                Ok(())
            })
            .await
    }

    async fn coder_spec(&self, name: String, f: &Feature, t: &Task, lead: &Lead) -> Result<StartSpec> {
        let token = new_token();
        let sha = token_sha(&token);
        self.store
            .update(|s| {
                s.feature_mut(&f.id)?.task_mut(&t.key)?.token_sha = Some(sha);
                Ok(())
            })
            .await?;
        Ok(StartSpec {
            name,
            repo: lead.repo.clone(),
            provider: t.coder,
            prompt: prompts::coder(f, t),
            place: Place::NewWorktree { base: lead.target.clone() },
            mcp: Some(McpAccess { url: format!("{}/agent", self.config.url()), token }),
            sandboxed: false,
            yolo: true,
        })
    }

    async fn reviewer_spec(
        &self,
        name: String,
        f: &Feature,
        t: &Task,
        lead: &Lead,
        provider: Provider,
    ) -> Result<StartSpec> {
        self.check_isolation()?;
        let commit = &t.round().context("no round is open")?.commit;
        let path = self.review_folder(&name);
        let base = git::merge_base(&lead.repo, &lead.target, commit).await?;
        git::add_review_copy(&lead.repo, &path, commit, &base).await?;
        ReviewFolder(path.clone()).clear();
        Ok(StartSpec {
            name,
            repo: lead.repo.clone(),
            provider,
            prompt: prompts::reviewer(f, t, &base),
            place: Place::Existing { path },
            mcp: None,
            sandboxed: true,
            yolo: true,
        })
    }

    /// The folder a reviewer works in.
    fn review_folder(&self, agent: &str) -> PathBuf {
        self.home.join("worktrees").join(agent)
    }

    // Watching.

    /// Follows one agent until its seat is empty or it asked something.
    async fn watch(&self, seat: &Seat) -> Result<()> {
        let timing = &self.config.timing;
        let nudge_after = Duration::from_millis(timing.nudge_ms);
        let mut idle_since = Instant::now();
        loop {
            let began = Instant::now();
            let Some((agent, _)) = self.watched(seat).await else { return Ok(()) };
            let outcome = self.runner.wait(&agent.id, Duration::from_secs(timing.wait_secs)).await;
            if began.elapsed() > WORKED {
                idle_since = Instant::now();
            }
            let mut reminder = prompts::remind_coder();
            if seat.reviewer.is_some() && !matches!(outcome, Ok(WaitOutcome::Running)) {
                match self.collect(seat, &agent).await? {
                    None => return Ok(()),
                    Some(problem) => reminder = prompts::remind_reviewer(&problem),
                }
            }
            let outcome = match outcome {
                Ok(outcome) => Ok(outcome),
                Err(e) => match self.runner.find(&agent.id).await {
                    Ok(found) if seat.reviewer.is_some() && found.as_ref().is_none_or(|f| !f.open) => {
 return self.replace(seat, agent).await;
 }
                    Ok(None) => Err(
                        "was archived in Termic. Its branch is still there. To go on, cancel the plan and draft a new one"
                            .to_string(),
                    ),
                    // Its tab was closed. A reminder opens it again.
                    Ok(Some(found)) if !found.open => Ok(WaitOutcome::Stopped),
                    _ => Err(format!("can't be watched: {e:#}")),
                },
            };
            let Some((_, watch)) = self.watched(seat).await else { return Ok(()) };
            let idle = idle_since.elapsed().min(Duration::from_millis(now().saturating_sub(watch.since)));
            let attention = match outcome {
                Ok(WaitOutcome::Running) => None,
                Ok(WaitOutcome::NeedsInput) => Some("waits for input".to_string()),
                Err(why) => Some(why),
                Ok(WaitOutcome::Stopped) if watch.attempts >= timing.max_nudges => {
                    // Already reported, or about to be.
                    let told = watch.attention.is_some() || idle >= nudge_after;
                    told.then(|| "stopped with its work unfinished, and reminders didn't help".to_string())
                }
                Ok(WaitOutcome::Stopped) => {
                    if idle >= nudge_after {
                        self.remind(seat, agent, reminder).await?;
                    }
                    None
                }
            };
            let pause = if attention.is_some() { self.pause() * LONG } else { self.pause() };
            if attention != watch.attention {
                self.change(|s| set_attention(s, seat, attention)).await?;
            }
            tokio::time::sleep(pause).await;
        }
    }

    /// The agent in this seat, while it is there and hasn't asked anything.
    async fn watched(&self, seat: &Seat) -> Option<(AgentRef, Watch)> {
        self.store
            .read(|s| {
                let w = seat.find(s).filter(|w| w.question.is_none())?;
                Some((w.agent.clone()?, w.watch.clone()))
            })
            .await
    }

    /// Has another reviewer take over from one that is gone.
    async fn replace(&self, seat: &Seat, gone: AgentRef) -> Result<()> {
        self.change(|s| {
            let lead = s.feature(&seat.feature)?.lead.clone();
            if let Some(w) = seat.find_mut(s) {
                let watch = Watch { since: now(), attempts: w.replaced, attention: None };
                *w = Worker { replaced: w.replaced + 1, suffix: format!("-{}", new_uid()), watch, ..Worker::default() };
                s.retire(&lead, gone, true);
            }
            Ok(())
        })
        .await
    }

    async fn remind(&self, seat: &Seat, agent: AgentRef, text: String) -> Result<()> {
        self.change(|s| {
            if let Some(w) = seat.find_mut(s) {
                w.watch.attempts += 1;
                w.watch.since = now();
                s.tell(seat.recipient(agent), text);
            }
            Ok(())
        })
        .await
    }

    // Reviews.

    /// Takes a finished review or a question from a reviewer's folder. When neither is there, it
    /// returns what is wrong with the review.
    async fn collect(&self, seat: &Seat, agent: &AgentRef) -> Result<Option<String>> {
        let provider = seat.reviewer.context("not a reviewer")?;
        let wanted = self
            .store
            .read(|s| {
                seat.find(s)?;
                let t = s.feature(&seat.feature).ok()?.task(&seat.task).ok()?;
                Some((t.round()?.commit.clone(), t.previous_ids()))
            })
            .await;
        // The plan was cancelled in the meantime.
        let Some((commit, previous)) = wanted else { return Ok(None) };
        let answer = match ReviewFolder(agent.path.clone()).read(&commit, &previous) {
            Ok(answer) => answer,
            Err(problem) => return Ok(Some(format!("{problem:#}"))),
        };
        self.store
            .update(|s| {
                let review = match answer {
                    Answer::Review(review) if seat.find(s).is_some() => review,
                    Answer::Review(_) => return Ok(()),
                    Answer::Question(question) => return ask(s, seat, &question),
                };
                let t = s.feature_mut(&seat.feature)?.task_mut(&seat.task)?;
                t.submit_review(provider, review)?;
                let agent = t.slot_mut(provider).and_then(|slot| std::mem::take(&mut slot.worker).agent);
                let t = t.clone();
                let f = s.feature(&seat.feature)?.clone();
                if let Some(agent) = agent {
                    s.retire(&f.lead, agent, true);
                }
                board_view::reviewed(s, seat);
                if t.phase == Phase::Reviewed {
                    board_view::opened(s, &f, &t)?;
                    s.tell_lead(&f.lead, prompts::reviews_are_in(&f, &t));
                }
                Ok(())
            })
            .await?;
        Ok(None)
    }

    // Delivering.

    /// Types a recipient's messages into its tab, in order.
    async fn deliver(&self, to: &Recipient) -> Result<()> {
        let mut failed = 0;
        loop {
            let next = self
                .store
                .read(|s| {
                    let agent = match to {
                        Recipient::Coder(agent) | Recipient::Reviewer(agent) => Some(agent.clone()),
                        Recipient::Lead(id) => s.lead(id).ok().and_then(|l| l.agent.clone()),
                    };
                    Some((s.letters.iter().find(|l| l.to == *to)?.text.clone(), agent))
                })
                .await;
            let Some((text, agent)) = next else { return Ok(()) };
            let sent = match agent {
                Some(agent) => self.runner.send(&agent.id, &text, !matches!(to, Recipient::Reviewer(_))).await,
                None => Err(anyhow::anyhow!("no lead is running")),
            };
            if let Err(e) = sent {
                if failed == 0 {
                    tracing::warn!("couldn't deliver a message, and will keep trying: {e:#}");
                }
                failed += 1;
                tokio::time::sleep(self.pause() * LONG.min(failed)).await;
                continue;
            }
            self.store
                .update(|s| {
                    if let Some(i) = s.letters.iter().position(|l| l.to == *to && l.text == text) {
                        s.letters.remove(i);
                    }
                    Ok(())
                })
                .await?;
        }
    }

    // Stopping.

    async fn stop(&self, retired: &Retired) -> Result<()> {
        let result = self.try_stop(retired).await;
        let attempts = retired.attempts + 1;
        self.store
            .update(|s| {
                let Some(i) = s.retired.iter().position(|r| r.agent == retired.agent) else { return Ok(()) };
                match &result {
                    Ok(()) => drop(s.retired.remove(i)),
                    Err(e) => {
                        tracing::warn!("couldn't stop {}: {e:#}", retired.agent.name);
                        s.retired[i].attempts = attempts;
                        if attempts == STOP_ATTEMPTS {
                            let tab = &retired.agent.name;
                            let text = format!("The Termic tab {tab} can't be closed yet: {e:#}. It is tried again.");
                            s.tell_lead(&retired.lead, prompts::notice(&text));
                        }
                    }
                }
                Ok(())
            })
            .await?;
        if result.is_err() {
            tokio::time::sleep(self.pause() * LONG.min(attempts)).await;
        }
        Ok(())
    }

    async fn try_stop(&self, retired: &Retired) -> Result<()> {
        let agent = &retired.agent;
        if retired.review_of.is_none()
            && let Some(found) = self.runner.find(&agent.id).await?
            && found.agent.path.exists()
        {
            // Stopping it deletes its worktree.
            let path = &found.agent.path;
            ensure!(git::is_clean(path).await?, "{} has uncommitted work", path.display());
        }
        self.runner.stop(agent).await?;
        if let Some(repo) = &retired.review_of {
            git::remove_review_copy(repo, &self.review_folder(&agent.name)).await?;
        }
        Ok(())
    }
}

/// Notes why somebody should look at an agent, or that nobody has to any more. The lead hears
/// about each new reason once.
fn set_attention(s: &mut State, seat: &Seat, why: Option<String>) -> Result<()> {
    let Some(worker) = seat.find_mut(s) else { return Ok(()) };
    if worker.watch.attention == why {
        return Ok(());
    }
    worker.watch.attention = why.clone();
    let tab = worker.agent.as_ref().map(|a| format!(" Its Termic tab is {}.", a.name)).unwrap_or_default();
    if let Some(why) = why {
        let lead = s.feature(&seat.feature)?.lead.clone();
        s.tell_lead(&lead, prompts::notice(&format!("{seat} {why}.{tab}")));
    }
    Ok(())
}
