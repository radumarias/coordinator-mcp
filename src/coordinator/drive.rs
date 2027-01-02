//! The background work: starts agents when their turn comes, watches them, collects reviews,
//! delivers messages, and stops agents whose work is over.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use super::seat::Seat;
use super::{COORDINATOR, Coordinator, ask, board_view, fresh_watch, new_token, now, token_sha};
use crate::config;
use crate::git;
use crate::model::{
    AgentRef, Feature, FeatureState, Lead, Phase, Provider, Recipient, Retired, State, Task, Watch, Worker,
};
use crate::prompts;
use crate::review::{Answer, ReviewFolder};
use crate::runner::{Defaults, McpAccess, Place, Sandbox, StartSpec, WaitOutcome};

/// How long to pause before an idle agent is looked at again, or a failed step is repeated.
const PAUSE: Duration = Duration::from_secs(5);
/// How many pauses to take at once where nothing changes until a person does something.
const LONG: u32 = 12;
/// A wait that took this long means the agent was working.
const WORKED: Duration = Duration::from_secs(3);
const STOP_ATTEMPTS: u32 = 5;

const ASKS: &str = "waits for input";
const UNSEEN: &str = "hasn't begun, and may be asking something. Answer it in its tab. Then cancel the plan and \
                      start it again, because this Termic can't tell when it is answered";

#[derive(Debug, Clone)]
enum Job {
    Start(Seat),
    Watch(Seat),
    Deliver(Recipient),
    Stop(Retired),
    /// The panel beside this lead.
    Panel(String),
}

enum PutAway {
    Removed,
    /// Stopped, with its files still in this folder, and why.
    Kept(PathBuf, String),
    /// Termic doesn't have it.
    NotThere,
}

impl Job {
    fn name(&self) -> String {
        match self {
            Job::Start(seat) | Job::Watch(seat) => seat.board_key(),
            Job::Deliver(to) => format!("deliver to {to:?}"),
            Job::Stop(r) => Job::stop_name(&r.agent.id),
            Job::Panel(lead) => format!("panel of {lead}"),
        }
    }

    fn stop_name(agent: &str) -> String {
        format!("stop {agent}")
    }
}

/// Everything the state calls for now. A start that failed is tried again after `retry_ms`, and
/// then ever more rarely.
fn jobs(s: &State, retry_ms: u64) -> Vec<Job> {
    let mut jobs: Vec<Job> = s.retired.iter().cloned().map(Job::Stop).collect();
    // One is enough for all of a recipient's letters, and repeats are left out when they start.
    jobs.extend(s.letters.iter().map(|l| Job::Deliver(l.to.clone())));
    jobs.extend(s.leads.iter().filter(|l| l.agent.is_some()).map(|l| Job::Panel(l.id.clone())));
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
        let this = self.clone();
        tokio::spawn(async move { this.open_keys().await });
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

    /// The key agents may have ended since the agents here were started.
    async fn open_keys(&self) {
        for repo in self.store.read(|s| s.leads.iter().map(|l| l.repo.clone()).collect::<Vec<_>>()).await {
            self.runner.open_keys(&repo).await;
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
                    Job::Panel(lead) => this.keep_panel(&lead).await,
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

    pub(super) fn pause(&self) -> Duration {
        PAUSE.min(Duration::from_millis(self.config.timing.nudge_ms))
    }

    /// How long to wait after this many failures.
    pub(super) fn back_off(&self, failed: u32) -> Duration {
        self.pause() * LONG.min(failed)
    }

    // Starting.

    async fn start(&self, seat: &Seat) -> Result<()> {
        let place = self.store.read(|s| {
            let f = s.feature(&seat.feature).ok()?;
            let name = seat.agent_name(f, seat.find(s)?);
            Some((f.clone(), f.task(&seat.task).ok()?.clone(), s.lead(&f.lead).ok()?.clone(), name))
        });
        let Some((f, t, lead, name)) = place.await else { return Ok(()) };
        // When the plan is cancelled now, stopping it waits until Termic has made it.
        let stop = Job::stop_name(&name);
        self.busy.lock().unwrap().insert(stop.clone());
        let started = self.try_start(seat, &f, &t, &lead, &name).await;
        let noted = self.note_start(seat, &f, &t, &lead, name, started).await;
        self.busy.lock().unwrap().remove(&stop);
        noted
    }

    async fn note_start(
        &self,
        seat: &Seat,
        f: &Feature,
        t: &Task,
        lead: &Lead,
        name: String,
        started: Result<AgentRef>,
    ) -> Result<()> {
        self.store
            .update(|s| {
                let still = seat.find(s).is_some_and(|w| seat.agent_name(f, w) == name);
                let Some(worker) = seat.find_mut(s).filter(|_| still) else {
                    // The plan was cancelled in the meantime, or the lead started other reviews. One that failed may have started all the same.
                    let agent = started.unwrap_or_else(|_| AgentRef::named(name));
                    s.retire(&lead.id, agent, seat.reviewer.is_some());
                    return Ok(());
                };
                match started {
                    Ok(agent) => {
                        // One that came back wasn't started with a prompt.
                        let again = t.archived.is_some() && worker.prompt.is_none() && seat.reviewer.is_none();
                        if again {
                            let text = prompts::reopened(f, t, &lead.target);
                            s.tell(Recipient::Coder(agent.clone()), text);
                        }
                        let Some(worker) = seat.find_mut(s) else { return Ok(()) };
                        worker.agent = Some(agent);
                        // Why the one before it is gone, until this one is at work.
                        let attention = worker.watch.attention.take().filter(|_| worker.replaced > 0);
                        worker.watch = Watch { attention, ..fresh_watch() };
                        board_view::taken(s, seat);
                        if seat.reviewer.is_none() {
                            board_view::say(s, f, COORDINATOR, None, format!("{} works on {}.", t.coder, t.key));
                        }
                        Ok(())
                    }
                    Err(e) => {
                        worker.watch.attempts += 1;
                        worker.watch.since = now();
                        set_attention(s, seat, Some(format!("couldn't be started: {e:#}")))
                    }
                }
            })
            .await
    }

    async fn try_start(&self, seat: &Seat, f: &Feature, t: &Task, lead: &Lead, name: &str) -> Result<AgentRef> {
        let defaults = self.runner.defaults(&lead.repo).await?;
        let how = match seat.reviewer {
            None => defaults.for_worker(),
            Some(_) => defaults.for_reviewer(self.runner.isolates()),
        };
        if let (None, Some(before), None) = (seat.reviewer, &t.archived, &t.worker.prompt) {
            let spec = self.coder_spec(name.into(), how, f, t, lead).await?;
            if let Some(agent) = self.runner.restore(before, &spec).await? {
                // It comes back in the sandbox it was started with. The person may want more now.
                let open = matches!(how.sandbox, Sandbox::Off | Sandbox::Watched);
                if open || self.runner.is_sandboxed(&agent, how.sandbox).await? {
                    return Ok(agent);
                }
                if let PutAway::Kept(path, why) = self.put_away(&agent, None, &lead.id).await? {
                    bail!("ran without a sandbox before, and its work is still in {}: {why}", path.display());
                }
            }
        }
        // It may be there already, if the coordinator went down just after starting it.
        let agent = match self.runner.find(name).await? {
            Some(found) => found.agent,
            None => {
                let spec = match seat.reviewer {
                    None => self.coder_spec(name.into(), how, f, t, lead).await?,
                    Some(provider) => self.reviewer_spec(name.into(), how, f, t, lead, provider).await?,
                };
                self.store
                    .update(|s| {
                        if let Some(worker) = seat.find_mut(s) {
                            worker.prompt = Some(spec.prompt.clone());
                        }
                        Ok(())
                    })
                    .await?;
                self.runner.start(&spec).await?
            }
        };
        // When Termic doesn't answer this, the agent stays, and the next try finds it.
        if !self.runner.is_sandboxed(&agent, how.sandbox).await? {
            self.put_away(&agent, seat.reviewer.map(|_| lead.repo.as_path()), &lead.id).await?;
            bail!(super::NO_SANDBOX);
        }
        Ok(agent)
    }

    /// Refuses to go on when an agent may have changed what git does in `dir`.
    pub(super) async fn check_git_settings(&self, lead: &str, dir: &Path) -> Result<()> {
        let Some(known) = self.store.read(|s| s.lead(lead).map(|l| l.git_settings.clone())).await? else {
            return Ok(());
        };
        let new: Vec<_> = git::settings(dir).await?.into_iter().filter(|s| !known.contains(s)).collect();
        // An agent may have written the rest for others to read.
        let short = |setting: &String| {
            let key = setting.split(['=', '\n']).next().unwrap_or_default();
            let word = |part: Option<&str>| -> String {
                part.into_iter().flat_map(str::chars).take_while(|c| c.is_alphanumeric() || *c == '-').collect()
            };
            format!("{}.*.{}", word(key.split('.').next()), word(key.rsplit('.').next()))
        };
        let names: Vec<_> = new.iter().map(short).collect();
        ensure!(
            names.is_empty(),
            "the repository's git settings changed since the lead was started: {}. An agent takes back what it \
             changed itself, and nothing else. The person sees the rest with `coord lead`, and can accept it there",
            names.join(", ")
        );
        Ok(())
    }

    async fn coder_spec(&self, name: String, how: Defaults, f: &Feature, t: &Task, lead: &Lead) -> Result<StartSpec> {
        // Termic makes the worktree outside the sandbox.
        self.check_git_settings(&lead.id, &lead.repo).await?;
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
            beside: lead.agent.as_ref().map(|a| a.id.clone()),
            prompt: prompts::coder(f, t),
            place: Place::NewWorktree { base: git::clear_name(&lead.repo, &lead.target).await? },
            mcp: Some(McpAccess { url: format!("{}/agent", self.config.url()), token }),
            sandbox: how.sandbox,
            yolo: how.yolo,
            edits: true,
        })
    }

    async fn reviewer_spec(
        &self,
        name: String,
        how: Defaults,
        f: &Feature,
        t: &Task,
        lead: &Lead,
        provider: Provider,
    ) -> Result<StartSpec> {
        self.check_isolation()?;
        self.check_git_settings(&lead.id, &lead.repo).await?;
        let round = t.round().context("no round is open")?;
        let commit = &round.commit;
        let base = git::merge_base(&lead.repo, &round.target, commit).await?;
        let path = git::add_review_copy(&lead.repo, &self.review_place(&name), commit, &base).await?;
        Ok(StartSpec {
            name,
            repo: lead.repo.clone(),
            provider,
            beside: lead.agent.as_ref().map(|a| a.id.clone()),
            prompt: prompts::reviewer(f, t, &base, &path),
            place: Place::Existing { path },
            mcp: None,
            sandbox: how.sandbox,
            yolo: how.yolo,
            edits: true,
        })
    }

    /// The folder that holds a reviewer's own.
    fn review_place(&self, agent: &str) -> PathBuf {
        config::review_folders(&self.home).join(agent)
    }

    // Watching.

    /// Follows one agent until its seat is empty or it asked something.
    async fn watch(&self, seat: &Seat) -> Result<()> {
        let timing = &self.config.timing;
        let nudge_after = Duration::from_millis(timing.nudge_ms);
        let mut idle_since = Instant::now();
        loop {
            let began = Instant::now();
            let Some((agent, worker)) = self.watched(seat).await else { return Ok(()) };
            let outcome = self.runner.wait(&agent.id, Duration::from_secs(timing.wait_secs)).await;
            if matches!(outcome, Ok(WaitOutcome::Running)) || began.elapsed() > WORKED {
                idle_since = Instant::now();
                let began = match worker.watch.attention.as_deref() {
                    // It may only have taken the answer.
                    Some(ASKS) => false,
                    // Termic may have been slow to say that it is idle.
                    Some(UNSEEN) => matches!(outcome, Ok(WaitOutcome::Running)),
                    _ => outcome.is_ok(),
                };
                if began && worker.unbegun() {
                    self.change(|s| {
                        seat.find_mut(s).into_iter().for_each(|w| w.prompt = None);
                        Ok(())
                    })
                    .await?;
                }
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
                    Ok(None) if seat.reviewer.is_some() => return self.replace(seat, agent).await,
                    Ok(None) => {
                        let how = "To go on, cancel the plan and draft a new one";
                        Err(format!("was archived in Termic. Its branch is still there. {how}"))
                    }
                    // A reminder brings it back.
                    Ok(Some(found)) if !found.open => Ok(WaitOutcome::Stopped),
                    _ => Err(format!("can't be watched: {e:#}")),
                },
            };
            let Some((_, worker)) = self.watched(seat).await else { return Ok(()) };
            let unbegun = worker.unbegun();
            let watch = worker.watch;
            let idle = idle_since.elapsed().min(Duration::from_millis(now().saturating_sub(watch.since)));
            // A reviewer isn't brought back, because Termic would work out its sandbox anew.
            if seat.reviewer.is_some()
                && idle >= nudge_after
                && matches!(outcome, Ok(WaitOutcome::Stopped))
                && matches!(self.runner.find(&agent.id).await, Ok(found) if found.as_ref().is_none_or(|f| !f.open))
            {
                return self.replace(seat, agent).await;
            }
            let attention = match outcome {
                Ok(WaitOutcome::Running) => None,
                Ok(WaitOutcome::NeedsInput) => Some(ASKS.to_string()),
                Err(why) => Some(why),
                Ok(WaitOutcome::Stopped) if watch.attempts >= timing.max_nudges => {
                    // Already reported, or about to be.
                    let told = watch.attention.is_some() || idle >= nudge_after;
                    told.then(|| "stopped with its work unfinished, and reminders didn't help".to_string())
                }
                // It may be asking whether to trust the folder, and a message would answer that.
                Ok(WaitOutcome::Stopped) if unbegun && idle >= nudge_after && !self.runner.sees_questions().await => {
                    Some(UNSEEN.to_string())
                }
                Ok(WaitOutcome::Stopped) => {
                    // Its prompt was held back while it asked something, and that is answered now.
                    let answered = unbegun && watch.attention.as_deref() == Some(ASKS);
                    if answered || idle >= nudge_after {
                        // One that never began may not have its prompt.
                        self.remind(seat, agent, worker.prompt.unwrap_or(reminder)).await?;
                    }
                    watch.attention.clone().filter(|_| unbegun && !answered && worker.replaced > 0)
                }
            };
            let pause = if attention.is_some() { self.pause() * LONG } else { self.pause() };
            if attention != watch.attention {
                self.change(|s| set_attention(s, seat, attention)).await?;
            }
            tokio::time::sleep(pause).await;
        }
    }

    /// Who is in this seat, while an agent is there and hasn't asked anything.
    async fn watched(&self, seat: &Seat) -> Option<(AgentRef, Worker)> {
        self.store
            .read(|s| {
                let w = seat.find(s).filter(|w| w.question.is_none())?;
                Some((w.agent.clone()?, w.clone()))
            })
            .await
    }

    /// Has another reviewer take over from one that is gone.
    async fn replace(&self, seat: &Seat, gone: AgentRef) -> Result<()> {
        let provider = seat.reviewer.context("not a reviewer")?;
        self.change(|s| {
            let lead = s.feature(&seat.feature)?.lead.clone();
            let Some(w) = seat.find_mut(s) else { return Ok(()) };
            let times = w.replaced + 1;
            let unbegun = w.unbegun();
            // Each one waits longer for its start than the one before.
            let attention = w.watch.attention.take().filter(|_| unbegun);
            let watch = Watch { attempts: w.replaced, attention, ..fresh_watch() };
            *w = Worker { replaced: times, watch, ..Worker::reviewer() };
            s.retire(&lead, gone, true);
            if unbegun {
                let why = format!(
                    "ended before it began. Check that {provider} is installed and signed in. To go on \
                     without it, call stop_reviews. To leave it out of all reviews, set `reviewers` in config.toml \
                     and restart coord serve"
                );
                return set_attention(s, seat, Some(why));
            }
            if times == self.config.timing.max_nudges {
                let text = format!(
                    "{seat} ended {times} times without a review. Another one is started each time, but a person \
                     should check that {provider} works and is signed in."
                );
                s.tell_lead(&lead, prompts::notice(&text));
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
                let to = seat.recipient(agent);
                // It may still wait from last time.
                if !s.letters.iter().any(|l| l.to == to && l.text == text) {
                    s.tell(to, text);
                }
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
                if t.phase == Phase::Reported {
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
            if !matches!(sent, Ok(true)) {
                if let Err(e) = sent
                    && failed == 0
                {
                    tracing::warn!("couldn't deliver a message, and will keep trying: {e:#}");
                }
                failed += 1;
                tokio::time::sleep(self.back_off(failed)).await;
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
        let result = self.put_away(&retired.agent, retired.review_of.as_deref(), &retired.lead).await;
        let attempts = retired.attempts + 1;
        let tab = &retired.agent.name;
        let again = match &result {
            // All these looks together take longer than any start.
            Ok(PutAway::NotThere) => retired.agent.is_unheard() && attempts <= LONG,
            Ok(_) => false,
            Err(_) => true,
        };
        self.store
            .update(|s| {
                let Some(i) = s.retired.iter().position(|r| r.agent == retired.agent) else { return Ok(()) };
                let news = match &result {
                    // Termic may still be making it.
                    Ok(PutAway::NotThere) if again => {
                        s.retired[i].attempts = attempts;
                        None
                    }
                    Ok(PutAway::NotThere | PutAway::Removed) => {
                        s.retired.remove(i);
                        None
                    }
                    Ok(PutAway::Kept(path, why)) => {
                        s.retired.remove(i);
                        let path = path.display();
                        Some(format!(
                            "The coder in the Termic tab {tab} is stopped, and its work is still in {path}: {why}."
                        ))
                    }
                    Err(e) => {
                        tracing::warn!("couldn't stop {tab}: {e:#}");
                        s.retired[i].attempts = attempts;
                        let tell = attempts == STOP_ATTEMPTS;
                        tell.then(|| format!("The Termic tab {tab} can't be closed yet: {e:#}. It is tried again."))
                    }
                };
                if let Some(news) = news {
                    s.tell_lead(&retired.lead, prompts::notice(&news));
                }
                Ok(())
            })
            .await?;
        if again {
            tokio::time::sleep(self.back_off(attempts)).await;
        }
        Ok(())
    }

    /// Ends an agent and removes its files. A coder's folder stays when it holds work that is on no
    /// branch. `review_of` is the repository of a reviewer.
    async fn put_away(&self, agent: &AgentRef, review_of: Option<&Path>, lead: &str) -> Result<PutAway> {
        // Before anything else, so that it changes nothing after the look at its folder.
        let stopped = self.runner.stop(agent).await?;
        if let Some(repo) = review_of {
            // Before Termic archives it, because that runs the project's archive script in this folder
            // and outside the sandbox.
            git::remove_review_copy(repo, &self.review_place(&agent.name)).await?;
        } else if let Some(coder) = &stopped
            && coder.path.exists()
        {
            if let Err(e) = self.check_git_settings(lead, &coder.path).await {
                return Ok(PutAway::Kept(coder.path.clone(), format!("{e:#}")));
            }
            if !(git::is_clean(&coder.path).await? && git::is_on_a_branch(&coder.path).await?) {
                return Ok(PutAway::Kept(coder.path.clone(), "some of it is on no branch".into()));
            }
        }
        let Some(stopped) = stopped else { return Ok(PutAway::NotThere) };
        self.runner.remove(&stopped).await?;
        Ok(PutAway::Removed)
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
