use coordinator_mcp::review::{PreviousStatus, ReviewDoc, Severity, Verdict};
use serde_json::{Value, json};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn parse(v: Value, previous: &[&str]) -> anyhow::Result<ReviewDoc> {
    let previous: Vec<String> = previous.iter().map(|s| s.to_string()).collect();
    ReviewDoc::parse(&v.to_string(), COMMIT, &previous)
}

fn finding(severity: &str) -> Value {
    json!({"severity": severity, "file": "src/a.rs", "line": 3, "title": "Off by one", "detail": "Loops once too often."})
}

#[test]
fn an_approval_with_minor_findings_is_valid() {
    let r =
        parse(json!({"commit": COMMIT, "verdict": "approve", "summary": "Fine", "findings": [finding("minor")]}), &[])
            .unwrap();
    assert_eq!(r.verdict, Verdict::Approve);
    assert_eq!(r.findings[0].severity, Severity::Minor);
}

#[test]
fn a_review_of_another_commit_is_refused() {
    let err = parse(json!({"commit": "f".repeat(40), "verdict": "approve", "summary": "Fine", "findings": []}), &[])
        .unwrap_err()
        .to_string();
    assert!(err.contains("commit"), "{err}");
}

#[test]
fn the_verdict_must_match_the_findings() {
    let approve = json!({"commit": COMMIT, "verdict": "approve", "summary": "x", "findings": [finding("blocking")]});
    assert!(parse(approve, &[]).unwrap_err().to_string().contains("blocking"));
    let changes =
        json!({"commit": COMMIT, "verdict": "request_changes", "summary": "x", "findings": [finding("minor")]});
    assert!(parse(changes, &[]).unwrap_err().to_string().contains("blocking"));
}

#[test]
fn an_earlier_finding_still_open_is_a_reason_to_request_changes() {
    let doc = json!({"commit": COMMIT, "verdict": "request_changes", "summary": "x", "findings": [],
                     "previous": [{"id": "F1", "status": "open", "note": "same bug"}]});
    let r = parse(doc.clone(), &["F1"]).unwrap();
    assert_eq!(r.previous[0].status, PreviousStatus::Open);
    let mut approve = doc;
    approve["verdict"] = json!("approve");
    assert!(parse(approve, &["F1"]).is_err());
}

#[test]
fn every_earlier_finding_needs_an_answer_and_no_others() {
    let doc = |previous: Value| json!({"commit": COMMIT, "verdict": "approve", "summary": "x", "findings": [], "previous": previous});
    let err = parse(doc(json!([])), &["F1"]).unwrap_err().to_string();
    assert!(err.contains("F1"), "{err}");
    let err = parse(doc(json!([{"id": "F1", "status": "fixed"}, {"id": "F9", "status": "fixed"}])), &["F1"])
        .unwrap_err()
        .to_string();
    assert!(err.contains("F9"), "{err}");
    assert!(parse(doc(json!([{"id": "F1", "status": "fixed"}, {"id": "F1", "status": "open"}])), &["F1"]).is_err());
    assert!(parse(doc(json!([{"id": "F1", "status": "fixed"}])), &["F1"]).is_ok());
}

#[test]
fn half_written_or_oversized_files_are_refused() {
    assert!(ReviewDoc::parse("{\"commit\": ", COMMIT, &[]).is_err());
    assert!(ReviewDoc::parse("", COMMIT, &[]).is_err());
    let big = json!({"commit": COMMIT, "verdict": "approve", "summary": "x".repeat(300_000), "findings": []});
    assert!(parse(big, &[]).unwrap_err().to_string().contains("too large"));
    let empty = json!({"commit": COMMIT, "verdict": "approve", "summary": "  ", "findings": []});
    assert!(parse(empty, &[]).is_err());
}

#[test]
fn a_review_cannot_carry_terminal_control_codes() {
    let v = json!({"commit": COMMIT, "verdict": "request_changes", "summary": "a\u{1b}[201~b\nc",
                   "findings": [{"severity": "blocking", "title": "x\u{3}y", "detail": "\u{9b}z"}]});
    let r = parse(v, &[]).unwrap();
    assert_eq!(r.summary, "a[201~b\nc");
    assert_eq!((r.findings[0].title.as_str(), r.findings[0].detail.as_str()), ("xy", "z"));
}
