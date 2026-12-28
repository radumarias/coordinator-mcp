use coordinator_mcp::model::{Feature, FindingStatus, Phase, Provider, RoundProgress, Task};
use coordinator_mcp::review::{ReviewDoc, ReviewFinding, Severity};
use serde_json::json;

use crate::plan::{draft, task};

pub const C1: &str = "1111111111111111111111111111111111111111";
const C2: &str = "2222222222222222222222222222222222222222";
const ALL: [Provider; 3] = Provider::ALL;

fn coding() -> Task {
    let f =
        Feature::from_draft("f1".into(), "ab12cd".into(), "l1".into(), draft(vec![task("api", &[])]), &ALL).unwrap();
    let mut t = f.tasks.into_iter().next().unwrap();
    t.phase = Phase::Coding;
    t
}

pub fn approve(commit: &str, fixed: &[&str]) -> ReviewDoc {
    let previous: Vec<_> = fixed.iter().map(|id| json!({"id": id, "status": "fixed"})).collect();
    let ids: Vec<String> = fixed.iter().map(|s| s.to_string()).collect();
    ReviewDoc::parse(
        &json!({"commit": commit, "verdict": "approve", "summary": "ok", "findings": [], "previous": previous})
            .to_string(),
        commit,
        &ids,
    )
    .unwrap()
}

pub fn block(commit: &str, title: &str) -> ReviewDoc {
    ReviewDoc::parse(
        &json!({"commit": commit, "verdict": "request_changes", "summary": "bug",
                "findings": [{"severity": "blocking", "file": "a.rs", "line": 1, "title": title, "detail": "d"},
                             {"severity": "minor", "title": "nit", "detail": "d"}]})
        .to_string(),
        commit,
        &[],
    )
    .unwrap()
}

/// A task whose first round is complete, with one blocking and one minor finding.
fn reviewed_with_a_blocker() -> Task {
    let mut t = coding();
    t.open_round(C1, "main", &ALL).unwrap();
    t.submit_review(Provider::Codex, block(C1, "race")).unwrap();
    t.submit_review(Provider::Claude, approve(C1, &[])).unwrap();
    t.submit_review(Provider::Antigravity, approve(C1, &[])).unwrap();
    t
}

#[test]
fn reviews_stay_sealed_until_the_third_is_in() {
    let mut t = coding();
    t.open_round(C1, "main", &ALL).unwrap();
    assert_eq!(t.phase, Phase::Reviewing);
    assert_eq!(t.submit_review(Provider::Codex, block(C1, "race")).unwrap(), RoundProgress::Waiting(2));
    assert_eq!(t.submit_review(Provider::Claude, approve(C1, &[])).unwrap(), RoundProgress::Waiting(1));
    let err = t.unsealed_reviews().unwrap_err().to_string();
    assert!(err.contains("1 of 3"), "{err}");
    assert!(!err.contains("race"), "the refusal leaks a finding: {err}");
    assert!(t.findings.is_empty(), "findings appear before the round is complete");
    assert_eq!(t.submit_review(Provider::Antigravity, approve(C1, &[])).unwrap(), RoundProgress::Complete);
    assert_eq!(t.phase, Phase::Reviewed);
    assert_eq!(t.unsealed_reviews().unwrap().len(), 3);
}

#[test]
fn unsealed_reviews_carry_no_provider_names() {
    let t = reviewed_with_a_blocker();
    let text = serde_json::to_string(&t.unsealed_reviews().unwrap()).unwrap().to_lowercase();
    for name in ["claude", "codex", "antigravity", "agy"] {
        assert!(!text.contains(name), "{name} in {text}");
    }
    let aliases: Vec<_> = t.unsealed_reviews().unwrap().into_iter().map(|r| r.reviewer).collect();
    assert_eq!(aliases, ["Reviewer A", "Reviewer B", "Reviewer C"]);
}

#[test]
fn only_an_assigned_reviewer_submits_and_only_once() {
    let mut t = coding();
    t.open_round(C1, "main", &ALL).unwrap();
    t.submit_review(Provider::Codex, approve(C1, &[])).unwrap();
    assert!(t.submit_review(Provider::Codex, approve(C1, &[])).is_err());
    assert!(t.submit_review(Provider::Claude, approve(C2, &[])).is_err(), "a review of another commit");
}

#[test]
fn a_round_opens_only_while_coding_and_only_on_a_new_commit() {
    let mut t = coding();
    t.open_round(C1, "main", &ALL).unwrap();
    assert!(t.open_round(C2, "main", &ALL).is_err());
    let mut t = reviewed_with_a_blocker();
    t.request_changes(&[], None).unwrap();
    assert!(t.open_round(C1, "main", &ALL).unwrap_err().to_string().contains("new commit"));
    t.open_round(C2, "main", &ALL).unwrap();
    assert_eq!(t.rounds.len(), 2);
}

#[test]
fn merging_needs_a_complete_round_the_same_commit_and_no_open_blocker() {
    let mut t = coding();
    assert!(t.merge_gate(C1, true, "main").is_err());
    t.open_round(C1, "main", &ALL).unwrap();
    t.submit_review(Provider::Claude, approve(C1, &[])).unwrap();
    t.submit_review(Provider::Codex, approve(C1, &[])).unwrap();
    assert!(t.merge_gate(C1, true, "main").unwrap_err().to_string().contains("1 of 3"));
    t.submit_review(Provider::Antigravity, approve(C1, &[])).unwrap();
    assert!(t.merge_gate(C2, true, "main").unwrap_err().to_string().contains("changed since"));
    assert!(t.merge_gate(C1, false, "main").unwrap_err().to_string().contains("uncommitted"));
    assert_eq!(t.merge_gate(C1, true, "main").unwrap(), C1);
}

#[test]
fn a_blocking_finding_stops_the_merge_until_it_is_waived() {
    let mut t = reviewed_with_a_blocker();
    let id = t.open_blockers()[0].id.clone();
    let err = t.merge_gate(C1, true, "main").unwrap_err().to_string();
    assert!(err.contains(&id), "{err}");
    assert!(t.waive(&id, "  ").is_err(), "a waiver needs a reason");
    assert!(t.waive("F99", "why").is_err());
    t.waive(&id, "Known and accepted").unwrap();
    assert!(t.waive(&id, "again").is_err());
    assert!(t.merge_gate(C1, true, "main").is_ok());
}

#[test]
fn a_finding_closes_only_when_all_three_say_it_is_fixed() {
    let mut t = reviewed_with_a_blocker();
    let id = t.open_blockers()[0].id.clone();
    let sent = t.request_changes(&[], None).unwrap();
    assert_eq!(sent.len(), 1, "only the blocking finding goes back by default");
    assert_eq!(t.phase, Phase::Coding);
    t.open_round(C2, "main", &ALL).unwrap();
    assert_eq!(t.previous_ids(), std::slice::from_ref(&id));
    t.submit_review(Provider::Claude, approve(C2, &[&id])).unwrap();
    t.submit_review(Provider::Codex, approve(C2, &[&id])).unwrap();
    let still_open = ReviewDoc::parse(
        &json!({"commit": C2, "verdict": "request_changes", "summary": "still there", "findings": [],
                "previous": [{"id": id, "status": "open"}]})
        .to_string(),
        C2,
        std::slice::from_ref(&id),
    )
    .unwrap();
    t.submit_review(Provider::Antigravity, still_open).unwrap();
    assert_eq!(t.open_blockers().len(), 1, "one reviewer still sees it");

    let mut t = reviewed_with_a_blocker();
    t.request_changes(&[], None).unwrap();
    t.open_round(C2, "main", &ALL).unwrap();
    for p in ALL {
        t.submit_review(p, approve(C2, &[&id])).unwrap();
    }
    assert!(t.open_blockers().is_empty());
    let f = t.findings.iter().find(|f| f.id == id).unwrap();
    assert_eq!(f.status, FindingStatus::Fixed { round: 2 });
    assert!(t.merge_gate(C2, true, "main").is_ok());
}

#[test]
fn changes_need_a_complete_round_and_something_to_change() {
    let mut t = coding();
    t.open_round(C1, "main", &ALL).unwrap();
    assert!(t.request_changes(&[], Some("please")).is_err());
    for p in ALL {
        t.submit_review(p, approve(C1, &[])).unwrap();
    }
    assert!(t.request_changes(&[], None).is_err(), "nothing to change");
    assert!(t.request_changes(&["F9".into()], None).is_err());
    assert!(t.request_changes(&[], Some("rename it")).is_ok());

    let mut t = reviewed_with_a_blocker();
    let minor = t.findings.iter().find(|f| f.title == "nit").unwrap().id.clone();
    assert_eq!(t.request_changes(&[minor], None).unwrap().len(), 2);
}

#[test]
fn a_minor_finding_that_was_sent_back_is_not_listed_as_ignored() {
    let mut t = coding();
    t.open_round(C1, "main", &ALL).unwrap();
    let mut r = approve(C1, &[]);
    r.findings.push(ReviewFinding {
        severity: Severity::Minor,
        file: None,
        line: None,
        title: "nit".into(),
        detail: "d".into(),
    });
    t.submit_review(Provider::Codex, r).unwrap();
    t.submit_review(Provider::Claude, approve(C1, &[])).unwrap();
    t.submit_review(Provider::Antigravity, approve(C1, &[])).unwrap();
    assert_eq!(t.open_minor().len(), 1);
    let id = t.findings[0].id.clone();
    t.request_changes(&[id], None).unwrap();
    assert!(t.open_minor().is_empty());
}

#[test]
fn nothing_left_to_change_brings_the_reviewed_commit_back() {
    let mut t = reviewed_with_a_blocker();
    t.request_changes(&[], None).unwrap();
    assert!(!t.settle(C1, "main"), "a blocker is open");
    let id = t.previous_ids()[0].clone();
    t.waive(&id, "intended").unwrap();
    assert!(!t.settle(C2, "main"), "that commit has no reviews");
    assert!(t.settle(C1, "main"));
    assert_eq!(t.merge_gate(C1, true, "main").unwrap(), C1);
}

#[test]
fn what_the_lead_asked_for_on_top_needs_a_new_commit() {
    let mut t = reviewed_with_a_blocker();
    let (blocker, nit) = (t.open_blockers()[0].id.clone(), t.open_minor()[0].id.clone());
    let mut with_a_note = t.clone();
    t.request_changes(&[nit], None).unwrap();
    let mut told_later = with_a_note.clone();
    with_a_note.request_changes(&[], Some("also rename it")).unwrap();
    told_later.request_changes(&[], None).unwrap();
    told_later.decide("also rename it".into());
    for mut t in [t, with_a_note, told_later] {
        t.waive(&blocker, "intended").unwrap();
        assert!(!t.settle(C1, "main"), "more than the blocker went back");
        assert!(t.open_round(C1, "main", &ALL).unwrap_err().to_string().contains("new commit"));
        t.open_round(C2, "main", &ALL).unwrap();
        for p in ALL {
            t.submit_review(p, block(C2, "race")).unwrap();
        }
        let ids = t.previous_ids();
        t.request_changes(&[], None).unwrap();
        ids.iter().for_each(|id| t.waive(id, "intended").unwrap());
        assert!(t.settle(C2, "main"), "only blockers went back this time");
    }
}

#[test]
fn another_target_needs_another_round_of_the_same_commit() {
    let mut t = coding();
    t.open_round(C1, "main", &ALL).unwrap();
    for p in ALL {
        t.submit_review(p, approve(C1, &[])).unwrap();
    }
    t.merge_gate(C1, true, "main").unwrap();
    let err = t.merge_gate(C1, false, "release").unwrap_err().to_string();
    assert!(err.contains("main") && err.contains("release"), "{err}");
    t.request_changes(&[], Some("for release")).unwrap();
    assert!(!t.settle(C1, "release"));
    t.open_round(C1, "release", &ALL).unwrap();
    assert_eq!(t.rounds.len(), 2);
}

#[test]
fn a_reviewer_cannot_tell_where_the_others_are() {
    let mut t = coding();
    let round = t.open_round(C1, "main", &ALL).unwrap();
    let mut suffixes: Vec<_> = round.reviews.iter().map(|r| r.worker.suffix.clone()).collect();
    suffixes.sort();
    suffixes.dedup();
    assert!(suffixes.len() == 3 && suffixes.iter().all(|s| s.len() > 6), "{suffixes:?}");
}
