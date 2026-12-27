use std::path::{Path, PathBuf};

use coordinator_mcp::model::Provider;
use coordinator_mcp::runner::{McpAccess, Place, StartSpec, termic::new_args};

fn spec(provider: Provider, place: Place) -> StartSpec {
    StartSpec {
        name: "f1-api-ab12cd".into(),
        repo: "/repo".into(),
        provider,
        beside: None,
        prompt: "secret prompt".into(),
        place,
        mcp: None,
        sandboxed: false,
        yolo: false,
    }
}

#[test]
fn a_coder_gets_its_own_worktree() {
    let mut s = spec(Provider::Claude, Place::NewWorktree { base: "main".into() });
    s.yolo = true;
    let a = new_args(&s, Path::new("/data/o'brien"));
    assert_eq!(a[..2], ["new", "f1-api-ab12cd"]);
    for flag in ["--worktree", "--yolo", "--json", "--no-group"] {
        assert!(a.iter().any(|x| x == flag), "missing {flag}: {a:?}");
    }
    assert!(a.windows(2).any(|w| w == ["--base", "main"]));
    assert!(a.windows(2).any(|w| w == ["--sandbox", "off"]), "whatever the project's default is");
}

#[test]
fn a_reviewer_gets_the_prepared_worktree_and_the_sandbox() {
    let mut s = spec(Provider::Antigravity, Place::Existing { path: PathBuf::from("/wt") });
    s.sandboxed = true;
    let a = new_args(&s, Path::new("/data/o'brien"));
    assert!(a.windows(2).any(|w| w == ["--from", "/wt"]));
    assert!(a.windows(2).any(|w| w == ["--sandbox", "enforce"]));
    assert!(a.windows(2).any(|w| w == ["--agent", "agy"]));
    assert!(!a.iter().any(|x| x == "--yolo" || x == "--worktree"));
    s.beside = Some("t1".into());
    assert!(!new_args(&s, Path::new("/data")).iter().any(|x| x == "--no-group"), "listed with the one it belongs to");
}

#[test]
fn prompts_and_tokens_stay_out_of_the_process_list() {
    for provider in [Provider::Claude, Provider::Codex] {
        let mut s = spec(provider, Place::NewWorktree { base: "main".into() });
        s.mcp = Some(McpAccess { url: "http://127.0.0.1:4110/agent".into(), token: "t0ken".into() });
        let a = new_args(&s, Path::new("/data/o'brien")).join(" ");
        assert!(!a.contains("t0ken"), "{a}");
        assert!(!a.contains("secret prompt"), "{a}");
        assert!(a.contains("-p -"), "{a}");
        assert!(a.contains("/data/o"), "{a}");
    }
}

#[test]
fn each_provider_is_called_what_termic_calls_it() {
    for (provider, agent) in [(Provider::Claude, "claude"), (Provider::Codex, "codex"), (Provider::Antigravity, "agy")]
    {
        let a = new_args(&spec(provider, Place::MainCheckout), Path::new("/data"));
        assert!(a.windows(2).any(|w| w == ["--agent", agent]), "{a:?}");
    }
}
