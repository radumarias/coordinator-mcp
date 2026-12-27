use coordinator_mcp::model::{Feature, PlanDraft, Provider, TaskDraft};

pub fn task(key: &str, needs: &[&str]) -> TaskDraft {
    TaskDraft {
        key: key.into(),
        title: format!("Build {key}"),
        instructions: "Do it.".into(),
        needs: needs.iter().map(|s| s.to_string()).collect(),
        coder: None,
    }
}

pub fn draft(tasks: Vec<TaskDraft>) -> PlanDraft {
    PlanDraft { title: "Retry uploads".into(), request: "Add retry".into(), tasks, reviewers: None }
}

fn build(d: PlanDraft) -> anyhow::Result<Feature> {
    Feature::from_draft("f1".into(), "ab12cd".into(), "l1".into(), d)
}

#[test]
fn a_plan_gets_three_providers_by_default() {
    let f = build(draft(vec![task("api", &[])])).unwrap();
    assert_eq!(f.reviewers, vec![Provider::Claude, Provider::Codex, Provider::Antigravity]);
    assert_eq!(f.tasks[0].coder, Provider::Claude);
}

#[test]
fn fewer_than_three_different_reviewers_is_refused() {
    for reviewers in [
        vec![],
        vec![Provider::Claude, Provider::Codex],
        vec![Provider::Claude, Provider::Codex, Provider::Codex],
    ] {
        let mut d = draft(vec![task("api", &[])]);
        d.reviewers = Some(reviewers);
        let err = build(d).unwrap_err().to_string();
        assert!(err.contains("three different providers"), "{err}");
    }
}

#[test]
fn a_plan_needs_tasks_with_usable_keys() {
    assert!(build(draft(vec![])).is_err());
    for bad in ["", "API", "1api", "a/b", "../x", "a b", "-x", "x-", &"a".repeat(41)] {
        assert!(build(draft(vec![task(bad, &[])])).is_err(), "{bad:?} was accepted");
    }
    assert!(build(draft(vec![task("api", &[]), task("api", &[])])).is_err());
}

#[test]
fn needs_must_name_other_tasks_without_loops() {
    let err = build(draft(vec![task("api", &["nope"])])).unwrap_err().to_string();
    assert!(err.contains("nope"), "{err}");
    let err = build(draft(vec![task("a", &["b"]), task("b", &["a"])])).unwrap_err().to_string();
    assert!(err.contains("wait for each other"), "{err}");
    assert!(build(draft(vec![task("a", &["a"])])).is_err());
    assert!(build(draft(vec![task("a", &[]), task("b", &["a"]), task("c", &["a", "b"])])).is_ok());
}

#[test]
fn antigravity_cannot_be_the_coder_yet() {
    let mut t = task("api", &[]);
    t.coder = Some(Provider::Antigravity);
    let err = build(draft(vec![t])).unwrap_err().to_string();
    assert!(err.contains("Antigravity"), "{err}");
}

#[test]
fn providers_map_to_the_agents_termic_knows() {
    assert_eq!(Provider::Claude.termic_agent(), "claude");
    assert_eq!(Provider::Codex.termic_agent(), "codex");
    assert_eq!(Provider::Antigravity.termic_agent(), "agy");
}
