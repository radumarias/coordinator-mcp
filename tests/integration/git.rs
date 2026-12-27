use coordinator_mcp::git::{self, MergeError};

use crate::support::{commit, git, repo};

#[tokio::test]
async fn head_and_uncommitted_work_are_seen() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let c = commit(&repo, "a.txt", "1");
    assert_eq!(git::head(&repo).await.unwrap(), c);
    assert!(git::is_clean(&repo).await.unwrap());
    std::fs::write(repo.join("new.txt"), "x").unwrap();
    assert!(!git::is_clean(&repo).await.unwrap(), "an untracked file counts");
}

#[tokio::test]
async fn a_review_worktree_sits_at_the_exact_commit() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let old = git::head(&repo).await.unwrap();
    commit(&repo, "a.txt", "1");
    let wt = dir.path().join("wt");
    git::add_review_worktree(&repo, &wt, &old).await.unwrap();
    assert_eq!(git::head(&wt).await.unwrap(), old);
    assert!(!wt.join("a.txt").exists());
    git::add_review_worktree(&repo, &wt, &old).await.expect("a second time, after a restart");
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
    let merged = git::merge(&repo, "main", &c, "Merge work", &dir.path().join("tmp")).await.unwrap();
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
    let tmp = dir.path().join("tmp");
    git::merge(&repo, "main", &c, "Merge work", &tmp).await.unwrap();
    assert!(git(&repo, &["ls-tree", "--name-only", "main"]).contains("a.txt"));
    assert!(!tmp.exists());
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
    let tmp = dir.path().join("tmp");
    assert!(matches!(git::merge(&repo, "main", &c, "m", &tmp).await, Err(MergeError::Dirty(_))));
    assert_eq!(std::fs::read_to_string(repo.join("README.md")).unwrap(), "mine\n");
    let mine = commit(&repo, "README.md", "mine\n");
    assert!(matches!(git::merge(&repo, "main", &c, "m", &tmp).await, Err(MergeError::Conflict(_))));
    assert_ne!(mine, before);
    assert_eq!(git(&repo, &["rev-parse", "main"]), mine);
    assert!(git::is_clean(&repo).await.unwrap(), "the failed merge was undone");
}

#[cfg(unix)]
#[tokio::test]
async fn hooks_and_monitors_planted_in_the_repository_do_not_run() {
    use std::os::unix::fs::PermissionsExt;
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
    git::is_clean(&repo).await.unwrap();
    git::merge(&repo, "main", &c, "m", &dir.path().join("tmp")).await.unwrap();
    assert!(!flag.exists(), "a planted script ran");
}
