//! The list beside the lead's chat: what needs the person, what runs and what is done. Like
//! `status`, it says which reviews are in and never what a sealed one says.

use serde::Serialize;

use crate::model::{Action, Approval, Feature, FeatureState, Phase, Provider, ReviewSlot, Round, State, Task, Worker};
use crate::prompts;

pub const APPROVE: &str = "approve";
pub const REJECT: &str = "reject";

const TITLE: &str = "Coordinator";
/// How much text Termic takes in one place.
const MAX_TEXT: usize = 4000;
const CUT: &str = "…\n\nThe rest is in the lead's chat";
const DONE_SHOWN: usize = 10;
const HOW_TO_BEGIN: &str = "Nothing is planned yet. Ask the lead for a change. It drafts a plan, and the plan waits \
                            here for your approval.\n\nWhat the lead does itself, such as a review, is only in its chat.";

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

/// Takes the panel away.
pub fn nothing() -> Panel {
    Panel { title: TITLE.into(), ..Panel::default() }
}

/// What one lead's panel shows. `note` is why the last press did nothing.
pub fn view(s: &State, lead: &str, board_trouble: Option<String>, note: Option<String>) -> Panel {
    let section = |title: &str, items| Section { title: title.into(), items };
    let mut needs: Vec<Item> = questions(s, lead).map(|a| question(s, a)).collect();
    needs.extend(board_trouble.map(|text| Item { id: "board".into(), text, ..Item::default() }));
    let mut running = vec![];
    for f in features(s, lead, FeatureState::Running) {
        for t in &f.tasks {
            needs.extend(stuck(f, t));
            running.push(progress(f, t));
        }
    }
    let done = features(s, lead, FeatureState::Done).rev().take(DONE_SHOWN).map(finished).collect();
    let mut sections = vec![section("Needs you", needs), section("Running", running), section("Done", done)];
    for item in sections.iter_mut().flat_map(|s| &mut s.items) {
        cut(&mut item.text);
        item.detail.as_mut().map(cut);
    }
    let idle = sections.iter().all(|s| s.items.is_empty());
    let mut note = note.or_else(|| idle.then(|| HOW_TO_BEGIN.into()));
    note.as_mut().map(cut);
    Panel { title: TITLE.into(), note, sections }
}

/// The lead's questions.
pub fn questions<'a>(s: &'a State, lead: &'a str) -> impl Iterator<Item = &'a Approval> {
    s.open_questions().filter(move |a| a.lead == lead)
}

fn features<'a>(s: &'a State, lead: &'a str, state: FeatureState) -> impl DoubleEndedIterator<Item = &'a Feature> + 'a {
    s.features.iter().filter(move |f| f.lead == lead && f.state == state)
}

fn cut(text: &mut String) {
    if text.chars().count() > MAX_TEXT {
        *text = text.chars().take(MAX_TEXT - CUT.chars().count()).chain(CUT.chars()).collect();
    }
}

fn question(s: &State, a: &Approval) -> Item {
    let button = |id: &str, label: &str| Button { id: id.into(), label: label.into() };
    let mut buttons = vec![button(APPROVE, "Approve"), button(REJECT, "Not yet")];
    // A yes counts only for words the person could read, and these are cut.
    if a.question.chars().count() > MAX_TEXT {
        buttons.remove(0);
    }
    // Whose work the question is about.
    let task = match &a.action {
        Action::Start { .. } => None,
        Action::Merge { feature, task, .. } | Action::Waive { feature, task, .. } => {
            s.feature(feature).and_then(|f| f.task(task)).ok()
        }
    };
    Item {
        id: format!("q{}", a.id),
        version: a.nonce.clone(),
        text: a.question.clone(),
        buttons,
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
            text: format!("The {name} of {} {why}", t.key),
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
        Phase::Coding if t.merged.is_some() => {
            format!("Open again after its merge: {}", t.reopened.last().map(String::as_str).unwrap_or_default())
        }
        Phase::Coding if round == 1 => "The code is being written".into(),
        Phase::Coding => format!("The coder makes the changes for round {round}"),
        Phase::Reviewing => {
            let (missing, all) = t.round().map_or((0, 0), |r| (r.missing(), r.reviews.len()));
            format!("In review, round {round}: {} of {all} in", all - missing)
        }
        Phase::Reported if slots(t).next().is_none() => {
            format!("The coder is done with round {round}. The lead decides what is next.")
        }
        Phase::Reported => {
            let found = match t.open_blockers().len() {
                0 => "nothing blocking".into(),
                1 => "1 blocking finding".into(),
                n => format!("{n} blocking findings"),
            };
            let reviews = t.unsealed_reviews().unwrap_or_default();
            let reviews: String = reviews.iter().map(|r| format!("\n\n{}", prompts::review_text(r))).collect();
            format!("All reviews are in: {found}. The lead decides what is next.{reviews}")
        }
        Phase::Merged => merged(t),
        Phase::Cancelled => "Cancelled".into(),
    };
    let mut tasks = vec![];
    if !matches!(t.phase, Phase::Waiting | Phase::Cancelled) {
        tasks.push(coder(t));
    }
    if matches!(t.phase, Phase::Reviewing | Phase::Reported) {
        tasks.extend(slots(t).map(|slot| reviewer(t, slot)));
    }
    Item { id: format!("{}/{}", f.id, t.key), text, detail: Some(detail), tasks, ..Item::default() }
}

fn finished(f: &Feature) -> Item {
    let commits: Vec<_> = f.tasks.iter().filter_map(|t| t.merged.as_deref()).map(short).collect();
    let detail = Some(format!("Merged as {}", commits.join(", ")));
    let tasks = f.tasks.iter().filter(|t| t.archived.is_some()).map(coder).collect();
    Item { id: f.id.clone(), text: f.title.clone(), detail, tasks, ..Item::default() }
}

fn merged(t: &Task) -> String {
    format!("Merged as {}", short(t.merged.as_deref().unwrap_or_default()))
}

fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

/// The reviewers of the current round, if the lead asked for any.
fn slots(t: &Task) -> impl Iterator<Item = &ReviewSlot> {
    t.round().into_iter().flat_map(Round::by_provider)
}

fn coder_label(t: &Task) -> String {
    format!("{}, coder", t.coder)
}

fn reviewer_label(p: Provider) -> String {
    format!("{p}, reviewer")
}

fn coder(t: &Task) -> Agent {
    let status = match t.phase {
        Phase::Coding => at_work(&t.worker, "Coding"),
        Phase::Merged => "Archived",
        _ => "Finished",
    };
    let task = t.worker.agent.as_ref().or(t.archived.as_ref()).map(|a| a.id.clone());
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
