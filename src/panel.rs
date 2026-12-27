//! The list beside the lead's chat: what needs the person, what runs and what is done. Like
//! `status`, it says which reviews are in and never what a sealed one says.

use serde::Serialize;

use crate::model::{Action, Approval, Feature, FeatureState, Phase, Provider, ReviewSlot, State, Task, Worker};

/// Starts the id of a question, before its number.
pub const QUESTION: &str = "q";
pub const APPROVE: &str = "approve";
pub const REJECT: &str = "reject";

/// How much text Termic takes in one place.
const MAX_TEXT: usize = 4000;
const CUT: &str = "…\n\nThe rest is in the lead's chat";
const DONE_SHOWN: usize = 10;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Panel {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub sections: Vec<Section>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Section {
    pub title: String,
    pub items: Vec<Item>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Item {
    pub id: String,
    /// Comes back with a press, so an answer counts only for what the person saw.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub version: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub buttons: Vec<Button>,
    /// The agents behind it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<Agent>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Button {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Agent {
    /// Its id in the runner, while there is one to look at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    pub label: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub status: String,
    /// Its conversation isn't opened from here.
    pub locked: bool,
}

/// What one lead's panel shows. `note` is why the last press did nothing.
pub fn view(s: &State, lead: &str, board_problem: Option<&str>, note: Option<String>) -> Panel {
    let section = |title: &str, items| Section { title: title.into(), items };
    let mut needs: Vec<Item> = open_questions(s, lead).map(|a| question(s, a)).collect();
    if let Some(why) = board_problem {
        let text = cut(&format!("Board can't be reached, so nothing new starts: {why}"));
        needs.push(Item { id: "board".into(), text, ..Item::default() });
    }
    let mut running = vec![];
    for f in features(s, lead, FeatureState::Running) {
        for t in &f.tasks {
            needs.extend(stuck(f, t));
            running.push(progress(f, t));
        }
    }
    let done = features(s, lead, FeatureState::Done).rev().take(DONE_SHOWN).map(finished).collect();
    Panel {
        title: "Coordinator".into(),
        note: note.map(|n| cut(&n)),
        sections: vec![section("Needs you", needs), section("Running", running), section("Done", done)],
    }
}

/// The lead's questions that still fit the plan.
pub fn open_questions<'a>(s: &'a State, lead: &'a str) -> impl Iterator<Item = &'a Approval> {
    s.approvals.iter().filter(move |a| a.lead == lead && s.check(&a.action).is_ok())
}

fn features<'a>(s: &'a State, lead: &'a str, state: FeatureState) -> impl DoubleEndedIterator<Item = &'a Feature> + 'a {
    s.features.iter().filter(move |f| f.lead == lead && f.state == state)
}

fn cut(text: &str) -> String {
    if text.chars().count() <= MAX_TEXT {
        return text.into();
    }
    text.chars().take(MAX_TEXT - CUT.chars().count()).chain(CUT.chars()).collect()
}

fn question(s: &State, a: &Approval) -> Item {
    let button = |id: &str, label: &str| Button { id: id.into(), label: label.into() };
    // Whose work the question is about.
    let task = match &a.action {
        Action::Start { .. } => None,
        Action::Merge { feature, task, .. } | Action::Waive { feature, task, .. } => {
            s.feature(feature).and_then(|f| f.task(task)).ok()
        }
    };
    Item {
        id: format!("{QUESTION}{}", a.id),
        version: a.nonce.clone(),
        text: cut(&a.question),
        buttons: vec![button(APPROVE, "Approve"), button(REJECT, "Not yet")],
        tasks: task.map(coder).into_iter().collect(),
        ..Item::default()
    }
}

/// An item for each agent of this task that only a person can help.
fn stuck(f: &Feature, t: &Task) -> Vec<Item> {
    let item = |who: &str, name: String, label: String, w: &Worker| {
        let why = w.watch.attention.as_ref()?;
        // Opened even when it is a reviewer, or nobody could sign it in.
        let agent = w.agent.as_ref().map(|a| Agent { task: Some(a.id.clone()), label, ..Agent::default() });
        Some(Item {
            id: format!("{}/{}/{who}", f.id, t.key),
            text: cut(&format!("The {name} of {} {why}", t.key)),
            tasks: agent.into_iter().collect(),
            ..Item::default()
        })
    };
    let mut items = vec![];
    if t.phase == Phase::Coding {
        items.extend(item("coder", "coder".into(), coder_label(t), &t.worker));
    }
    if t.phase == Phase::Reviewing {
        for slot in slots(t).filter(|slot| slot.review.is_none()) {
            let p = slot.provider;
            items.extend(item(p.slug(), format!("{p} reviewer"), reviewer_label(p), &slot.worker));
        }
    }
    items
}

fn progress(f: &Feature, t: &Task) -> Item {
    let text = if f.tasks.len() == 1 { f.title.clone() } else { format!("{}: {}", f.title, t.title) };
    let round = t.current_round();
    let detail = match t.phase {
        Phase::Waiting => format!("Waits for {}", t.needs.join(", ")),
        Phase::Coding if round == 1 => "The code is being written".into(),
        Phase::Coding => format!("The coder makes the changes for round {round}"),
        Phase::Reviewing => {
            let missing = t.round().map_or(0, |r| r.missing());
            format!("In review, round {round}: {} of 3 in", 3 - missing)
        }
        Phase::Reviewed => {
            let found = match t.open_blockers().len() {
                0 => "nothing blocking".into(),
                1 => "1 blocking finding".into(),
                n => format!("{n} blocking findings"),
            };
            format!("All three reviews are in: {found}. The lead decides what is next")
        }
        Phase::Merged => merged(t),
        Phase::Cancelled => "Cancelled".into(),
    };
    let mut tasks = vec![];
    if !matches!(t.phase, Phase::Waiting | Phase::Merged | Phase::Cancelled) {
        tasks.push(coder(t));
    }
    if matches!(t.phase, Phase::Reviewing | Phase::Reviewed) {
        tasks.extend(slots(t).map(|slot| reviewer(t, slot)));
    }
    Item { id: format!("{}/{}", f.id, t.key), text: cut(&text), detail: Some(cut(&detail)), tasks, ..Item::default() }
}

fn finished(f: &Feature) -> Item {
    let commits: Vec<_> = f.tasks.iter().filter_map(|t| t.merged.as_deref()).map(short).collect();
    let detail = Some(cut(&format!("Merged as {}", commits.join(", "))));
    Item { id: f.id.clone(), text: cut(&f.title), detail, ..Item::default() }
}

fn merged(t: &Task) -> String {
    format!("Merged as {}", short(t.merged.as_deref().unwrap_or_default()))
}

fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

/// The reviewers of the current round, not in its own order, which the aliases follow.
fn slots(t: &Task) -> impl Iterator<Item = &ReviewSlot> {
    let find = |p| t.round().and_then(|r| r.reviews.iter().find(|slot| slot.provider == p));
    Provider::ALL.into_iter().filter_map(find)
}

fn coder_label(t: &Task) -> String {
    format!("{}, coder", t.coder)
}

fn reviewer_label(p: Provider) -> String {
    format!("{p}, reviewer")
}

fn coder(t: &Task) -> Agent {
    let status = if t.phase == Phase::Coding { at_work(&t.worker, "Coding") } else { "Finished" };
    let task = t.worker.agent.as_ref().map(|a| a.id.clone());
    Agent { task, label: coder_label(t), status: status.into(), locked: false }
}

fn reviewer(t: &Task, slot: &ReviewSlot) -> Agent {
    let status = match slot.review {
        None => at_work(&slot.worker, "Reviewing"),
        Some(_) if t.phase == Phase::Reviewing => "In, hidden",
        Some(_) => "In",
    };
    // One whose review is in is on its way out.
    let agent = slot.worker.agent.as_ref().filter(|_| slot.review.is_none());
    Agent {
        task: agent.map(|a| a.id.clone()),
        label: reviewer_label(slot.provider),
        status: status.into(),
        locked: true,
    }
}

fn at_work(w: &Worker, doing: &'static str) -> &'static str {
    match (&w.agent, &w.question) {
        (_, Some(_)) => "Asked the lead",
        (Some(_), _) => doing,
        _ => "Starting",
    }
}
