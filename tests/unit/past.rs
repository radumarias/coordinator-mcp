use coordinator_mcp::model::{FeatureState, Phase, State};
use coordinator_mcp::past;

use crate::plan::{build, draft, task};
use crate::rounds::C1;

/// Two finished features and one that is only drafted.
fn state() -> State {
    let mut s = State::default();
    for (id, title, file) in [("f1", "Retry uploads", "src/upload.rs"), ("f2", "Dark mode", "src/theme.rs")] {
        let mut f = build(draft(vec![task("api", &[])])).unwrap();
        (f.id, f.title, f.request, f.state) = (id.into(), title.into(), title.into(), FeatureState::Done);
        let t = &mut f.tasks[0];
        (t.phase, t.title, t.files) = (Phase::Merged, format!("Build {title}"), vec![file.into()]);
        t.report = Some("Waits longer each time".into());
        t.merged = Some(if id == "f1" { C1.into() } else { "9".repeat(40) });
        s.features.push(f);
    }
    let mut f = build(draft(vec![task("api", &[])])).unwrap();
    (f.id, f.title) = ("f3".into(), "Retry downloads".into());
    s.features.push(f);
    s
}

fn found(query: &str) -> Vec<String> {
    past::find(&state(), "l1", query).iter().map(|(f, _)| f.id.clone()).collect()
}

#[test]
fn a_past_task_is_found_by_its_words_its_files_and_its_commit() {
    assert_eq!(found("the UPLOADS, retry?"), ["f1"], "and nothing that was only drafted");
    assert_eq!(found("src/theme.rs"), ["f2"]);
    assert_eq!(found(&C1[..8]), ["f1"]);
    assert_eq!(found("waits longer dark"), ["f2", "f1"], "the one that says more of it comes first");
    assert_eq!(found("zebra"), [""; 0]);
    assert_eq!(found("#42"), [""; 0], "that is no reason to list them all");
    assert_eq!(found("api"), ["f2", "f1"], "a short word counts when there is no other");
    assert_eq!(found("dark & ui - #"), ["f2"], "a lone sign is no word");
    assert_eq!(found("ui & -"), [""; 0]);
    assert_eq!(found("&"), [""; 0]);
    assert_eq!(found(""), ["f2", "f1"], "without words, the newest first");
    assert!(past::find(&state(), "l2", "uploads").is_empty(), "those of another repository");
}
