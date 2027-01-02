use std::path::Path;
use std::time::Duration;

use coordinator_mcp::model::Provider;
use coordinator_mcp::panel::Panel;
use coordinator_mcp::runner::termic::TermicRunner;
use coordinator_mcp::runner::{
    AgentRunner, Defaults, McpAccess, PanelEnd, Place, Press, Sandbox, StartSpec, WaitOutcome,
};

use crate::support::{commit, eventually, fake_termic, git, repo};

fn runner(dir: &Path) -> TermicRunner {
    TermicRunner::new(fake_termic(), dir.join("agents")).with_env("FAKE_TERMIC_DIR", dir.join("termic"))
}

fn spec(repo: &Path) -> StartSpec {
    StartSpec {
        name: "f1-api".into(),
        repo: repo.into(),
        provider: Provider::Claude,
        beside: None,
        prompt: "Do \"it\"\nplease".into(),
        place: Place::NewWorktree { base: "main".into() },
        mcp: None,
        sandbox: Sandbox::Files,
        yolo: true,
        edits: true,
    }
}

#[tokio::test]
async fn an_agent_is_started_messaged_waited_for_and_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let r = runner(dir.path());
    let mcp = McpAccess { url: "http://127.0.0.1:1/agent".into(), token: "t0ken".into() };
    let a = r.start(&StartSpec { mcp: Some(mcp), ..spec(&repo) }).await.unwrap();
    assert!(r.find("f1-api").await.unwrap().unwrap().open);
    let token_file = repo.join(".git/coord/f1-api.json");
    assert!(std::fs::read_to_string(&token_file).unwrap().contains("t0ken"), "where its sandbox lets it read");
    assert!(a.path.join("README.md").exists());
    let saved = std::fs::read_to_string(dir.path().join(format!("termic/{}.task.json", a.id))).unwrap();
    assert!(saved.contains("Do \\\"it\\\"\\nplease"), "{saved}");

    assert_eq!(r.wait(&a.id, Duration::from_secs(1)).await.unwrap(), WaitOutcome::Running);
    let state = dir.path().join(format!("termic/{}.state", a.id));
    std::fs::write(&state, "needs_input").unwrap();
    assert_eq!(r.wait(&a.id, Duration::from_secs(5)).await.unwrap(), WaitOutcome::NeedsInput);
    std::fs::write(&state, "done").unwrap();
    assert_eq!(r.wait(&a.id, Duration::from_secs(5)).await.unwrap(), WaitOutcome::Stopped);
    std::fs::write(&state, "unknown").unwrap();
    assert!(r.wait(&a.id, Duration::from_secs(5)).await.is_err());

    r.send(&a.id, "- a note\nwith two lines", true).await.expect("also without a sign when its turn ends");
    let inbox = std::fs::read_to_string(dir.path().join(format!("termic/{}.inbox", a.id))).unwrap();
    assert!(inbox.contains("- a note\\nwith two lines"), "{inbox}");

    let stopped = r.stop(&a).await.unwrap().unwrap();
    assert_eq!(stopped, a);
    assert!(a.path.exists(), "only its program ends");
    assert!(!token_file.exists(), "its token goes with it");
    assert!(!r.find(&a.id).await.unwrap().unwrap().open);
    r.remove(&a).await.unwrap();
    assert!(!a.path.exists());
    assert!(r.stop(&a).await.unwrap().is_none(), "already archived is fine");
}

#[tokio::test]
async fn an_agent_started_before_a_crash_is_found_again() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let r = runner(dir.path());
    assert!(r.find("f1-api").await.unwrap().is_none());
    let a = r.start(&spec(&repo)).await.unwrap();
    assert_eq!(r.find("f1-api").await.unwrap().unwrap().agent, a);
    assert_eq!(r.find(&a.id).await.unwrap().unwrap().agent, a, "also by its id");
    std::fs::write(dir.path().join(format!("termic/{}.state", a.id)), "inactive").unwrap();
    assert!(!r.find("f1-api").await.unwrap().unwrap().open, "its tab was closed");
    std::fs::write(dir.path().join(format!("termic/{}.state", a.id)), "exited").unwrap();
    assert!(!r.find("f1-api").await.unwrap().unwrap().open, "its program ended, and its tab is still there");
    assert!(r.send(&a.id, "are you there?", false).await.is_err());
    r.send(&a.id, "are you there?", true).await.expect("a message opens it again");
    assert!(r.find("f1-api").await.unwrap().unwrap().open);
    r.send(&a.id, "x\u{1b}[201~\u{3}\u{9b}y\n\tz", true).await.unwrap();
    let inbox = std::fs::read_to_string(dir.path().join(format!("termic/{}.inbox", a.id))).unwrap();
    assert!(inbox.contains(r"x[201~y\n\tz"), "nothing that acts as a key press gets through: {inbox}");
}

#[tokio::test]
async fn termic_not_running_is_said_plainly() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    std::fs::create_dir_all(dir.path().join("termic")).unwrap();
    std::fs::write(dir.path().join("termic/app-not-running"), "").unwrap();
    let r = runner(dir.path());
    let err = format!("{:#}", r.start(&spec(&repo)).await.unwrap_err());
    assert!(err.contains("not running"), "{err}");
    assert!(r.find("f1-api").await.is_err(), "not running is not the same as not found");
}

#[tokio::test]
async fn a_reviewer_opens_in_the_folder_that_was_prepared() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let r = runner(dir.path());
    r.start(&StartSpec { name: "lead".into(), place: Place::MainCheckout, ..spec(&repo) }).await.unwrap();
    let c = coordinator_mcp::git::head(&repo).await.unwrap();
    let place = repo.parent().unwrap().join("review");
    let path = coordinator_mcp::git::add_review_copy(&repo, &place, &c, &c).await.unwrap();
    let review = StartSpec { place: Place::Existing { path: path.clone() }, sandbox: Sandbox::Full, ..spec(&repo) };
    let a = r.start(&review).await.unwrap();
    assert_eq!(a.path, path);
    assert!(r.is_sandboxed(&a, Sandbox::Full).await.unwrap());
    r.remove(&a).await.unwrap();
    assert!(!path.exists());

    coordinator_mcp::git::add_review_copy(&repo, &place, &c, &c).await.unwrap();
    std::fs::write(dir.path().join("termic/docker-by-default"), "").unwrap();
    let a = r.start(&review).await.unwrap();
    assert_eq!(
        r.is_sandboxed(&a, Sandbox::Full).await.unwrap(),
        !r.isolates(),
        "where there is no sandbox, none can be missing"
    );
}

#[tokio::test]
async fn a_message_never_answers_an_open_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let r = runner(dir.path());
    let a = r.start(&spec(&repo)).await.unwrap();
    let file = |ext: &str| dir.path().join(format!("termic/{}.{ext}", a.id));
    std::fs::write(file("state"), "needs_input").unwrap();
    assert!(!r.send(&a.id, "news", true).await.unwrap(), "it isn't sent");
    assert!(!file("inbox").exists());
    std::fs::write(file("state"), "done").unwrap();
    assert!(r.send(&a.id, "news", true).await.unwrap());
    assert!(std::fs::read_to_string(file("inbox")).unwrap().contains("news"));
}

#[tokio::test]
async fn a_message_counts_as_sent_only_once_it_was_typed() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let r = runner(dir.path());
    let a = r.start(&spec(&repo)).await.unwrap();
    let termic = dir.path().join("termic");
    std::fs::write(termic.join("queues"), "").unwrap();
    std::fs::write(termic.join("reloads"), "").unwrap();
    let lost = format!("{:#}", r.send(&a.id, "news", true).await.unwrap_err());
    assert!(lost.contains("lost"), "{lost}");
    std::fs::remove_file(termic.join("reloads")).unwrap();
    let early = tokio::time::timeout(Duration::from_millis(500), r.send(&a.id, "news", true)).await;
    assert!(early.is_err(), "it waits while the agent works");
}

#[tokio::test]
async fn a_panel_takes_lists_and_gives_presses_until_it_is_let_go() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let r = std::sync::Arc::new(runner(dir.path()));
    let a = r.start(&spec(&repo)).await.unwrap();
    let titled = |title: &str| Panel { title: title.into(), ..Panel::default() };
    let (lists, shown) = tokio::sync::watch::channel(titled("one"));
    let (pressed, mut presses) = tokio::sync::mpsc::channel(4);
    let session = {
        let (r, id) = (r.clone(), a.id.clone());
        tokio::spawn(async move { r.panel(&id, shown, pressed).await })
    };
    let termic = dir.path().join("termic");
    let shows = async |title: &str| {
        eventually(title, async || {
            std::fs::read_to_string(termic.join(format!("{}.panel", a.id))).ok()?.contains(title).then_some(())
        })
        .await
    };
    shows("one").await;
    lists.send(titled("two")).unwrap();
    shows("two").await;
    std::fs::write(termic.join(format!("{}.press", a.id)), r#"{"item":"q1","version":"n","button":"approve"}"#)
        .unwrap();
    let press = presses.recv().await.unwrap();
    assert_eq!(press, Press { item: "q1".into(), version: "n".into(), button: "approve".into() });
    lists.send(titled("last")).unwrap();
    drop(lists);
    assert_eq!(session.await.unwrap().unwrap(), PanelEnd::LetGo);
    let left = std::fs::read_to_string(termic.join(format!("{}.panel", a.id))).unwrap();
    assert!(left.contains("last"), "Termic heard the last one: {left}");
}

#[tokio::test]
async fn a_panel_says_why_it_ended() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let r = runner(dir.path());
    let a = r.start(&spec(&repo)).await.unwrap();
    let open = async |id: &str| {
        let (_lists, shown) = tokio::sync::watch::channel(Panel::default());
        r.panel(id, shown, tokio::sync::mpsc::channel(1).0).await
    };
    let gone = open("nobody").await.unwrap_err().to_string();
    assert!(gone.contains("nobody"), "{gone}");
    std::fs::write(dir.path().join("termic/no-panel"), "").unwrap();
    assert_eq!(open(&a.id).await.unwrap(), PanelEnd::Unsupported);
}

#[tokio::test]
async fn the_token_of_a_lead_is_out_of_git_and_out_of_reach_for_coders() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let r = runner(dir.path());
    let mcp = McpAccess { url: "http://127.0.0.1:1/lead".into(), token: "t0ken".into() };
    let lead = StartSpec { name: "lead".into(), place: Place::MainCheckout, mcp: Some(mcp), ..spec(&repo) };
    let a = r.start(&lead).await.unwrap();
    let file = repo.join(".coord/lead.json");
    assert!(std::fs::read_to_string(&file).unwrap().contains("t0ken"), "coders can read .git, and not this");
    assert_eq!(git(&repo, &["status", "--porcelain", "--untracked-files=all"]), "");
    r.stop(&a).await.unwrap();
    assert!(!file.exists());
}

#[tokio::test]
async fn only_a_newer_termic_sees_what_an_agent_asks_at_its_start() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("termic")).unwrap();
    // One with panels, from before it looked at the screen.
    std::fs::write(dir.path().join("termic/types-into-menus"), "").unwrap();
    assert!(!runner(dir.path()).sees_questions().await);
    std::fs::remove_file(dir.path().join("termic/types-into-menus")).unwrap();
    assert!(runner(dir.path()).sees_questions().await);
    std::fs::write(dir.path().join("termic/no-panel"), "").unwrap();
    assert!(!runner(dir.path()).sees_questions().await);
}

#[tokio::test]
async fn termic_says_which_agents_are_there() {
    let dir = tempfile::tempdir().unwrap();
    let r = runner(dir.path());
    assert_eq!(r.available().await.unwrap(), Provider::ALL);
    std::fs::write(dir.path().join("termic/missing-agents"), "codex").unwrap();
    assert_eq!(r.available().await.unwrap(), [Provider::Claude, Provider::Antigravity]);
}

#[tokio::test]
async fn a_token_is_not_written_through_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let r = runner(dir.path());
    let mcp = || Some(McpAccess { url: "http://127.0.0.1:1/x".into(), token: "t0ken".into() });
    let shared = dir.path().join("shared");
    std::fs::create_dir(&shared).unwrap();

    let lead = StartSpec { name: "lead".into(), place: Place::MainCheckout, mcp: mcp(), ..spec(&repo) };
    std::os::unix::fs::symlink(&shared, repo.join(".coord")).unwrap();
    assert!(r.start(&lead).await.unwrap_err().to_string().contains("link"));
    std::fs::remove_file(repo.join(".coord")).unwrap();

    std::os::unix::fs::symlink(&shared, repo.join(".git/coord")).unwrap();
    assert!(r.start(&StartSpec { mcp: mcp(), ..spec(&repo) }).await.is_err());
    assert_eq!(std::fs::read_dir(&shared).unwrap().count(), 0);

    // A link in the folder is replaced, and what it leads to stays as it is.
    let mine = dir.path().join("mine");
    std::fs::write(&mine, "mine").unwrap();
    std::fs::create_dir(repo.join(".coord")).unwrap();
    std::os::unix::fs::symlink(&mine, repo.join(".coord/.gitignore")).unwrap();
    r.start(&lead).await.unwrap();
    assert_eq!(std::fs::read_to_string(&mine).unwrap(), "mine");
}

#[tokio::test]
async fn an_archived_agent_comes_back_with_its_branch_and_a_new_token() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let r = runner(dir.path());
    let with_token = |token: &str| StartSpec {
        mcp: Some(McpAccess { url: "http://127.0.0.1:1/agent".into(), token: token.into() }),
        ..spec(&repo)
    };
    let a = r.start(&with_token("first")).await.unwrap();
    commit(&a.path, "a.rs", "1");
    r.stop(&a).await.unwrap();
    r.remove(&a).await.unwrap();
    assert_eq!(r.restore(&a, &with_token("second")).await.unwrap().unwrap(), a);
    assert!(a.path.join("a.rs").exists());
    assert!(!a.path.join("setup-ran").exists(), "it would run outside the sandbox, on what the agent wrote");
    assert!(!r.find(&a.id).await.unwrap().unwrap().open, "a message opens it");
    assert!(std::fs::read_to_string(repo.join(".git/coord/f1-api.json")).unwrap().contains("second"));
    r.restore(&a, &with_token("third")).await.unwrap().expect("one that is there stays");

    r.remove(&a).await.unwrap();
    std::fs::write(dir.path().join("termic/no-restore"), "").unwrap();
    assert!(r.restore(&a, &with_token("x")).await.unwrap().is_none(), "an older Termic can't");
}

#[tokio::test]
async fn termic_says_how_it_starts_agents_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let r = runner(dir.path());
    r.start(&spec(&repo)).await.unwrap();
    let file = dir.path().join("termic/defaults");
    for (said, sandbox, yolo) in [
        (r#"{"sandbox": "off", "yolo": true}"#, Sandbox::Off, true),
        (r#"{"sandbox": "monitor", "yolo": false}"#, Sandbox::Watched, false),
        (r#"{"sandbox": "enforce-fs", "yolo": false}"#, Sandbox::Files, false),
        (r#"{"sandbox": "docker", "yolo": false}"#, Sandbox::Full, false),
    ] {
        std::fs::write(&file, said).unwrap();
        assert_eq!(r.defaults(&repo).await.unwrap(), Defaults { sandbox, yolo }, "{said}");
    }
    std::fs::write(&file, "none").unwrap();
    assert_eq!(r.defaults(&repo).await.unwrap().sandbox, Sandbox::Full, "an older Termic doesn't say");
}
