use coordinator_mcp::model::{Action, AgentRef, Approval, Feature, FeatureState, Lead, Phase, Provider, State};
use coordinator_mcp::panel::{Item, Panel, REJECT, view};
use coordinator_mcp::review::ReviewDoc;
use serde_json::json;

use crate::plan::{build, draft, task};
use crate::rounds::{self, C1, approve, block};

fn agent(name: &str) -> AgentRef {
    AgentRef { id: format!("id-{name}"), name: name.into(), path: "/x".into() }
}

/// One lead whose feature runs, with these tasks. The first one is being written.
fn running(tasks: &[(&str, &[&str])]) -> State {
    let drafts = tasks.iter().map(|(key, needs)| task(key, needs)).collect();
    let mut f = build(draft(drafts)).unwrap();
    f.state = FeatureState::Running;
    f.release_tasks();
    f.tasks[0].worker.agent = Some(agent("coder"));
    let lead = Lead {
        id: "l1".into(),
        uid: "u".into(),
        repo: "/repo".into(),
        target: "main".into(),
        token_sha: String::new(),
        git_settings: None,
        agent: Some(agent("lead")),
    };
    State { leads: vec![lead], features: vec![f], ..State::default() }
}

fn show(s: &State) -> Panel {
    view(s, "l1", None, None)
}

fn section<'a>(p: &'a Panel, title: &str) -> &'a [Item] {
    &p.sections.iter().find(|s| s.title == title).unwrap().items
}

/// Each agent of an item: its label, its status, and whether its conversation opens.
fn agents(i: &Item) -> Vec<(&str, &str, bool)> {
    i.tasks.iter().map(|t| (t.label.as_str(), t.status.as_str(), t.task.is_some() && !t.locked)).collect()
}

fn in_review(s: &mut State) {
    let t = &mut s.features[0].tasks[0];
    rounds::in_review(t, C1);
    for slot in &mut t.rounds[0].reviews {
        slot.worker.agent = Some(agent(slot.provider.slug()));
    }
}

#[test]
fn while_nothing_is_planned_it_says_how_to_begin() {
    let mut s = running(&[("api", &[])]);
    assert_eq!(show(&s).note, None, "there is something to see");
    s.features.clear();
    let p = show(&s);
    assert_eq!(p.title, "Coordinator");
    assert!(p.sections.iter().all(|s| s.items.is_empty()));
    assert!(p.note.unwrap().contains("Ask the lead"));
    let p = view(&s, "l1", Some("Board can't be reached".into()), None);
    assert_eq!(p.note, None, "what is wrong comes first");
    assert_eq!(view(&s, "l1", None, Some("That didn't work".into())).note.unwrap(), "That didn't work");
}

#[test]
fn a_question_for_the_person_comes_with_its_buttons_and_the_version_they_answer() {
    let mut s = running(&[("api", &[])]);
    s.features[0].state = FeatureState::Draft;
    let action = Action::Start { feature: "f1".into(), target: "main".into() };
    let ask = |id: u32, lead: &str, action: &Action| Approval {
        id,
        lead: lead.into(),
        action: action.clone(),
        question: "Start \"T\"?\n\n- api".into(),
        nonce: format!("nonce{id}"),
    };
    // Another lead's, and one that no longer fits the plan.
    let old = Action::Start { feature: "f1".into(), target: "old-branch".into() };
    s.approvals = vec![ask(1, "l1", &action), ask(2, "l2", &action), ask(3, "l1", &old)];
    let p = show(&s);
    let [q] = section(&p, "Needs you") else { panic!("{p:?}") };
    assert_eq!((q.id.as_str(), q.version.as_str()), ("q1", "nonce1"));
    assert_eq!(q.text, "Start \"T\"?\n\n- api");
    assert_eq!(q.buttons.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(), ["approve", "reject"]);
    assert!(section(&p, "Running").is_empty(), "a plan that hasn't started runs nothing");
}

#[test]
fn a_running_task_says_where_it_is_and_who_works_on_it() {
    let mut s = running(&[("api", &[]), ("ui", &["api"])]);
    let p = show(&s);
    let [api, ui] = section(&p, "Running") else { panic!("{p:?}") };
    assert_eq!(api.id, "f1/api");
    assert_eq!(agents(api), [("Claude, coder", "Coding", true)]);
    assert_eq!(ui.detail.as_deref(), Some("Waits for api"));
    assert_eq!(agents(ui), [], "nobody works on it yet");

    in_review(&mut s);
    let p = show(&s);
    let api = &section(&p, "Running")[0];
    assert_eq!(api.detail.as_deref(), Some("In review, round 1: 0 of 3 in"));
    assert_eq!(
        agents(api),
        [
            ("Claude, coder", "Finished", true),
            ("Claude, reviewer", "Reviewing", false),
            ("Codex, reviewer", "Reviewing", false),
            ("Antigravity, reviewer", "Reviewing", false),
        ]
    );
    assert_eq!(api.tasks[2].task.as_deref(), Some("id-codex"), "Termic can still show how it is doing");
}

#[test]
fn work_that_nobody_reviews_waits_for_the_lead() {
    let mut s = running(&[("api", &[])]);
    s.features[0].tasks[0].report(C1, "main", "Added it").unwrap();
    let p = show(&s);
    let api = &section(&p, "Running")[0];
    assert_eq!(api.detail.as_deref(), Some("The coder is done with round 1. The lead decides what is next."));
    assert_eq!(agents(api), [("Claude, coder", "Finished", true)]);
}

#[test]
fn a_review_that_is_in_stays_sealed_until_all_are() {
    let mut s = running(&[("api", &[])]);
    in_review(&mut s);
    let t = &mut s.features[0].tasks[0];
    t.submit_review(Provider::Codex, block(C1, "zebra race")).unwrap();
    let shown = serde_json::to_string(&show(&s)).unwrap();
    assert!(shown.contains("In, hidden") && shown.contains("1 of 3 in"), "{shown}");
    assert!(!shown.contains("zebra") && !shown.contains("blocking"), "{shown}");

    let t = &mut s.features[0].tasks[0];
    t.submit_review(Provider::Claude, approve(C1, &[])).unwrap();
    t.submit_review(Provider::Antigravity, approve(C1, &[])).unwrap();
    let p = show(&s);
    let api = &section(&p, "Running")[0];
    assert_eq!(
        api.detail.as_deref().and_then(|d| d.lines().next()),
        Some("All reviews are in: 1 blocking finding. The lead decides what is next.")
    );
    assert_eq!(agents(api)[2], ("Codex, reviewer", "In", false));
}

#[test]
fn an_agent_that_is_stuck_needs_the_person_and_one_that_asked_does_not() {
    let mut s = running(&[("api", &[])]);
    s.features[0].tasks[0].worker.question = Some("Which timeout?".into());
    let p = show(&s);
    assert!(section(&p, "Needs you").is_empty(), "the lead answers that");
    assert_eq!(agents(&section(&p, "Running")[0]), [("Claude, coder", "Asked the lead", true)]);

    let w = &mut s.features[0].tasks[0].worker;
    w.question = None;
    w.watch.attention = Some("waits for input".into());
    let p = show(&s);
    let [stuck] = section(&p, "Needs you") else { panic!("{p:?}") };
    assert_eq!(stuck.text, "The coder of api waits for input");
    assert_eq!(agents(stuck), [("Claude, coder", "", true)]);
    assert!(stuck.buttons.is_empty());

    // A reviewer at a sign-in page is opened to fix that, sealed or not.
    s.features[0].tasks[0].worker.watch.attention = None;
    in_review(&mut s);
    let slot = s.features[0].tasks[0].slot_mut(Provider::Codex).unwrap();
    slot.worker.watch.attention = Some("waits for input".into());
    let p = show(&s);
    assert_eq!(agents(&section(&p, "Needs you")[0]), [("Codex, reviewer", "", true)]);
}

#[test]
fn reviews_can_be_read_once_all_are_in() {
    let mut s = running(&[("api", &[])]);
    in_review(&mut s);
    let review = |p: Provider| {
        let text = json!({"commit": C1, "verdict": "approve", "summary": format!("{p} looked"),
            "findings": [{"severity": "minor", "file": "a.rs", "line": 3, "title": "A typo", "detail": "teh"}]});
        ReviewDoc::parse(&text.to_string(), C1, &[]).unwrap()
    };
    let detail = |s: &State| section(&show(s), "Running")[0].detail.clone().unwrap();
    let t = |s: &mut State, p| s.features[0].tasks[0].submit_review(p, review(p)).unwrap();
    t(&mut s, Provider::Claude);
    t(&mut s, Provider::Codex);
    assert!(detail(&s).contains("2 of 3 in") && !detail(&s).contains("looked"));
    t(&mut s, Provider::Antigravity);
    let all = detail(&s);
    for needle in ["All reviews are in", "Reviewer A approves", "Codex looked", "A typo", "a.rs:3", "teh"] {
        assert!(all.contains(needle), "{needle} is missing: {all}");
    }
}

#[test]
fn board_being_away_and_a_note_are_told() {
    let s = running(&[("api", &[])]);
    let p = view(&s, "l1", Some("Board can't be reached: connection refused".into()), Some("That didn't work".into()));
    assert!(section(&p, "Needs you")[0].text.contains("connection refused"));
    assert_eq!(p.note.as_deref(), Some("That didn't work"));
    assert!(view(&s, "l2", None, None).sections.iter().all(|s| s.items.is_empty()), "another lead's panel");
}

#[test]
fn finished_work_is_listed_newest_first_and_cancelled_work_is_not() {
    let mut s = running(&[("api", &[])]);
    let mut f = s.features.remove(0);
    f.tasks[0].phase = Phase::Merged;
    f.tasks[0].merged = Some(C1.into());
    f.tasks[0].archived = f.tasks[0].worker.agent.take();
    f.state = FeatureState::Done;
    for n in 1..=12 {
        s.features.push(Feature { id: format!("f{n}"), title: format!("Feature {n}"), ..f.clone() });
    }
    s.features[4].state = FeatureState::Cancelled;
    let p = show(&s);
    let done = section(&p, "Done");
    assert_eq!(done.len(), 10);
    assert_eq!((done[0].text.as_str(), done[0].detail.as_deref()), ("Feature 12", Some("Merged as 1111111")));
    assert!(done.iter().all(|i| i.id != "f5"));
    assert_eq!(agents(&done[0]), [("Claude, coder", "Archived", true)], "its conversation is still there to read");

    let f = s.features.last_mut().unwrap();
    f.state = FeatureState::Running;
    f.tasks[0].reopen("It crashes").unwrap();
    let p = show(&s);
    assert_eq!(section(&p, "Running")[0].detail.as_deref(), Some("Open again after its merge: It crashes"));
}

#[test]
fn a_text_too_long_for_termic_is_cut_and_says_so() {
    let mut s = running(&[("api", &[])]);
    s.features[0].state = FeatureState::Draft;
    let action = Action::Start { feature: "f1".into(), target: "main".into() };
    let question = "é".repeat(9000);
    s.approvals = vec![Approval { id: 1, lead: "l1".into(), action, question, nonce: "n".into() }];
    let p = show(&s);
    let text = &section(&p, "Needs you")[0].text;
    assert!(text.chars().count() <= 4000);
    assert!(text.ends_with("The rest is in the lead's chat"), "{text}");
    let buttons = &section(&p, "Needs you")[0].buttons;
    assert_eq!(buttons.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(), [REJECT], "no yes to words nobody saw");
}
