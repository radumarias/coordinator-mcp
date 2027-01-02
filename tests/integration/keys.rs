use std::path::{Path, PathBuf};
use std::process::Command;

use coordinator_mcp::keys::Keys;

use crate::support::{git, repo, script};

/// The real gpg, which uses `home` for what the person has, and an `ssh-add` that notes how it is
/// called. `ssh` is what `ssh-add -l` answers with.
fn keys(dir: &Path, ssh: i32) -> Keys {
    let home = dir.join("gnupg");
    let with_home = |program: &str| -> PathBuf {
        script(dir.join(program), &format!("GNUPGHOME='{}' exec {program} \"$@\"", home.display())).into()
    };
    let calls = dir.join("calls");
    let ssh_add = format!("echo \"$*\" >> '{}'\n[ \"$1\" != -l ] || exit {ssh}", calls.display());
    Keys { gpg: with_home("gpg"), gpgconf: with_home("gpgconf"), ssh_add: script(dir.join("ssh-add"), &ssh_add).into() }
}

fn calls(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("calls")).unwrap_or_default()
}

/// Runs a program with this GnuPG home, and returns whether it worked.
fn run(home: &Path, dir: &Path, program: &str, args: &[&str]) -> bool {
    let mut c = Command::new(program);
    c.current_dir(dir).args(args).env("GNUPGHOME", home).output().unwrap().status.success()
}

fn uid(own: &Path) -> u32 {
    std::os::unix::fs::MetadataExt::uid(&own.metadata().unwrap())
}

fn fingerprint(home: &Path) -> String {
    let list = Command::new("gpg").args(["--list-keys", "--with-colons"]).env("GNUPGHOME", home).output().unwrap();
    let list = String::from_utf8(list.stdout).unwrap();
    list.lines().find_map(|l| l.strip_prefix("fpr:")).unwrap().trim_matches(':').into()
}

#[tokio::test]
async fn an_agent_signs_as_the_person_from_a_folder_that_holds_no_secret() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let theirs = dir.path().join("gnupg");
    std::fs::create_dir(&theirs).unwrap();
    std::fs::set_permissions(&theirs, std::fs::Permissions::from_mode(0o700)).unwrap();
    let alice = "Alice <alice@example.com>";
    let generate = ["--batch", "--passphrase", "", "--quick-gen-key", alice, "ed25519", "sign", "never"];
    assert!(run(&theirs, dir.path(), "gpg", &generate));
    for (key, value) in [("commit.gpgsign", "true"), ("gpg.format", "openpgp"), ("user.signingkey", alice)] {
        git(&repo, &["config", key, value]);
    }
    git(&repo, &["config", "gpg.program", "gpg"]);

    let keys = keys(dir.path(), 0);
    let home = dir.path().join("for an agent");
    assert!(keys.make_home(&repo, &home).await.unwrap());
    // Where Linux has a /run/user for this account, GnuPG looks for the socket there and not in the
    // folder. Only agents in Termic's sandbox get one, and that is on a Mac.
    if cfg!(target_os = "linux") && Path::new(&format!("/run/user/{}", uid(&home))).exists() {
        run(&theirs, dir.path(), "gpgconf", &["--kill", "gpg-agent"]);
        return;
    }
    let sign = ["commit", "-q", "--allow-empty", "-m", "x"];
    assert!(run(&home, &repo, "git", &sign), "the person's own agent signs");
    assert!(run(&theirs, &repo, "git", &["verify-commit", "HEAD"]));
    assert!(!home.join("private-keys-v1.d").exists());
    // This key has no passphrase, so nothing else would stop these.
    for deed in ["--export-secret-keys", "--delete-secret-keys"] {
        let fingerprint = fingerprint(&theirs);
        assert!(!run(&home, dir.path(), "gpg", &["--batch", "--yes", deed, &fingerprint]), "{deed}");
    }
    assert!(run(&theirs, dir.path(), "gpg", &["--list-secret-keys", alice]), "it is still there");

    assert!(run(&theirs, dir.path(), "gpgconf", &["--kill", "gpg-agent"]));
    assert!(!run(&home, &repo, "git", &sign), "it starts no agent of its own");
    keys.wake(&repo).await;
    assert!(run(&home, &repo, "git", &sign));
    run(&theirs, dir.path(), "gpgconf", &["--kill", "gpg-agent"]);
}

#[tokio::test]
async fn who_signs_nothing_gets_no_folder() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let home = dir.path().join("home");
    let keys = keys(dir.path(), 0);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    assert!(!keys.make_home(&repo, &home).await.unwrap());
    git(&repo, &["config", "commit.gpgsign", "true"]);
    git(&repo, &["config", "gpg.format", "ssh"]);
    assert!(!keys.make_home(&repo, &home).await.unwrap(), "only GPG signs through an agent here");
    assert!(!home.exists());
    git(&repo, &["config", "gpg.format", "openpgp"]);
    let gone = Keys { gpg: "/nowhere/gpg".into(), gpgconf: "/nowhere/gpgconf".into(), ssh_add: "/nowhere/x".into() };
    assert!(gone.make_home(&repo, &home).await.is_err());
}

#[tokio::test]
async fn an_empty_ssh_agent_gets_the_keys_from_the_keychain() {
    for (answer, loads) in [(0, false), (1, true), (2, false)] {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(dir.path());
        keys(dir.path(), answer).wake(&repo).await;
        assert_eq!(calls(dir.path()).contains("--apple-load-keychain"), loads, "after {answer}");
    }
}
