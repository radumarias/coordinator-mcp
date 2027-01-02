use std::path::Path;

use coordinator_mcp::keys::Keys;

use crate::support::{git, repo, script};

/// Key programs that note how they are called. `ssh` is what `ssh-add -l` answers with.
fn keys(dir: &Path, ssh: i32) -> Keys {
    let (home, calls) = (dir.join("gnupg"), dir.join("calls"));
    std::fs::create_dir_all(&home).unwrap();
    let note = |name: &str| format!("echo \"{name} $*\" >> '{}'", calls.display());
    let gpgconf = format!("{}\n[ \"$2\" != homedir ] || echo '{}'", note("gpgconf"), home.display());
    let ssh_add = format!("{}\n[ \"$1\" != -l ] || exit {ssh}", note("ssh-add"));
    Keys {
        gpgconf: script(dir.join("gpgconf"), &gpgconf).into(),
        ssh_add: script(dir.join("ssh-add"), &ssh_add).into(),
    }
}

fn calls(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("calls")).unwrap_or_default()
}

#[tokio::test]
async fn signing_needs_the_key_agents_outside_and_few_files_inside() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    git(&repo, &["config", "commit.gpgsign", "true"]);
    git(&repo, &["config", "gpg.format", "openpgp"]);
    let keys = keys(dir.path(), 0);
    let home = dir.path().join("gnupg").canonicalize().unwrap();
    for file in ["common.conf", "pubring.kbx", "trustdb.gpg", "gpg-agent.conf"] {
        std::fs::write(home.join(file), "").unwrap();
    }
    assert_eq!(keys.open(&repo).await, [home.join("pubring.kbx"), home.join("trustdb.gpg")]);
    assert!(calls(dir.path()).contains("--launch gpg-agent") && !calls(dir.path()).contains("keyboxd"));

    std::fs::write(home.join("common.conf"), "# new installs have this\nuse-keyboxd\n").unwrap();
    assert_eq!(keys.open(&repo).await, [home.join("common.conf")]);
    assert!(calls(dir.path()).contains("--launch keyboxd"));
}

#[tokio::test]
async fn who_signs_nothing_gets_nothing_opened() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let keys = keys(dir.path(), 0);
    assert!(keys.open(&repo).await.is_empty());
    git(&repo, &["config", "commit.gpgsign", "true"]);
    git(&repo, &["config", "gpg.format", "ssh"]);
    assert!(keys.open(&repo).await.is_empty(), "only GPG signs through an agent here");
    assert!(!calls(dir.path()).contains("gpgconf"));
    let gone = Keys { gpgconf: "/nowhere/gpgconf".into(), ssh_add: "/nowhere/ssh-add".into() };
    git(&repo, &["config", "gpg.format", "openpgp"]);
    assert!(gone.open(&repo).await.is_empty(), "the agent asks the lead about it");
}

#[tokio::test]
async fn an_empty_ssh_agent_gets_the_keys_from_the_keychain() {
    for (answer, loads) in [(0, false), (1, true), (2, false)] {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(dir.path());
        keys(dir.path(), answer).open(&repo).await;
        assert_eq!(calls(dir.path()).contains("--apple-load-keychain"), loads, "after {answer}");
    }
}
