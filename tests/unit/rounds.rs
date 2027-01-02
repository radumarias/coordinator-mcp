use coordinator_mcp::model::{FindingStatus, Phase, Provider, RoundProgress, Task};
use coordinator_mcp::review::{ReviewDoc, ReviewFinding, Severity};
use serde_json::json;

use crate::plan::{build, draft, task};

pub const C1: &str = "1111111111111111111111111111111111111111";
const C2: &str = "2222222222222222222222222222222222222222";
const ALL: [Provider; 3] = Provider::ALL;

fn coding() -> Task {
    let mut t = build(draft(vec![task("api", &[])])).unwrap().tasks.remove(0);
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

/// The coder reports `commit`, and all three reviewers start on it.
pub fn in_review(t: &mut Task, commit: &str) {
    assert!(t.report(commit, "main", "Done").unwrap());
    t.start_reviews(&ALL, None).unwrap();
}

/// A task whose first round is complete, with one blocking and one minor finding.
fn reviewed_with_a_blocker() -> Task {
    let mut t = coding();
    in_review(&mut t, C1);
    t.submit_review(Provider::Codex, block(C1, "race")).unwrap();
    t.submit_review(Provider::Claude, approve(C1, &[])).unwrap();
    t.submit_review(Provider::Antigravity, approve(C1, &[])).unwrap();
    t
}

#[test]
fn reviews_stay_sealed_until_the_third_is_in() {
    let mut t = coding();
    in_review(&mut t, C1);
    assert_eq!(t.phase, Phase::Reviewing);
    assert_eq!(t.submit_review(Provider::Codex, block(C1, "race")).unwrap(), RoundProgress::Waiting(2));
    assert_eq!(t.submit_review(Provider::Claude, approve(C1, &[])).unwrap(), RoundProgress::Waiting(1));
    let err = t.unsealed_reviews().unwrap_err().to_string();
    assert!(err.contains("1 of 3"), "{err}");
    assert!(!err.contains("race"), "the refusal leaks a finding: {err}");
    assert!(t.findings.is_empty(), "findings appear before the round is complete");
    assert_eq!(t.submit_review(Provider::Antigravity, approve(C1, &[])).unwrap(), RoundProgress::Complete);
    assert_eq!(t.phase, Phase::Reported);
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
    in_review(&mut t, C1);
    t.submit_review(Provider::Codex, approve(C1, &[])).unwrap();
    assert!(t.submit_review(Provider::Codex, approve(C1, &[])).is_err());
    assert!(t.submit_review(Provider::Claude, approve(C2, &[])).is_err(), "a review of another commit");
}

#[test]
fn a_coder_reports_while_it_codes_and_the_same_commit_opens_no_new_round() {
    let mut t = coding();
    in_review(&mut t, C1);
    assert!(t.report(C2, "main", "Done").is_err());
    let mut t = reviewed_with_a_blocker();
    t.request_changes(&[], None).unwrap();
    assert!(!t.report(C1, "main", "That is intended").unwrap(), "nothing new to review");
    assert_eq!((t.phase, t.rounds.len()), (Phase::Reported, 1));
    assert_eq!(t.report.as_deref(), Some("That is intended"));
    assert_eq!(t.open_blockers().len(), 1, "its word alone closes no finding");
    t.request_changes(&[], None).unwrap();
    assert!(t.report(C2, "main", "Fixed").unwrap());
    assert_eq!(t.rounds.len(), 2);
}

#[test]
fn the_lead_decides_whether_and_by_whom_a_commit_is_reviewed() {
    let mut t = coding();
    assert!(t.start_reviews(&ALL, None).is_err(), "there is no commit yet");
    t.report(C1, "main", "Done").unwrap();
    assert_eq!(t.merge_gate(C1, true, "main").unwrap(), C1, "reviews aren't forced on it");
    assert!(t.start_reviews(&[], None).is_err());
    let brief = Some("Only look at the locking".to_string());
    let round = t.start_reviews(&[Provider::Codex, Provider::Codex], brief.clone()).unwrap();
    assert_eq!((round.number, round.reviews.len(), &round.brief), (1, 1, &brief));
    assert!(t.start_reviews(&ALL, None).unwrap_err().to_string().contains("under way"));
    t.submit_review(Provider::Codex, block(C1, "race")).unwrap();

    // Others look at the same commit afterwards, and answer what the first one found.
    let id = t.open_blockers()[0].id.clone();
    assert_eq!(t.start_reviews(&[Provider::Claude], None).unwrap().number, 2);
    assert_eq!(t.previous_ids(), std::slice::from_ref(&id));
    t.submit_review(Provider::Claude, approve(C1, &[&id])).unwrap();
    assert!(t.open_blockers().is_empty());
    assert_eq!(t.unsealed_reviews().unwrap().len(), 1);
}

#[test]
fn reviews_that_do_not_come_are_stopped_and_the_others_open() {
    let mut t = coding();
    assert!(t.stop_reviews().is_err());
    in_review(&mut t, C1);
    t.submit_review(Provider::Codex, block(C1, "race")).unwrap();
    assert_eq!(t.stop_reviews().unwrap().len(), 2);
    assert_eq!((t.phase, t.unsealed_reviews().unwrap().len()), (Phase::Reported, 1));
    assert_eq!(t.open_blockers().len(), 1);

    // With none at all, nothing counts as fixed.
    t.start_reviews(&[Provider::Claude], None).unwrap();
    t.stop_reviews().unwrap();
    assert_eq!(t.open_blockers().len(), 1);
    t.merge_gate(C1, true, "main").unwrap();
}

#[test]
fn merging_needs_a_reported_commit_that_did_not_change_and_no_review_under_way() {
    let mut t = coding();
    assert!(t.merge_gate(C1, true, "main").is_err());
    in_review(&mut t, C1);
    t.submit_review(Provider::Claude, approve(C1, &[])).unwrap();
    t.submit_review(Provider::Codex, approve(C1, &[])).unwrap();
    assert!(t.merge_gate(C1, true, "main").unwrap_err().to_string().contains("1 of 3"));
    t.submit_review(Provider::Antigravity, approve(C1, &[])).unwrap();
    assert!(t.merge_gate(C2, true, "main").unwrap_err().to_string().contains("changed since"));
    assert!(t.merge_gate(C1, false, "main").unwrap_err().to_string().contains("uncommitted"));
    assert_eq!(t.merge_gate(C1, true, "main").unwrap(), C1);
    t.request_changes(&[], Some("rename it")).unwrap();
    assert!(t.merge_gate(C1, true, "main").unwrap_err().to_string().contains("still working"));
}

#[test]
fn a_blocking_finding_is_open_until_it_is_waived_with_a_reason() {
    let mut t = reviewed_with_a_blocker();
    let id = t.open_blockers()[0].id.clone();
    assert!(t.waive(&id, "  ").is_err(), "a waiver needs a reason");
    assert!(t.waive("F99", "why").is_err());
    t.waive(&id, "Known and accepted").unwrap();
    assert!(t.waive(&id, "again").is_err());
    assert!(t.open_blockers().is_empty());
}

#[test]
fn a_finding_closes_only_when_all_three_say_it_is_fixed() {
    let mut t = reviewed_with_a_blocker();
    let id = t.open_blockers()[0].id.clone();
    let sent = t.request_changes(&[], None).unwrap();
    assert_eq!(sent.len(), 1, "only the blocking finding goes back by default");
    assert_eq!(t.phase, Phase::Coding);
    in_review(&mut t, C2);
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
    in_review(&mut t, C2);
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
    in_review(&mut t, C1);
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
    in_review(&mut t, C1);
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
fn another_target_needs_another_report_of_the_same_commit() {
    let mut t = coding();
    t.report(C1, "main", "Done").unwrap();
    let err = t.merge_gate(C1, false, "release").unwrap_err().to_string();
    assert!(err.contains("main") && err.contains("release"), "{err}");
    t.request_changes(&[], Some("for release")).unwrap();
    assert!(t.report(C1, "release", "Done").unwrap());
    assert_eq!(t.rounds.len(), 2);
}

#[test]
fn a_merged_task_opens_again_with_what_came_up() {
    let mut t = coding();
    t.report(C1, "main", "Done").unwrap();
    assert!(t.reopen("It crashes").is_err(), "it isn't merged");
    t.phase = Phase::Merged;
    t.merged = Some(C1.into());
    assert!(t.reopen(" ").is_err());
    t.reopen("It crashes on empty input").unwrap();
    assert_eq!((t.phase, t.current_round()), (Phase::Coding, 2));
    assert!(t.decisions.last().unwrap().contains("empty input"), "reviewers know it too");
    assert!(t.report(C2, "main", "Fixed").unwrap());
}

#[test]
fn a_reviewer_cannot_tell_where_the_others_are() {
    let mut t = coding();
    in_review(&mut t, C1);
    let mut suffixes: Vec<_> = t.round().unwrap().reviews.iter().map(|r| r.worker.suffix.clone()).collect();
    suffixes.sort();
    suffixes.dedup();
    assert!(suffixes.len() == 3 && suffixes.iter().all(|s| s.len() > 6), "{suffixes:?}");
}
