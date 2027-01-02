//! What Board is told at each step of the plan: one function for each change of state.
//!
//! Every task has a code task on Board each time its coder works on it, a review task for each review,
//! and a merge task that waits for whatever is last. One that is opened again gets another merge task.

use super::COORDINATOR;
use super::seat::Seat;
use crate::model::{BoardOp, Feature, LEAD, Phase, Round, State, Task};
use crate::prompts;

fn merge_key(f: &Feature, task: &str) -> String {
    let again = f.task(task).map_or(0, |t| t.reopened.len());
    let again = if again > 0 { format!("/{}", again + 1) } else { String::new() };
    format!("{}/{task}/merge{again}", f.id)
}

fn merge_task(f: &Feature, task: &str, coder: &Seat) -> BoardOp {
    BoardOp::Task {
        key: merge_key(f, task),
        channel: f.channel(),
        who: COORDINATOR.into(),
        step: "merge".into(),
        text: format!("Merge {task}"),
        needs: vec![coder.board_key()],
    }
}

fn new_task(f: &Feature, seat: &Seat, text: String, needs: Vec<String>) -> BoardOp {
    let step = if seat.reviewer.is_some() { "review" } else { "code" };
    BoardOp::Task { key: seat.board_key(), channel: f.channel(), who: seat.profile(), step: step.into(), text, needs }
}

fn claim(seat: &Seat) -> BoardOp {
    BoardOp::Claim { key: seat.board_key(), who: seat.profile() }
}

/// Posts in the feature's discussion.
pub fn say(s: &mut State, f: &Feature, who: &str, to: Option<String>, text: String) {
    s.queue(BoardOp::Say { thread: f.id.clone(), who: who.into(), to, text });
}

pub fn started(s: &mut State, f: &Feature) {
    let text = format!("**{}**\n\n{}", f.title, f.request);
    s.queue(BoardOp::Thread { key: f.id.clone(), channel: f.channel(), text });
    for t in &f.tasks {
        let coder = Seat::coder(f, t);
        let needs = t.needs.iter().map(|n| merge_key(f, n)).collect();
        s.queue(new_task(f, &coder, format!("**{}: {}**\n\n{}", t.key, t.title, t.instructions), needs));
        s.queue(merge_task(f, &t.key, &coder));
    }
}

/// The task goes back to its coder after the merge, because of `issue`.
pub fn reopened(s: &mut State, f: &Feature, t: &Task, issue: &str) {
    let coder = Seat::coder(f, t);
    say(s, f, LEAD, None, format!("{} is open again: {issue}", t.key));
    s.queue(new_task(f, &coder, format!("**{}: open again**\n\n{issue}", t.key), vec![]));
    s.queue(merge_task(f, &t.key, &coder));
}

/// An agent sits down to work.
pub fn taken(s: &mut State, seat: &Seat) {
    // Unless it takes over from one that was archived.
    if !s.claims.contains_key(&seat.board_key()) {
        s.queue(claim(seat));
    }
}

/// The lead sent a task back to its coder, whose seat is for the next round now.
pub fn changes_requested(s: &mut State, f: &Feature, coder: &Seat, text: String) {
    say(s, f, LEAD, Some(coder.profile()), text);
    let title = format!("{}: changes after round {}", coder.task, coder.round - 1);
    s.queue(new_task(f, coder, title, vec![]));
    s.queue(claim(coder));
    s.queue(BoardOp::Needs { key: merge_key(f, &coder.task), needs: vec![coder.board_key()] });
}

pub fn asked(s: &mut State, f: &Feature, coder: &Seat, question: &str) {
    say(s, f, &coder.profile(), Some(LEAD.into()), question.into());
    s.queue(BoardOp::Block { key: coder.board_key(), who: coder.profile(), question: question.into() });
}

/// The lead wrote to a coder. `answered` says whether that was the answer to a question.
pub fn told(s: &mut State, f: &Feature, coder: &Seat, text: &str, answered: bool) {
    say(s, f, LEAD, Some(coder.profile()), text.into());
    if answered {
        s.queue(BoardOp::Unblock { key: coder.board_key() });
        s.queue(claim(coder));
    }
}

/// The coder finished with `commit`.
pub fn reported(s: &mut State, f: &Feature, coder: &Seat, commit: &str, summary: &str) {
    say(s, f, &coder.profile(), None, format!("Finished round {} at {commit}: {summary}", coder.round));
    let result = format!("commit {commit}");
    s.queue(BoardOp::Complete { key: coder.board_key(), who: coder.profile(), result });
}

fn review_keys(f: &Feature, t: &Task, round: &Round) -> Vec<String> {
    round.by_provider().map(|slot| Seat::reviewer(f, t, slot.provider).board_key()).collect()
}

/// The lead has others look at what the coder reported.
pub fn reviews_started(s: &mut State, f: &Feature, t: &Task, round: &Round) {
    for slot in round.by_provider() {
        let text = format!("Review {} at {} ({})", t.key, round.commit, slot.provider);
        s.queue(new_task(f, &Seat::reviewer(f, t, slot.provider), text, vec![]));
    }
    s.queue(BoardOp::Needs { key: merge_key(f, &t.key), needs: review_keys(f, t, round) });
}

/// The lead goes on without the reviews of these. `f` is as it is without them.
pub fn reviews_stopped(s: &mut State, f: &Feature, t: &Task, stopped: &[Seat]) {
    let left = t.round().map_or_else(Vec::new, |round| review_keys(f, t, round));
    s.queue(BoardOp::Needs { key: merge_key(f, &t.key), needs: left });
    for seat in stopped {
        s.queue(BoardOp::Cancel { key: seat.board_key(), reason: "the lead went on without it".into() });
    }
}

/// A review arrived. Nothing on Board says what is in it.
pub fn reviewed(s: &mut State, reviewer: &Seat) {
    let result = "review received".into();
    s.queue(BoardOp::Complete { key: reviewer.board_key(), who: reviewer.profile(), result });
}

/// All reviews of `t` are in, so everyone may read them.
pub fn opened(s: &mut State, f: &Feature, t: &Task) -> anyhow::Result<()> {
    for r in t.unsealed_reviews()? {
        say(s, f, COORDINATOR, None, prompts::review_text(&r));
    }
    Ok(())
}

pub fn merged(s: &mut State, f: &Feature, task: &str, target: &str, commit: &str) {
    let result = format!("merged as {commit}");
    s.queue(BoardOp::Complete { key: merge_key(f, task), who: COORDINATOR.into(), result });
    say(s, f, COORDINATOR, None, format!("Merged {task} into {target} as {commit}."));
}

/// `f` as it was before it was cancelled.
pub fn cancelled(s: &mut State, f: &Feature) {
    for t in f.tasks.iter().filter(|t| t.phase != Phase::Merged) {
        let mut open = vec![merge_key(f, &t.key)];
        match (t.phase, t.round()) {
            (Phase::Waiting | Phase::Coding, _) => open.push(Seat::coder(f, t).board_key()),
            (Phase::Reviewing, Some(round)) => {
                open.extend(round.pending().map(|slot| Seat::reviewer(f, t, slot.provider).board_key()));
            }
            _ => {}
        }
        for key in open {
            s.queue(BoardOp::Cancel { key, reason: "the plan was cancelled".into() });
        }
    }
}
