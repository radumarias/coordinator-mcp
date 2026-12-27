//! The plan and the rules: who reviews, when reviews open, and what may merge. Nothing here does
//! any input or output.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use rand::seq::SliceRandom;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::board::Claim;
use crate::review::{Previous, PreviousStatus, ReviewDoc, ReviewFinding, Severity, Verdict};

/// What agents call the lead, and its profile on Board.
pub const LEAD: &str = "lead";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Claude,
    Codex,
    Antigravity,
}

impl Provider {
    pub const ALL: [Provider; 3] = [Provider::Claude, Provider::Codex, Provider::Antigravity];

    /// The name used in ids, file names and tool arguments.
    pub fn slug(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
            Provider::Antigravity => "antigravity",
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Provider::Claude => "Claude",
            Provider::Codex => "Codex",
            Provider::Antigravity => "Antigravity",
        })
    }
}

/// A running agent, as the runner knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRef {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
}

impl AgentRef {
    /// One that may have been started, though the coordinator never heard.
    pub fn named(name: String) -> AgentRef {
        AgentRef { id: name.clone(), name, path: PathBuf::new() }
    }

    /// Whether the coordinator never heard that it was started.
    pub fn is_unheard(&self) -> bool {
        self.path.as_os_str().is_empty()
    }
}

/// Somebody at work on a task: its coder, or a reviewer of one commit.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Worker {
    /// `None` until it has been started.
    pub agent: Option<AgentRef>,
    /// What it asked, until the lead answers.
    pub question: Option<String>,
    /// What it was started with, until it has been seen at work. Termic can lose it.
    pub prompt: Option<String>,
    pub watch: Watch,
    /// How often another one had to take over.
    pub replaced: u32,
    /// Ends a reviewer's name, so that no other reviewer can guess its folder.
    pub suffix: String,
}

impl Worker {
    pub fn reviewer() -> Worker {
        Worker { suffix: format!("-{}", new_uid()), ..Worker::default() }
    }
}

pub fn new_uid() -> String {
    format!("{:06x}", rand::random::<u32>() & 0xff_ffff)
}

/// How a worker is doing. Reset whenever somebody writes to it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Watch {
    /// When it was started, written to, or last reminded, in Unix milliseconds.
    pub since: u64,
    /// Reminders sent, or attempts to start it that failed.
    pub attempts: u32,
    /// Why a person should look at it.
    pub attention: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlanDraft {
    /// A short name for the feature.
    pub title: String,
    /// What the person asked for, in their words.
    pub request: String,
    /// The coding tasks. Most features need one.
    pub tasks: Vec<TaskDraft>,
    /// Three different providers. Leave out for Claude, Codex and Antigravity.
    #[serde(default)]
    pub reviewers: Option<Vec<Provider>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskDraft {
    /// A short lowercase name, such as "api". Letters, digits and dashes.
    pub key: String,
    pub title: String,
    /// Everything the coder and the reviewers need to know. They see nothing else of this chat.
    pub instructions: String,
    /// Keys of tasks that must be merged before this one starts.
    #[serde(default)]
    pub needs: Vec<String>,
    /// Who writes the code: "claude" (the default) or "codex".
    #[serde(default)]
    pub coder: Option<Provider>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeatureState {
    Draft,
    Running,
    Done,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Feature {
    pub id: String,
    /// Keeps names unique when a data folder is started over.
    pub uid: String,
    pub lead: String,
    pub title: String,
    pub request: String,
    pub state: FeatureState,
    pub reviewers: Vec<Provider>,
    pub tasks: Vec<Task>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Another task has to be merged first.
    Waiting,
    Coding,
    Reviewing,
    /// All three reviews are in.
    Reviewed,
    Merged,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub key: String,
    pub title: String,
    pub instructions: String,
    pub needs: Vec<String>,
    pub coder: Provider,
    pub phase: Phase,
    pub worker: Worker,
    /// SHA-256 of the token the coder signs its calls with.
    pub token_sha: Option<String>,
    pub rounds: Vec<Round>,
    pub findings: Vec<Finding>,
    /// Whether the lead sent it back for more than the blocking findings.
    pub more_to_change: bool,
    /// What the lead told the coder since the plan. Reviewers have to know it too.
    pub decisions: Vec<String>,
    /// Messages from other coders that came during the reviews.
    pub mail: Vec<String>,
    pub merged: Option<String>,
}

/// The three reviews of one commit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Round {
    pub number: u32,
    pub commit: String,
    /// The branch it was compared with.
    pub target: String,
    /// In random order, which is also the order of the aliases, so an alias gives nobody away.
    pub reviews: Vec<ReviewSlot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewSlot {
    pub provider: Provider,
    pub worker: Worker,
    /// Sealed: only [`Task::unsealed_reviews`] hands this out.
    pub review: Option<ReviewDoc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingStatus {
    Open,
    /// A minor one that went back to the coder. Reviewers of the next commit raise it again if
    /// it still matters.
    Sent,
    Fixed {
        round: u32,
    },
    Waived {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub id: String,
    pub round: u32,
    pub reviewer: String,
    #[serde(flatten)]
    pub finding: ReviewFinding,
    pub status: FindingStatus,
}

impl std::ops::Deref for Finding {
    type Target = ReviewFinding;
    fn deref(&self) -> &ReviewFinding {
        &self.finding
    }
}

impl Finding {
    pub fn is_open(&self, severity: Severity) -> bool {
        self.severity == severity && self.status == FindingStatus::Open
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.id, self.title)?;
        if let Some(place) = self.place() {
            write!(f, " ({place})")?;
        }
        write!(f, "\n{}", self.detail)
    }
}

/// A review once it may be seen, without its provider's name.
#[derive(Debug, Clone, Serialize)]
pub struct AliasedReview {
    pub reviewer: String,
    pub verdict: Verdict,
    pub summary: String,
    pub previous: Vec<Previous>,
    /// Left out here: the lead reads them as [`Finding`]s, with ids.
    #[serde(skip)]
    pub findings: Vec<ReviewFinding>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RoundProgress {
    /// This many reviews are still missing.
    Waiting(usize),
    Complete,
}

fn alias(index: usize) -> String {
    format!("Reviewer {}", char::from(b'A' + index as u8))
}

impl Feature {
    pub fn from_draft(id: String, uid: String, lead: String, draft: PlanDraft) -> Result<Feature> {
        let reviewers = draft.reviewers.unwrap_or_else(|| Provider::ALL.to_vec());
        let mut distinct = reviewers.clone();
        distinct.sort();
        distinct.dedup();
        ensure!(reviewers.len() == 3 && distinct.len() == 3, "a plan needs reviews from three different providers");
        ensure!(!draft.title.trim().is_empty(), "the plan needs a title");
        ensure!(!draft.tasks.is_empty(), "the plan has no tasks");
        for (i, t) in draft.tasks.iter().enumerate() {
            ensure!(
                valid_key(&t.key),
                "{:?} isn't a usable task key: start with a lowercase letter, then letters, digits or \
                 dashes, 40 at most",
                t.key
            );
            ensure!(t.key != LEAD, "a task can't be called {LEAD}, because messages to {LEAD} go to the lead agent");
            ensure!(!draft.tasks[..i].iter().any(|o| o.key == t.key), "two tasks are called {}", t.key);
            ensure!(!t.instructions.trim().is_empty(), "task {} has no instructions", t.key);
            ensure!(t.coder != Some(Provider::Antigravity), "Antigravity can't write the code yet, only review it");
            for need in &t.needs {
                ensure!(
                    draft.tasks.iter().any(|o| o.key == *need),
                    "task {} needs {need}, which isn't in the plan",
                    t.key
                );
            }
        }
        // Kept in an order where each task comes after the ones it needs.
        let mut rest = draft.tasks;
        let mut ordered: Vec<TaskDraft> = vec![];
        while !rest.is_empty() {
            let placed = |need: &String| ordered.iter().any(|t| t.key == *need);
            let next = rest.iter().position(|t| t.needs.iter().all(placed));
            ordered.push(rest.remove(next.context("some tasks wait for each other, so none of them could start")?));
        }
        let tasks = ordered
            .into_iter()
            .map(|t| Task {
                key: t.key,
                title: t.title,
                instructions: t.instructions,
                needs: t.needs,
                coder: t.coder.unwrap_or(Provider::Claude),
                phase: Phase::Waiting,
                worker: Worker::default(),
                token_sha: None,
                rounds: vec![],
                findings: vec![],
                more_to_change: false,
                decisions: vec![],
                mail: vec![],
                merged: None,
            })
            .collect();
        Ok(Feature {
            id,
            uid,
            lead,
            title: draft.title,
            request: draft.request,
            state: FeatureState::Draft,
            reviewers,
            tasks,
        })
    }

    pub fn task(&self, key: &str) -> Result<&Task> {
        self.tasks.iter().find(|t| t.key == key).with_context(|| format!("{} has no task called {key}", self.id))
    }

    pub fn task_mut(&mut self, key: &str) -> Result<&mut Task> {
        let id = &self.id;
        self.tasks.iter_mut().find(|t| t.key == key).with_context(|| format!("{id} has no task called {key}"))
    }

    /// Lets tasks begin once everything they need is merged.
    pub fn release_tasks(&mut self) {
        let merged: Vec<_> = self.tasks.iter().filter(|t| t.phase == Phase::Merged).map(|t| t.key.clone()).collect();
        for t in self.tasks.iter_mut().filter(|t| t.phase == Phase::Waiting) {
            if t.needs.iter().all(|n| merged.contains(n)) {
                t.phase = Phase::Coding;
            }
        }
    }

    /// The Board channel for this feature.
    pub fn channel(&self) -> String {
        format!("coord/{}-{}", self.id, self.uid)
    }
}

fn valid_key(key: &str) -> bool {
    key.len() <= 40
        && key.starts_with(|c: char| c.is_ascii_lowercase())
        && !key.ends_with('-')
        && key.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

impl Task {
    pub fn round(&self) -> Option<&Round> {
        self.rounds.last()
    }

    /// The round the coder is working towards, or that is being reviewed.
    pub fn current_round(&self) -> u32 {
        self.rounds.len() as u32 + u32::from(matches!(self.phase, Phase::Waiting | Phase::Coding))
    }

    pub fn slot_mut(&mut self, provider: Provider) -> Option<&mut ReviewSlot> {
        self.rounds.last_mut()?.reviews.iter_mut().find(|s| s.provider == provider)
    }

    pub fn open_blockers(&self) -> Vec<&Finding> {
        self.findings.iter().filter(|f| f.is_open(Severity::Blocking)).collect()
    }

    /// Open findings that don't stop a merge.
    pub fn open_minor(&self) -> Vec<&Finding> {
        self.findings.iter().filter(|f| f.is_open(Severity::Minor)).collect()
    }

    /// The findings every reviewer of the current round has to answer.
    pub fn previous_ids(&self) -> Vec<String> {
        self.open_blockers().into_iter().map(|f| f.id.clone()).collect()
    }

    /// Starts the reviews of `commit`, compared with the branch `target`.
    pub fn open_round(&mut self, commit: &str, target: &str, reviewers: &[Provider]) -> Result<&Round> {
        match self.phase {
            Phase::Coding => {}
            Phase::Reviewing | Phase::Reviewed => bail!("task {} is already with the reviewers", self.key),
            _ => bail!("task {} isn't being worked on", self.key),
        }
        ensure!(
            !self.round().is_some_and(|r| r.is_of(commit, target)),
            "there is no new commit since the last reviews"
        );
        let mut order = reviewers.to_vec();
        order.shuffle(&mut rand::rng());
        self.phase = Phase::Reviewing;
        self.rounds.push(Round {
            number: self.rounds.len() as u32 + 1,
            commit: commit.into(),
            target: target.into(),
            reviews: order
                .into_iter()
                .map(|provider| ReviewSlot { provider, worker: Worker::reviewer(), review: None })
                .collect(),
        });
        Ok(self.rounds.last().expect("just pushed"))
    }

    /// Takes one review. The third one opens all three and updates the findings.
    pub fn submit_review(&mut self, provider: Provider, review: ReviewDoc) -> Result<RoundProgress> {
        ensure!(self.phase == Phase::Reviewing, "task {} isn't being reviewed", self.key);
        let round = self.rounds.last_mut().context("no round is open")?;
        ensure!(review.commit == round.commit, "that review is of another commit");
        let slot = round.reviews.iter_mut().find(|s| s.provider == provider).context("not a reviewer of this round")?;
        ensure!(slot.review.is_none(), "{provider} has already reviewed this commit");
        slot.review = Some(review);
        let missing = round.missing();
        if missing > 0 {
            return Ok(RoundProgress::Waiting(missing));
        }
        self.phase = Phase::Reviewed;
        let number = round.number;
        let reviews: Vec<_> = round.reviews.iter().filter_map(|s| s.review.clone()).collect();
        for f in self.findings.iter_mut().filter(|f| f.is_open(Severity::Blocking)) {
            let fixed = |r: &ReviewDoc| r.previous.iter().any(|p| p.id == f.id && p.status == PreviousStatus::Fixed);
            if reviews.iter().all(fixed) {
                f.status = FindingStatus::Fixed { round: number };
            }
        }
        for (i, review) in reviews.into_iter().enumerate() {
            for finding in review.findings {
                self.findings.push(Finding {
                    id: format!("F{}", self.findings.len() + 1),
                    round: number,
                    reviewer: alias(i),
                    finding,
                    status: FindingStatus::Open,
                });
            }
        }
        Ok(RoundProgress::Complete)
    }

    /// The last complete round, or a refusal that says only how many reviews are missing.
    fn complete_round(&self) -> Result<&Round> {
        let round = self.round().with_context(|| format!("task {} hasn't been reviewed yet", self.key))?;
        let missing = round.missing();
        let total = round.reviews.len();
        ensure!(missing == 0, "{missing} of {total} reviews are still missing. They open together once all are in");
        Ok(round)
    }

    pub fn unsealed_reviews(&self) -> Result<Vec<AliasedReview>> {
        let reviews = self.complete_round()?.reviews.iter().filter_map(|s| s.review.clone());
        Ok(reviews
            .enumerate()
            .map(|(i, r)| AliasedReview {
                reviewer: alias(i),
                verdict: r.verdict,
                summary: r.summary,
                previous: r.previous,
                findings: r.findings,
            })
            .collect())
    }

    /// The commit that may be merged into `target`, given what the coder's worktree looks like now.
    pub fn merge_gate(&self, head: &str, clean: bool, target: &str) -> Result<String> {
        ensure!(self.phase != Phase::Merged, "task {} is already merged", self.key);
        ensure!(self.phase != Phase::Cancelled, "task {} was cancelled", self.key);
        let round = self.complete_round()?;
        ensure!(self.phase == Phase::Reviewed, "the coder is still working on changes to {}", self.key);
        // They haven't seen everything that a merge would bring into another branch.
        ensure!(
            round.target == target,
            "the reviewers compared it with {}, and work is merged into {target} now. Call request_changes with a note \
             asking the coder to report again, and it gets three new reviews",
            round.target
        );
        ensure!(
            head == round.commit,
            "the code changed since the reviews: they are of {}, and the branch is at {head}",
            round.commit
        );
        ensure!(clean, "the coder's worktree has uncommitted changes that nobody reviewed");
        let open = self.open_blockers();
        if !open.is_empty() {
            let list: Vec<_> = open.iter().map(|f| format!("{} ({})", f.id, f.title)).collect();
            bail!(
                "blocking findings are still open: {}. Send them back with request_changes, or ask the \
                 person to waive them",
                list.join(", ")
            );
        }
        Ok(round.commit.clone())
    }

    /// Goes back to coding and returns the findings to send: every open blocker, and `also`.
    pub fn request_changes(&mut self, also: &[String], note: Option<&str>) -> Result<Vec<Finding>> {
        self.complete_round()?;
        ensure!(self.phase == Phase::Reviewed, "task {} isn't waiting for a decision", self.key);
        for id in also {
            let known = self.findings.iter().any(|f| f.id == *id && f.status == FindingStatus::Open);
            ensure!(known, "there is no open finding {id}");
        }
        let send: Vec<Finding> = self
            .findings
            .iter()
            .filter(|f| f.is_open(Severity::Blocking) || (f.is_open(Severity::Minor) && also.contains(&f.id)))
            .cloned()
            .collect();
        let has_note = note.is_some_and(|n| !n.trim().is_empty());
        ensure!(
            !send.is_empty() || has_note,
            "no finding is blocking: name the findings to fix, or say what to change"
        );
        for f in self.findings.iter_mut().filter(|f| f.is_open(Severity::Minor) && also.contains(&f.id)) {
            f.status = FindingStatus::Sent;
        }
        self.more_to_change = has_note || send.iter().any(|f| f.severity == Severity::Minor);
        if let Some(note) = note.filter(|_| has_note) {
            self.decisions.push(note.into());
        }
        self.phase = Phase::Coding;
        Ok(send)
    }

    /// Goes back to the reviews of `head` when the coder has nothing left to change: only blocking
    /// findings were sent back, and all were accepted since. Returns whether that was so.
    pub fn settle(&mut self, head: &str, target: &str) -> bool {
        let reviewed = self.round().is_some_and(|r| r.is_of(head, target));
        let settled = reviewed && self.is_settled();
        if settled {
            self.phase = Phase::Reviewed;
        }
        settled
    }

    /// Notes what the lead told the coder. After that, work that was reviewed isn't finished.
    pub fn decide(&mut self, decision: String) {
        self.decisions.push(decision);
        self.more_to_change = true;
    }

    /// Whether the coder has nothing left to change in what was reviewed.
    pub fn is_settled(&self) -> bool {
        let open = self.more_to_change || !self.open_blockers().is_empty();
        self.phase == Phase::Coding && !self.rounds.is_empty() && !open
    }

    /// The open blocking finding with this id.
    pub fn blocker(&self, id: &str) -> Result<&Finding> {
        self.open_blockers()
            .into_iter()
            .find(|f| f.id == id)
            .with_context(|| format!("there is no open blocking finding {id}"))
    }

    pub fn waive(&mut self, id: &str, reason: &str) -> Result<()> {
        ensure!(!reason.trim().is_empty(), "say why the finding is accepted");
        // The reviewers were told which findings to answer, so that list can't change under them.
        ensure!(self.phase != Phase::Reviewing, "wait until the reviews of {} are in", self.key);
        self.blocker(id)?;
        let f = self.findings.iter_mut().find(|f| f.id == id).expect("checked above");
        f.status = FindingStatus::Waived { reason: reason.into() };
        Ok(())
    }
}

impl Round {
    fn is_of(&self, commit: &str, target: &str) -> bool {
        self.commit == commit && self.target == target
    }

    /// Its reviewers, not in its own order, which the aliases follow.
    pub fn by_provider(&self) -> impl Iterator<Item = &ReviewSlot> {
        Provider::ALL.into_iter().filter_map(|p| self.reviews.iter().find(|slot| slot.provider == p))
    }

    /// The reviewers whose review isn't in.
    pub fn pending(&self) -> impl Iterator<Item = &ReviewSlot> {
        self.reviews.iter().filter(|s| s.review.is_none())
    }

    pub fn missing(&self) -> usize {
        self.pending().count()
    }
}

/// A chat that leads work on one repository.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lead {
    pub id: String,
    pub uid: String,
    pub repo: PathBuf,
    /// The branch finished work is merged into.
    pub target: String,
    pub token_sha: String,
    pub agent: Option<AgentRef>,
}

/// Something only the person may decide.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Start { feature: String, target: String },
    Merge { feature: String, task: String, commit: String, target: String },
    Waive { feature: String, task: String, finding: String, reason: String },
}

impl Action {
    pub fn feature(&self) -> &str {
        match self {
            Action::Start { feature, .. } | Action::Merge { feature, .. } | Action::Waive { feature, .. } => feature,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Approval {
    pub id: u32,
    pub lead: String,
    pub action: Action,
    pub question: String,
    /// Ties an answer to the exact question that was shown.
    pub nonce: String,
}

/// A change to make on Board, kept until Board has taken it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardOp {
    /// Starts a feature's discussion.
    Thread {
        key: String,
        channel: String,
        text: String,
    },
    Say {
        thread: String,
        who: String,
        to: Option<String>,
        text: String,
    },
    Task {
        key: String,
        channel: String,
        who: String,
        step: String,
        text: String,
        needs: Vec<String>,
    },
    Needs {
        key: String,
        needs: Vec<String>,
    },
    Claim {
        key: String,
        who: String,
    },
    Complete {
        key: String,
        who: String,
        result: String,
    },
    Block {
        key: String,
        who: String,
        question: String,
    },
    Unblock {
        key: String,
    },
    Cancel {
        key: String,
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedOp {
    pub id: String,
    pub op: BoardOp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Recipient {
    /// Whichever agent leads now.
    Lead(String),
    Coder(AgentRef),
    /// Not opened again once its tab is closed, because Termic would work out its sandbox anew, from
    /// a folder it could have changed.
    Reviewer(AgentRef),
}

impl Recipient {
    pub fn is(&self, other: &AgentRef) -> bool {
        matches!(self, Recipient::Coder(agent) | Recipient::Reviewer(agent) if agent == other)
    }
}

/// A message to type to an agent, kept until it has been delivered.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Letter {
    pub to: Recipient,
    pub text: String,
}

/// An agent whose work is over, until it has been stopped and its files removed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Retired {
    pub agent: AgentRef,
    pub lead: String,
    /// Set for a reviewer, whose worktree the coordinator made.
    pub review_of: Option<PathBuf>,
    pub attempts: u32,
}

/// Everything the coordinator remembers. Reviews are in here before they are open, so it is
/// readable by its owner only.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    pub next_approval: u32,
    pub next_op: u64,
    pub leads: Vec<Lead>,
    pub features: Vec<Feature>,
    pub approvals: Vec<Approval>,
    pub board_ops: VecDeque<QueuedOp>,
    pub letters: VecDeque<Letter>,
    /// Board's id for each of our keys.
    pub board_ids: BTreeMap<String, String>,
    pub claims: BTreeMap<String, HeldClaim>,
    pub retired: Vec<Retired>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeldClaim {
    pub who: String,
    pub claim: Claim,
    /// Unix milliseconds.
    pub renewed: u64,
}

impl State {
    pub fn feature(&self, id: &str) -> Result<&Feature> {
        self.features.iter().find(|f| f.id == id).with_context(|| format!("there is no feature {id}"))
    }

    pub fn feature_mut(&mut self, id: &str) -> Result<&mut Feature> {
        self.features.iter_mut().find(|f| f.id == id).with_context(|| format!("there is no feature {id}"))
    }

    pub fn lead(&self, id: &str) -> Result<&Lead> {
        self.leads.iter().find(|l| l.id == id).with_context(|| format!("there is no lead {id}"))
    }

    pub fn queue(&mut self, op: BoardOp) {
        self.next_op += 1;
        let id = format!("{}-{:08x}", self.next_op, rand::random::<u32>());
        self.board_ops.push_back(QueuedOp { id, op });
    }

    pub fn tell(&mut self, to: Recipient, text: String) {
        self.letters.push_back(Letter { to, text });
    }

    pub fn tell_lead(&mut self, lead: &str, text: String) {
        self.tell(Recipient::Lead(lead.into()), text);
    }

    /// Puts an agent on the list to stop. `reviewer` agents work in a worktree the coordinator
    /// made.
    pub fn retire(&mut self, lead: &str, agent: AgentRef, reviewer: bool) {
        self.letters.retain(|l| !l.to.is(&agent));
        // It may be there already, from before it was known.
        self.retired.retain(|r| r.agent.name != agent.name);
        let repo = self.lead(lead).ok().map(|l| l.repo.clone());
        self.retired.push(Retired { agent, lead: lead.into(), review_of: repo.filter(|_| reviewer), attempts: 0 });
    }

    /// The questions that still fit the plan.
    pub fn open_questions(&self) -> impl Iterator<Item = &Approval> {
        self.approvals.iter().filter(|a| self.check(&a.action).is_ok())
    }

    /// Whether the plan still allows this, as far as the state can tell.
    pub fn check(&self, action: &Action) -> Result<()> {
        let f = self.feature(action.feature())?;
        if let Action::Start { target, .. } | Action::Merge { target, .. } = action {
            let now = &self.lead(&f.lead)?.target;
            ensure!(now == target, "work is merged into {now} now, and the question was about {target}");
        }
        if let Action::Start { .. } = action {
            ensure!(f.state == FeatureState::Draft, "{} has already started or was cancelled", f.id);
            return Ok(());
        }
        ensure!(f.state == FeatureState::Running, "{} isn't running", f.id);
        match action {
            Action::Start { .. } => Ok(()),
            Action::Merge { task, commit, target, .. } => f.task(task)?.merge_gate(commit, true, target).map(drop),
            Action::Waive { task, finding, reason, .. } => f.task(task)?.clone().waive(finding, reason),
        }
    }
}
