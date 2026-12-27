//! The background work: starts agents when their turn comes, watches them, collects reviews, and
//! stops agents whose work is over.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use super::{
    COORDINATOR, Coordinator, code_key, current_round, fresh_watch, new_token, now, retire, review_key, say, token_sha,
};
use crate::board::{BoardError, LEASE};
use crate::git;
use crate::model::{
    AgentRef, BoardOp, Feature, FeatureState, HeldClaim, Phase, Provider, Retired, ReviewSlot, RoundProgress, State,
    Watch,
};
use crate::prompts::{self, QUESTION_FILE, REVIEW_FILE};
use crate::review::{MAX_FILE_BYTES, ReviewDoc};
use crate::runner::{Place, StartSpec, WaitOutcome};

/// The longest pause before an idle agent is looked at again, or a failed step is repeated.
const MAX_PAUSE: Duration = Duration::from_secs(5);
/// A wait that took this long means the agent was working.
const WORKED: Duration = Duration::from_secs(1);
const STOP_ATTEMPTS: u32 = 5;

/// An agent's place in the plan: a coder, or a reviewer of one round.
#[derive(Debug, Clone, PartialEq)]
struct Seat {
    feature: String,
    task: String,
    reviewer: Option<(u32, Provider)>,
}

#[derive(Debug, Clone)]
enum Job {
    Start(Seat),
    Watch(Seat),
    Stop(Retired),
}

impl Job {
    fn name(&self) -> String {
        match self {
            Job::Start(seat) | Job::Watch(seat) => format!("{seat:?}"),
            Job::Stop(r) => format!("stop {}", r.agent.id),
        }
    }
}

/// The parts of the state that belong to a seat that is in use.
struct Occupied<'a> {
    agent: &'a mut Option<AgentRef>,
    question: &'a Option<String>,
    watch: &'a mut Watch,
}

impl Seat {
    /// This seat, unless the plan has moved on.
    fn find<'a>(&self, f: &'a mut Feature) -> Option<Occupied<'a>> {
        if f.state != FeatureState::Running {
            return None;
        }
        let t = f.task_mut(&self.task).ok()?;
        match self.reviewer {
            None if t.phase == Phase::Coding => {
                Some(Occupied { agent: &mut t.agent, question: &t.question, watch: &mut t.watch })
            }
            Some((round, provider)) if t.phase == Phase::Reviewing && t.round()?.number == round => {
                let ReviewSlot { agent, question, watch, review: None, .. } = t.slot_mut(provider)? else {
                    return None;
                };
                Some(Occupied { agent, question, watch })
            }
            _ => None,
        }
    }

    fn describe(&self) -> String {
        match self.reviewer {
            None => format!("the coder of {} ({})", self.task, self.feature),
            Some((_, p)) => format!("the {p} reviewer of {} ({})", self.task, self.feature),
        }
    }

    /// What `message_agent` calls it.
    fn address(&self) -> String {
        match self.reviewer {
            None => self.task.clone(),
            Some((_, p)) => format!("{}/{}", self.task, p.slug()),
        }
    }
}

/// Everything the state calls for now.
fn jobs(s: &State, retry_after: u64) -> Vec<Job> {
    let mut jobs: Vec<Job> = s.retired.iter().cloned().map(Job::Stop).collect();
    // An agent starts only once Board shows its task, with everything before it done.
    let may_start = s.board_ops.is_empty();
    let mut add = |seat: Seat, agent: &Option<AgentRef>, question: &Option<String>, watch: &Watch| match agent {
        Some(_) if question.is_none() => jobs.push(Job::Watch(seat)),
        None if may_start && (watch.attention.is_none() || now() > watch.since + retry_after) => {
            jobs.push(Job::Start(seat))
        }
        _ => {}
    };
    for f in s.features.iter().filter(|f| f.state == FeatureState::Running) {
        for t in &f.tasks {
            let seat = |reviewer| Seat { feature: f.id.clone(), task: t.key.clone(), reviewer };
            match (t.phase, t.round()) {
                (Phase::Coding, _) => add(seat(None), &t.agent, &t.question, &t.watch),
                (Phase::Reviewing, Some(round)) => {
                    for r in round.reviews.iter().filter(|r| r.review.is_none()) {
                        add(seat(Some((round.number, r.provider))), &r.agent, &r.question, &r.watch);
                    }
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
        self.release_tasks().await?;
        let retry_after = self.config.timing.nudge_ms;
        for job in self.store.read(|s| jobs(s, retry_after)).await {
            let name = job.name();
            if !self.busy.lock().unwrap().insert(name.clone()) {
                continue;
            }
            let this = self.clone();
            tokio::spawn(async move {
                match job {
                    Job::Start(seat) => this.start(&seat).await,
                    Job::Watch(seat) => this.watch(&seat).await,
                    Job::Stop(retired) => this.stop(&retired).await,
                }
                this.busy.lock().unwrap().remove(&name);
                this.wake.notify_one();
            });
        }
        Ok(())
    }

    fn pause(&self) -> Duration {
        MAX_PAUSE.min(Duration::from_millis(self.config.timing.nudge_ms))
    }

    /// Lets tasks begin once everything they need is merged.
    async fn release_tasks(&self) -> Result<()> {
        fn ready(f: &Feature) -> Vec<String> {
            let merged = |key: &String| f.task(key).is_ok_and(|t| t.phase == Phase::Merged);
            let waiting = f.tasks.iter().filter(|t| t.phase == Phase::Waiting && t.needs.iter().all(merged));
            waiting.map(|t| t.key.clone()).collect()
        }
        let running = |f: &&Feature| f.state == FeatureState::Running;
        if self.store.read(|s| s.features.iter().filter(running).all(|f| ready(f).is_empty())).await {
            return Ok(());
        }
        self.store
            .update(|s| {
                for f in s.features.iter_mut().filter(|f| f.state == FeatureState::Running) {
                    for key in ready(f) {
                        f.task_mut(&key)?.phase = Phase::Coding;
                    }
                }
                Ok(())
            })
            .await
    }

    async fn renew_claims(&self) -> Result<()> {
        let due = now().saturating_sub(LEASE.as_millis() as u64 / 4);
        let old: Vec<_> = self
            .store
            .read(|s| s.claims.iter().filter(|(_, h)| h.renewed < due).map(|(k, h)| (k.clone(), h.clone())).collect())
            .await;
        for (key, mut held) in old {
            let Ok(id) = self.board_id(&key).await else { continue };
            let renewed = match self.board.renew(&id, &held.who, &held.claim).await {
                // The lease ran out while the coordinator was away.
                Err(BoardError::Refused { .. }) => self.board.claim(&id, &held.who).await.map(|c| held.claim = c),
                other => other,
            };
            if let Err(e) = renewed {
                tracing::warn!("couldn't renew the claim on {key}: {e}");
                continue;
            }
            held.renewed = now();
            self.store
                .update(|s| {
                    if let Some(h) = s.claims.get_mut(&key) {
                        *h = held;
                    }
                    Ok(())
                })
                .await?;
        }
        Ok(())
    }

    // Starting.

    async fn start(self: &Arc<Self>, seat: &Seat) {
        if let Err(e) = self.try_start(seat).await {
            self.set_attention(seat, Some(format!("couldn't be started: {e:#}"))).await;
        }
    }

    async fn try_start(self: &Arc<Self>, seat: &Seat) -> Result<()> {
        let (f, t, lead) = self
            .store
            .read(|s| {
                let f = s.feature(&seat.feature)?;
                anyhow::Ok((f.clone(), f.task(&seat.task)?.clone(), s.lead(&f.lead)?.clone()))
            })
            .await?;
        let (name, key, profile) = match seat.reviewer {
            None => (f.coder_name(&t.key), code_key(&f, &t.key, current_round(&t)), f.coder_profile(&t.key)),
            Some((round, p)) => {
                (f.reviewer_name(&t.key, round, p), review_key(&f, &t.key, round, p), f.reviewer_profile(&t.key, p))
            }
        };
        self.take_task(&key, &profile).await?;
        // It may be there already, if the coordinator went down just after starting it.
        let agent = match self.runner.find(&name, &lead.repo).await? {
            Some(agent) => agent,
            None => {
                let mut spec = StartSpec {
                    name,
                    repo: lead.repo.clone(),
                    provider: t.coder,
                    prompt: prompts::coder(&f, &t),
                    place: Place::NewWorktree { base: lead.target.clone() },
                    mcp: None,
                    sandboxed: false,
                    yolo: true,
                };
                match seat.reviewer {
                    None => {
                        let token = new_token();
                        let sha = token_sha(&token);
                        self.store
                            .update(|s| {
                                s.feature_mut(&f.id)?.task_mut(&t.key)?.token_sha = Some(sha);
                                Ok(())
                            })
                            .await?;
                        spec.mcp = Some(self.mcp_access("agent", token));
                    }
                    Some((_, provider)) => {
                        let commit = &t.round().context("no round is open")?.commit;
                        let path = self.home.join("worktrees").join(&spec.name);
                        git::add_review_worktree(&lead.repo, &path, commit).await?;
                        for file in [REVIEW_FILE, QUESTION_FILE] {
                            // One that is part of the commit isn't this reviewer's.
                            let _ = std::fs::remove_file(path.join(file));
                        }
                        let base = git::merge_base(&lead.repo, &lead.target, commit).await?;
                        spec.provider = provider;
                        spec.prompt = prompts::reviewer(&f, &t, &base);
                        spec.place = Place::Existing { path };
                        spec.sandboxed = true;
                    }
                }
                self.runner.start(&spec).await?
            }
        };
        self.store
            .update(|s| {
                match seat.find(s.feature_mut(&f.id)?) {
                    Some(place) => {
                        *place.agent = Some(agent);
                        *place.watch = fresh_watch();
                        if seat.reviewer.is_none() {
                            say(s, &f, COORDINATOR, None, format!("{} works on {}.", t.coder, t.key));
                        }
                    }
                    // The plan was cancelled in the meantime.
                    None => retire(s, &f, agent, seat.reviewer.is_some()),
                }
                Ok(())
            })
            .await
    }

    /// Claims a task on Board for the agent about to start. Board refuses while a task it needs
    /// is open.
    async fn take_task(&self, key: &str, who: &str) -> Result<()> {
        let id = self.board_id(key).await?;
        let claim = match self.board.claim(&id, who).await {
            Ok(claim) => claim,
            // Only this agent may take it, so it was taken by an earlier attempt to start.
            Err(BoardError::Refused { .. }) if self.board.task_state(&id).await? == "claimed" => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        self.store
            .update(|s| {
                s.claims.insert(key.into(), HeldClaim { who: who.into(), claim, renewed: now() });
                Ok(())
            })
            .await
    }

    // Watching.

    /// Follows one agent until its seat is empty or it asked something.
    async fn watch(self: &Arc<Self>, seat: &Seat) {
        let timing = &self.config.timing;
        let nudge_after = Duration::from_millis(timing.nudge_ms);
        let mut idle_since = Instant::now();
        loop {
            let began = Instant::now();
            let Some((agent, _)) = self.watched(seat).await else { return };
            let outcome = self.runner.wait(&agent.id, Duration::from_secs(timing.wait_secs)).await;
            if began.elapsed() > WORKED {
                idle_since = Instant::now();
            }
            let mut problem = None;
            if seat.reviewer.is_some() && !matches!(outcome, Ok(WaitOutcome::Running)) {
                match self.collect(seat, &agent).await {
                    Ok(()) => return,
                    Err(e) => problem = Some(format!("{e:#}")),
                }
            }
            let Some((_, watch)) = self.watched(seat).await else { return };
            let idle = idle_since.elapsed().min(Duration::from_millis(now().saturating_sub(watch.since)));
            let attention = match outcome {
                Ok(WaitOutcome::Running) => None,
                Ok(WaitOutcome::NeedsInput) => Some("waits for input in its Termic tab".to_string()),
                Err(e) => Some(format!("can't be watched: {e:#}")),
                Ok(WaitOutcome::Stopped) if watch.reminders >= timing.max_nudges => {
                    // Already reported, or about to be.
                    let told = watch.attention.is_some() || idle >= nudge_after;
                    told.then(|| "stopped with its work unfinished, and reminders didn't help".to_string())
                }
                Ok(WaitOutcome::Stopped) => {
                    if idle >= nudge_after {
                        self.remind(seat, &agent, problem).await;
                    }
                    None
                }
            };
            if attention != watch.attention {
                self.set_attention(seat, attention).await;
            }
            tokio::time::sleep(self.pause()).await;
        }
    }

    /// The agent in this seat, while it is there and hasn't asked anything.
    async fn watched(&self, seat: &Seat) -> Option<(AgentRef, Watch)> {
        self.store
            .read(|s| {
                let mut f = s.feature(&seat.feature).ok()?.clone();
                let place = seat.find(&mut f)?;
                Some((place.agent.clone().filter(|_| place.question.is_none())?, place.watch.clone()))
            })
            .await
    }

    async fn remind(&self, seat: &Seat, agent: &AgentRef, problem: Option<String>) {
        let text = match problem {
            Some(problem) => prompts::remind_reviewer(&problem),
            None => prompts::remind_coder(),
        };
        if let Err(e) = self.runner.send(&agent.id, &text).await {
            tracing::warn!("couldn't remind {}: {e:#}", agent.name);
        }
        let saved = self
            .store
            .update(|s| {
                if let Some(place) = seat.find(s.feature_mut(&seat.feature)?) {
                    place.watch.reminders += 1;
                    place.watch.since = now();
                }
                Ok(())
            })
            .await;
        if let Err(e) = saved {
            tracing::error!("{e:#}");
        }
    }

    /// Notes why somebody should look at an agent, or that nobody has to any more. The lead
    /// hears about each new reason once.
    async fn set_attention(self: &Arc<Self>, seat: &Seat, why: Option<String>) {
        let changed = self
            .store
            .update(|s| {
                let f = s.feature_mut(&seat.feature)?;
                let lead = f.lead.clone();
                let Some(place) = seat.find(f) else { return Ok(None) };
                place.watch.since = now();
                let before = std::mem::replace(&mut place.watch.attention, why.clone());
                Ok((before != why).then_some(lead))
            })
            .await;
        match (changed, why) {
            (Ok(Some(lead)), Some(why)) => {
                self.tell_lead(&lead, format!("[coordinator] {} {why}. status shows its tab.", seat.describe()));
            }
            (Err(e), _) => tracing::error!("{e:#}"),
            _ => {}
        }
    }

    // Reviews.

    /// Takes a finished review or a question from a reviewer's folder. The error says what is
    /// wrong with the review.
    async fn collect(self: &Arc<Self>, seat: &Seat, agent: &AgentRef) -> Result<()> {
        let (_, provider) = seat.reviewer.context("not a reviewer")?;
        let t = self.store.read(|s| s.feature(&seat.feature).and_then(|f| f.task(&seat.task).cloned())).await?;
        let commit = &t.round().context("no round is open")?.commit;
        let review = read_file(&agent.path.join(REVIEW_FILE)).and_then(|text| {
            ReviewDoc::parse(&text.with_context(|| format!("there is no {REVIEW_FILE}"))?, commit, &t.previous_ids())
        });
        let review = match review {
            Ok(review) => review,
            Err(problem) => {
                let question = read_file(&agent.path.join(QUESTION_FILE))?.filter(|q| !q.trim().is_empty());
                return self.take_question(seat, question.ok_or(problem)?).await;
            }
        };
        let complete = self
            .store
            .update(|s| {
                let t = s.feature_mut(&seat.feature)?.task_mut(&seat.task)?;
                let progress = t.submit_review(provider, review)?;
                let round = t.round().context("no round is open")?.number;
                let opened = if progress == RoundProgress::Complete { t.unsealed_reviews()? } else { vec![] };
                let done = t.slot_mut(provider).and_then(|slot| slot.agent.take());
                let f = s.feature(&seat.feature)?.clone();
                if let Some(agent) = done {
                    retire(s, &f, agent, true);
                }
                s.queue(BoardOp::Complete {
                    key: review_key(&f, &seat.task, round, provider),
                    who: f.reviewer_profile(&seat.task, provider),
                    result: "review received".into(),
                });
                for r in &opened {
                    say(s, &f, COORDINATOR, None, prompts::board_review(r));
                }
                Ok((!opened.is_empty()).then_some((f.lead, round)))
            })
            .await?;
        if let Some((lead, round)) = complete {
            let text = format!(
                "[coordinator] All three reviews of {} ({}, round {round}) are in. Call read_reviews and go through them with the person.",
                seat.task, seat.feature
            );
            self.tell_lead(&lead, text);
        }
        Ok(())
    }

    async fn take_question(self: &Arc<Self>, seat: &Seat, question: String) -> Result<()> {
        let (_, provider) = seat.reviewer.context("not a reviewer")?;
        let lead = self
            .store
            .update(|s| {
                let f = s.feature_mut(&seat.feature)?;
                let slot = f.task_mut(&seat.task)?.slot_mut(provider).context("no round is open")?;
                slot.question = Some(question.clone());
                Ok(f.lead.clone())
            })
            .await?;
        let how = format!("\n\nAnswer with message_agent: feature {}, agent {}.", seat.feature, seat.address());
        self.tell_lead(&lead, prompts::relayed(&seat.address(), &question) + &how);
        Ok(())
    }

    // Stopping.

    async fn stop(self: &Arc<Self>, retired: &Retired) {
        let result = self.try_stop(retired).await;
        if let Err(e) = &result {
            tracing::warn!("couldn't stop {}: {e:#}", retired.agent.name);
            tokio::time::sleep(self.pause()).await;
        }
        let saved = self
            .store
            .update(|s| {
                if let Some(r) = s.retired.iter_mut().find(|r| r.agent == retired.agent) {
                    r.attempts += 1;
                }
                s.retired.retain(|r| r.agent != retired.agent || (result.is_err() && r.attempts < STOP_ATTEMPTS));
                Ok(())
            })
            .await;
        if let Err(e) = saved {
            tracing::error!("{e:#}");
        }
    }

    async fn try_stop(&self, retired: &Retired) -> Result<()> {
        let agent = &retired.agent;
        if retired.review_of.is_none() && agent.path.exists() {
            // Stopping it deletes its worktree.
            ensure!(git::is_clean(&agent.path).await?, "{} has uncommitted work", agent.path.display());
        }
        let _ = std::fs::remove_file(self.home.join("agents").join(format!("{}.json", agent.name)));
        if let Err(e) = self.runner.stop(&agent.id).await {
            let repo = retired.review_of.as_deref().unwrap_or(&agent.path);
            // Somebody may have closed it by hand.
            let gone = !repo.exists() || self.runner.find(&agent.name, repo).await?.is_none();
            ensure!(gone, e);
        }
        if let Some(repo) = &retired.review_of {
            git::remove_worktree(repo, &agent.path).await?;
        }
        Ok(())
    }
}

/// Reads a file an agent wrote, or `None` when there is none. It could be anything, so a link, a
/// pipe or a huge file is refused.
fn read_file(path: &Path) -> Result<Option<String>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let file = match std::fs::File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("{name} can't be read")),
    };
    ensure!(file.metadata()?.is_file(), "{name} isn't a normal file");
    let mut text = String::new();
    file.take(MAX_FILE_BYTES as u64 + 1).read_to_string(&mut text).with_context(|| format!("{name} isn't text"))?;
    Ok(Some(text))
}
