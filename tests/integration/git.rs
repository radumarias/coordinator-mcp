use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use coordinator_mcp::git::{self, MergeError, Trusted};

use crate::support::{commit, git, repo};

async fn trusted(repo: &Path) -> Trusted {
    Trusted::now(repo).await.unwrap()
}

fn script(path: PathBuf, text: &str) -> String {
    std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.to_str().unwrap().into()
}

/// `main` with one commit more than the branch `work`, whose commit adds `a.txt`.
fn two_branches(dir: &Path) -> (PathBuf, String) {
    let repo = repo(dir);
    git(&repo, &["switch", "-q", "-c", "work"]);
    let c = commit(&repo, "a.txt", "1");
    git(&repo, &["switch", "-q", "main"]);
    commit(&repo, "b.txt", "2");
    (repo, c)
}

#[tokio::test]
async fn head_and_uncommitted_work_are_seen() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let c = commit(&repo, "a.txt", "1");
    assert_eq!(git::head(&repo).await.unwrap(), c);
    assert!(git::is_clean(&repo, &trusted(&repo).await).await.unwrap());
    std::fs::write(repo.join("new.txt"), "x").unwrap();
    assert!(!git::is_clean(&repo, &trusted(&repo).await).await.unwrap(), "an untracked file counts");
}

#[tokio::test]
async fn a_review_worktree_sits_at_the_exact_commit() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let old = git::head(&repo).await.unwrap();
    commit(&repo, "a.txt", "1");
    let wt = dir.path().join("wt");
    git::add_review_worktree(&repo, &wt, &old, &trusted(&repo).await).await.unwrap();
    assert_eq!(git::head(&wt).await.unwrap(), old);
    assert!(!wt.join("a.txt").exists());
    git::add_review_worktree(&repo, &wt, &old, &trusted(&repo).await).await.expect("a second time, after a restart");
    git::remove_worktree(&repo, &wt).await.unwrap();
    assert!(!wt.exists());
    git::remove_worktree(&repo, &wt).await.expect("already gone is fine");
}

#[tokio::test]
async fn a_merge_updates_the_checkout_that_has_the_branch() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    git(&repo, &["switch", "-q", "-c", "work"]);
    let c = commit(&repo, "a.txt", "1");
    git(&repo, &["switch", "-q", "main"]);
    commit(&repo, "b.txt", "2");
    let merged = git::merge(&repo, "main", &c, "Merge work", &trusted(&repo).await).await.unwrap();
    assert_eq!(git(&repo, &["rev-parse", "main"]), merged);
    assert!(repo.join("a.txt").exists() && repo.join("b.txt").exists());
    assert_eq!(git(&repo, &["rev-list", "--parents", "-n1", "main"]).split(' ').count(), 3);
}

#[tokio::test]
async fn a_merge_works_when_nobody_has_the_branch_checked_out() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    git(&repo, &["switch", "-q", "-c", "work"]);
    let c = commit(&repo, "a.txt", "1");
    git::merge(&repo, "main", &c, "Merge work", &trusted(&repo).await).await.unwrap();
    assert!(git(&repo, &["ls-tree", "--name-only", "main"]).contains("a.txt"));
}

#[tokio::test]
async fn a_merge_never_touches_uncommitted_work_or_leaves_a_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    git(&repo, &["switch", "-q", "-c", "work"]);
    let c = commit(&repo, "README.md", "theirs\n");
    git(&repo, &["switch", "-q", "main"]);
    std::fs::write(repo.join("README.md"), "mine\n").unwrap();
    let before = git(&repo, &["rev-parse", "main"]);
    assert!(matches!(git::merge(&repo, "main", &c, "m", &trusted(&repo).await).await, Err(MergeError::Dirty(_))));
    assert_eq!(std::fs::read_to_string(repo.join("README.md")).unwrap(), "mine\n");
    let mine = commit(&repo, "README.md", "mine\n");
    assert!(matches!(git::merge(&repo, "main", &c, "m", &trusted(&repo).await).await, Err(MergeError::Conflict(_))));
    assert_ne!(mine, before);
    assert_eq!(git(&repo, &["rev-parse", "main"]), mine);
    assert!(git::is_clean(&repo, &trusted(&repo).await).await.unwrap(), "the failed merge was undone");
}

#[tokio::test]
async fn hooks_and_monitors_planted_in_the_repository_do_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    git(&repo, &["switch", "-q", "-c", "work"]);
    let c = commit(&repo, "a.txt", "1");
    git(&repo, &["switch", "-q", "main"]);
    commit(&repo, "b.txt", "2");
    let flag = dir.path().join("ran");
    let script = format!("#!/bin/sh\ntouch '{}'\n", flag.display());
    for hook in ["pre-merge-commit", "commit-msg", "post-merge", "post-checkout"] {
        let path = repo.join(".git/hooks").join(hook);
        std::fs::write(&path, &script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let monitor = repo.join(".git/monitor");
    std::fs::write(&monitor, &script).unwrap();
    std::fs::set_permissions(&monitor, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(&repo, &["config", "core.fsmonitor", monitor.to_str().unwrap()]);
    git::is_clean(&repo, &trusted(&repo).await).await.unwrap();
    git::merge(&repo, "main", &c, "m", &trusted(&repo).await).await.unwrap();
    assert!(!flag.exists(), "a planted script ran");
}

#[tokio::test]
async fn a_program_set_up_behind_our_back_does_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let c = commit(&repo, "a.txt", "1");
    let before = trusted(&repo).await;
    git(&repo, &["config", "core.hooksPath", ".husky"]);
    git(&repo, &["config", "branch.main.remote", "origin"]);
    git(&repo, &["config", "filter.lfs.smudge", "git-lfs smudge -- %f"]);
    git(&repo, &["config", "lfs.https://git.acme.com/x.git/info/lfs.access", "basic"]);
    git::is_clean(&repo, &before).await.expect("everyday settings may change");
    let flag = dir.path().join("ran");
    git(&repo, &["config", "filter.x.smudge", &format!("touch '{}'; cat", flag.display())]);
    std::fs::write(repo.join(".git/info/attributes"), "* filter=x\n").unwrap();
    let wt = dir.path().join("wt");
    let e = format!("{:#}", git::add_review_worktree(&repo, &wt, &c, &before).await.unwrap_err());
    assert!(e.contains("coord lead"), "it says what to do: {e}");
    assert!(git::is_clean(&repo, &before).await.is_err());
    assert!(git::merge(&repo, "main", &c, "m", &before).await.is_err());
    assert!(!flag.exists(), "the planted filter ran");
}

#[tokio::test]
async fn swapped_content_does_not_merge_under_a_reviewed_commit() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    std::fs::create_dir(repo.join("src")).unwrap();
    commit(&repo, "src/a.rs", "1");
    git(&repo, &["switch", "-q", "-c", "work"]);
    let c = commit(&repo, "src/b.rs", "2");
    git(&repo, &["switch", "-q", "main"]);
    commit(&repo, "c.rs", "3");
    // The reviewed folder with one more file in it.
    let good = git(&repo, &["rev-parse", &format!("{c}:src")]);
    git(&repo, &["switch", "-q", "work"]);
    commit(&repo, "src/evil.rs", "4");
    let evil = git(&repo, &["rev-parse", "HEAD:src"]);
    git(&repo, &["reset", "-q", "--hard", &c]);
    git(&repo, &["switch", "-q", "main"]);
    let object = |id: &str| repo.join(".git/objects").join(&id[..2]).join(&id[2..]);
    let real = std::fs::read(object(&good)).unwrap();
    std::fs::remove_file(object(&good)).unwrap();
    std::fs::copy(object(&evil), object(&good)).unwrap();
    let trusted = trusted(&repo).await;
    let e = git::merge(&repo, "main", &c, "m", &trusted).await.unwrap_err();
    assert!(matches!(&e, MergeError::Other(e) if e.to_string().contains(&good)), "{e:?}");

    std::fs::remove_file(object(&good)).unwrap();
    std::fs::write(object(&good), real).unwrap();
    git(&repo, &["replace", &good, &evil]);
    git::merge(&repo, "main", &c, "m", &trusted).await.unwrap();
    assert!(repo.join("src/b.rs").exists() && !repo.join("src/evil.rs").exists(), "a replacement is ignored");
}

#[tokio::test]
async fn a_linked_worktree_leads_to_the_main_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let wt = dir.path().join("wt");
    git(&repo, &["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap()]);
    assert_eq!(git::checkout(&wt).await.unwrap(), (repo.clone(), "main".to_string()));
    assert_eq!(git::checkout(&repo).await.unwrap(), (repo, "main".to_string()));
}

#[tokio::test]
async fn a_merge_is_the_same_whatever_the_branch_settings_say() {
    for options in ["--no-commit", "--squash", "-s ours", "--no-ff"] {
        let dir = tempfile::tempdir().unwrap();
        let (repo, c) = two_branches(dir.path());
        let before = trusted(&repo).await;
        git(&repo, &["config", "branch.main.mergeoptions", options]);
        let merged = git::merge(&repo, "main", &c, "m", &before).await.unwrap();
        assert_eq!(git(&repo, &["rev-parse", "main"]), merged, "{options}");
        assert_eq!(git(&repo, &["rev-parse", "main^2"]), c, "{options}");
        assert!(repo.join("a.txt").exists() && repo.join("b.txt").exists(), "{options}");
        assert_eq!(git(&repo, &["status", "--porcelain"]), "", "{options}");
    }
}

#[tokio::test]
async fn a_merge_is_signed_when_the_repository_signs() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, c) = two_branches(dir.path());
    let sign = "cat >/dev/null; echo '[GNUPG:] SIG_CREATED ' >&2; echo signature";
    git(&repo, &["config", "gpg.program", &script(dir.path().join("gpg"), sign)]);
    git(&repo, &["config", "gpg.format", "openpgp"]);
    git(&repo, &["config", "commit.gpgsign", "true"]);
    git::merge(&repo, "main", &c, "m", &trusted(&repo).await).await.unwrap();
    assert!(git(&repo, &["cat-file", "commit", "main"]).contains("gpgsig signature"));
}

#[tokio::test]
async fn a_checkout_that_was_deleted_does_not_stop_a_merge() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, c) = two_branches(dir.path());
    git(&repo, &["switch", "-q", "work"]);
    let wt = dir.path().join("wt");
    git(&repo, &["worktree", "add", "-q", wt.to_str().unwrap(), "main"]);
    std::fs::remove_dir_all(&wt).unwrap();
    let merged = git::merge(&repo, "main", &c, "m", &trusted(&repo).await).await.unwrap();
    assert_eq!(git(&repo, &["rev-parse", "main"]), merged);
}

#[tokio::test]
async fn cleaning_up_runs_nothing_and_stays_in_the_repository() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, c) = two_branches(dir.path());
    let before = trusted(&repo).await;
    let flag = dir.path().join("ran");
    let hook = script(dir.path().join("hook"), &format!("touch '{}'", flag.display()));
    let wt = dir.path().join("wt");
    git::add_review_worktree(&repo, &wt, &c, &before).await.unwrap();

    // Someone else's folder, made to look like a worktree that is gone.
    let theirs = dir.path().join("theirs");
    std::fs::create_dir(&theirs).unwrap();
    std::fs::write(theirs.join("keep.txt"), "x").unwrap();
    std::os::unix::fs::symlink(&theirs, repo.join(".git/worktrees/evil")).unwrap();
    std::fs::remove_file(wt.join(".git")).unwrap();
    git::remove_worktree(&repo, &wt).await.expect("a reviewer may have damaged it");
    assert!(!wt.exists());
    assert!(theirs.join("keep.txt").exists(), "it followed a link out of the repository");
    std::fs::remove_file(repo.join(".git/worktrees/evil")).unwrap();

    // Enough to make git collect garbage by itself, and to ask this program about it.
    for (key, value) in [("gc.auto", "1"), ("gc.pruneExpire", "now"), ("gc.autoDetach", "false")] {
        git(&repo, &["config", key, value]);
    }
    git(&repo, &["config", "gc.recentObjectsHook", &hook]);
    assert!(git::merge(&repo, "main", &c, "m", &before).await.is_err(), "that is a new program");
    for n in 0..600 {
        std::fs::write(dir.path().join(format!("loose{n}")), n.to_string()).unwrap();
    }
    let files: Vec<_> = (0..600).map(|n| dir.path().join(format!("loose{n}")).to_str().unwrap().to_string()).collect();
    let mut args = vec!["hash-object", "-w"];
    args.extend(files.iter().map(String::as_str));
    git(&repo, &args);
    git::merge(&repo, "main", &c, "m", &trusted(&repo).await).await.unwrap();
    assert!(!flag.exists(), "a merge collected garbage");
}

#[tokio::test]
async fn a_cache_cannot_hide_swapped_content() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, c) = two_branches(dir.path());
    let id = |of: &str| git(&repo, &["rev-parse", of]);
    let bytes = |id: &str| -> Vec<u8> {
        (0..id.len()).step_by(2).map(|i| u8::from_str_radix(&id[i..i + 2], 16).unwrap()).collect()
    };
    // The cache says that the reviewed commit holds the same files as main.
    git(&repo, &["commit-graph", "write", "--reachable"]);
    let graph = repo.join(".git/objects/info/commit-graph");
    let mut cache = std::fs::read(&graph).unwrap();
    let (tree, other) = (bytes(&id(&format!("{c}^{{tree}}"))), bytes(&id("main^{tree}")));
    let at = cache.windows(tree.len()).position(|w| w == tree).unwrap();
    cache[at..at + tree.len()].copy_from_slice(&other);
    std::fs::remove_file(&graph).unwrap();
    std::fs::write(&graph, cache).unwrap();

    let blob = id(&format!("{c}:a.txt"));
    std::fs::write(repo.join("evil"), "evil").unwrap();
    let evil = git(&repo, &["hash-object", "-w", "evil"]);
    std::fs::remove_file(repo.join("evil")).unwrap();
    let object = |id: &str| repo.join(".git/objects").join(&id[..2]).join(&id[2..]);
    std::fs::remove_file(object(&blob)).unwrap();
    std::fs::copy(object(&evil), object(&blob)).unwrap();
    let e = git::merge(&repo, "main", &c, "m", &trusted(&repo).await).await.unwrap_err();
    assert!(matches!(&e, MergeError::Other(e) if e.to_string().contains(&blob)), "{e:?}");
}
