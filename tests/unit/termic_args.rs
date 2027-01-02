use std::path::{Path, PathBuf};

use coordinator_mcp::model::Provider;
use coordinator_mcp::runner::{
    Defaults, McpAccess, Place, Sandbox, StartSpec, termic::available_agents, termic::new_args,
};
use serde_json::json;

fn spec(provider: Provider, place: Place) -> StartSpec {
    StartSpec {
        name: "f1-api-ab12cd".into(),
        repo: "/repo".into(),
        provider,
        beside: None,
        prompt: "secret prompt".into(),
        place,
        mcp: None,
        sandbox: Sandbox::Files,
        yolo: false,
        edits: true,
    }
}

#[test]
fn a_coder_gets_its_own_worktree() {
    let mut s = spec(Provider::Claude, Place::NewWorktree { base: "main".into() });
    s.yolo = true;
    let a = new_args(&s, Path::new("/token"), None, None);
    assert_eq!(a[..2], ["new", "f1-api-ab12cd"]);
    for flag in ["--worktree", "--yolo", "--json", "--no-group"] {
        assert!(a.iter().any(|x| x == flag), "missing {flag}: {a:?}");
    }
    assert!(a.windows(2).any(|w| w == ["--base", "main"]));
    assert!(a.windows(2).any(|w| w == ["--sandbox", "enforce-fs"]), "whatever the project's default is");
}

#[test]
fn a_reviewer_gets_the_prepared_worktree_and_the_sandbox() {
    let mut s = spec(Provider::Antigravity, Place::Existing { path: PathBuf::from("/wt") });
    s.sandbox = Sandbox::Full;
    let a = new_args(&s, Path::new("/token"), None, None);
    assert!(a.windows(2).any(|w| w == ["--from", "/wt"]));
    assert!(a.windows(2).any(|w| w == ["--sandbox", "enforce"]));
    assert!(a.windows(2).any(|w| w == ["--agent", "agy"]));
    assert!(!a.iter().any(|x| x == "--yolo" || x == "--worktree"));
    s.beside = Some("t1".into());
    assert!(
        !new_args(&s, Path::new("/token"), None, None).iter().any(|x| x == "--no-group"),
        "listed with the one it belongs to"
    );
}

#[test]
fn prompts_and_tokens_stay_out_of_the_process_list() {
    for provider in [Provider::Claude, Provider::Codex] {
        let mut s = spec(provider, Place::NewWorktree { base: "main".into() });
        s.mcp = Some(McpAccess { url: "http://127.0.0.1:4110/agent".into(), token: "t0ken".into() });
        let a = new_args(&s, Path::new("/data/o'brien.json"), None, None).join(" ");
        assert!(!a.contains("t0ken"), "{a}");
        assert!(!a.contains("secret prompt"), "{a}");
        assert!(a.contains("-p -"), "{a}");
        assert!(a.contains("/data/o"), "{a}");
    }
}

fn settings(args: &[String]) -> serde_json::Value {
    let set = args.iter().find_map(|a| a.strip_prefix("--arg=--settings=")).unwrap();
    serde_json::from_str(set).unwrap()
}

#[test]
fn an_agent_that_only_leads_has_no_tools_to_edit_files() {
    let s = StartSpec { edits: false, ..spec(Provider::Claude, Place::MainCheckout) };
    let set = settings(&new_args(&s, Path::new("/token"), None, None));
    assert_eq!(set["permissions"], json!({"deny": ["Edit", "Write", "NotebookEdit"]}));
    // And `coord hook` sees each request and each command.
    let hook = |event: &str| set["hooks"][event][0]["hooks"][0]["command"].as_str().unwrap().to_string();
    assert!(hook("UserPromptSubmit").ends_with("' hook"), "{}", hook("UserPromptSubmit"));
    assert_eq!(hook("PreToolUse"), hook("UserPromptSubmit"));
    assert_eq!(set["hooks"]["PreToolUse"][0]["matcher"], "Bash");
}

#[test]
fn nobody_is_asked_before_an_agent_calls_the_coordinator() {
    let args = |provider| {
        let mcp = Some(McpAccess { url: "http://127.0.0.1:4110/agent".into(), token: "t0ken".into() });
        let s = StartSpec { mcp, sandbox: Sandbox::Off, ..spec(provider, Place::MainCheckout) };
        new_args(&s, Path::new("/token"), Some(Path::new("/tools")), None)
    };
    let wanted = json!({"env": {"DEVELOPER_DIR": "/tools"}, "permissions": {"allow": ["mcp__coordinator__*"]}});
    assert_eq!(settings(&args(Provider::Claude)), wanted);
    let set = r#"--arg=mcp_servers.coordinator.default_tools_approval_mode="approve""#;
    assert!(args(Provider::Codex).windows(2).any(|w| w == ["--arg=-c", set]));
}

#[test]
fn each_provider_is_called_what_termic_calls_it() {
    for (provider, agent) in [(Provider::Claude, "claude"), (Provider::Codex, "codex"), (Provider::Antigravity, "agy")]
    {
        let a = new_args(&spec(provider, Place::MainCheckout), Path::new("/token"), None, None);
        assert!(a.windows(2).any(|w| w == ["--agent", agent]), "{a:?}");
    }
}

#[test]
fn the_sandbox_gets_developer_tools_it_can_read() {
    let tools = Path::new("/Library/Developer/CommandLineTools");
    let args = |provider| new_args(&spec(provider, Place::MainCheckout), Path::new("/token"), Some(tools), None);
    let claude = args(Provider::Claude);
    assert!(
        claude
            .iter()
            .any(|a| a == r#"--arg=--settings={"env":{"DEVELOPER_DIR":"/Library/Developer/CommandLineTools"}}"#),
        "{claude:?}"
    );
    let codex = args(Provider::Codex);
    let set = r#"--arg=shell_environment_policy.set.DEVELOPER_DIR="/Library/Developer/CommandLineTools""#;
    assert!(codex.windows(2).any(|w| w == ["--arg=-c", set]), "{codex:?}");
}

#[test]
fn an_agent_is_available_when_it_is_enabled_and_installed() {
    let agents = json!({"agents": [
        {"id": "claude", "enabled": true, "installed": true, "usable": true},
        {"id": "codex", "enabled": false, "installed": true, "usable": false},
        {"id": "agy", "enabled": true, "installed": false, "usable": false},
        {"id": "gemini", "enabled": true, "installed": true, "usable": true},
    ]});
    assert_eq!(available_agents(&agents, |_| false), [Provider::Claude]);
    // Termic looks when it starts, and misses what was installed since.
    assert_eq!(available_agents(&agents, |program| program == "agy"), [Provider::Claude, Provider::Antigravity]);
    // Turned off in Termic is off, installed or not.
    assert!(!available_agents(&agents, |_| true).contains(&Provider::Codex));
}

#[test]
fn an_agent_in_the_sandbox_signs_from_a_folder_of_its_own() {
    let args = |provider| {
        let tools = Path::new("/tools");
        new_args(&spec(provider, Place::MainCheckout), Path::new("/token"), Some(tools), Some(Path::new("/r/a.gpg")))
    };
    let claude = args(Provider::Claude);
    let set = r#"--arg=--settings={"env":{"DEVELOPER_DIR":"/tools","GNUPGHOME":"/r/a.gpg"}}"#;
    assert!(claude.iter().any(|a| a == set), "{claude:?}");
    let set = r#"--arg=shell_environment_policy.set.GNUPGHOME="/r/a.gpg""#;
    assert!(args(Provider::Codex).windows(2).any(|w| w == ["--arg=-c", set]));
}

#[test]
fn without_a_sandbox_an_agent_asks_as_its_own_settings_say() {
    let free = |provider, yolo| {
        let s = StartSpec { sandbox: Sandbox::Off, yolo, ..spec(provider, Place::MainCheckout) };
        new_args(&s, Path::new("/token"), None, None)
    };
    let claude = free(Provider::Claude, false);
    assert!(claude.windows(2).any(|w| w == ["--sandbox", "off"]));
    assert!(!claude.iter().any(|a| a == "--yolo" || a.contains("permission")), "its Auto mode is the default");
    // Codex asks the person, unless it is told to have its own reviewer decide.
    let auto = r#"--arg=approvals_reviewer="auto_review""#;
    assert!(free(Provider::Codex, false).windows(2).any(|w| w == ["--arg=-c", auto]));
    let yolo = free(Provider::Codex, true);
    assert!(yolo.iter().any(|a| a == "--yolo") && !yolo.iter().any(|a| a == auto));
    let caged = new_args(&spec(Provider::Codex, Place::MainCheckout), Path::new("/token"), None, None);
    assert!(!caged.iter().any(|a| a == auto), "Termic lets it work freely in there");
}

#[test]
fn agents_start_as_termic_is_set_and_reviewers_in_the_sandbox_where_there_is_one() {
    let set = |sandbox| Defaults { sandbox, yolo: false };
    for (said, lead_or_coder) in [
        (Sandbox::Off, Sandbox::Off),
        (Sandbox::Watched, Sandbox::Watched),
        (Sandbox::Files, Sandbox::Files),
        (Sandbox::Full, Sandbox::Files),
    ] {
        assert_eq!(set(said).for_worker().sandbox, lead_or_coder, "it reaches the coordinator over the network");
        assert_eq!(set(said).for_reviewer(true).sandbox, Sandbox::Full);
        assert_eq!(set(said).for_reviewer(false).sandbox, said);
    }
    let yolo = Defaults { sandbox: Sandbox::Off, yolo: true };
    assert!(yolo.for_worker().yolo && !yolo.for_reviewer(true).yolo);
}
