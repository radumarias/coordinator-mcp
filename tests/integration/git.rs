use std::path::Path;

use coordinator_mcp::git::{self, MergeError, Trusted};

use crate::support::{commit, git, repo};

async fn trusted(repo: &Path) -> Trusted {
    Trusted::now(repo).await.unwrap()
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
    let merged =
        git::merge(&repo, "main", &c, "Merge work", &dir.path().join("tmp"), &trusted(&repo).await).await.unwrap();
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
    git::merge(&repo, "main", &c, "Merge work", &tmp, &trusted(&repo).await).await.unwrap();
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
    assert!(matches!(git::merge(&repo, "main", &c, "m", &tmp, &trusted(&repo).await).await, Err(MergeError::Dirty(_))));
    assert_eq!(std::fs::read_to_string(repo.join("README.md")).unwrap(), "mine\n");
    let mine = commit(&repo, "README.md", "mine\n");
    assert!(matches!(
        git::merge(&repo, "main", &c, "m", &tmp, &trusted(&repo).await).await,
        Err(MergeError::Conflict(_))
    ));
    assert_ne!(mine, before);
    assert_eq!(git(&repo, &["rev-parse", "main"]), mine);
    assert!(git::is_clean(&repo, &trusted(&repo).await).await.unwrap(), "the failed merge was undone");
}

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
    git::is_clean(&repo, &trusted(&repo).await).await.unwrap();
    git::merge(&repo, "main", &c, "m", &dir.path().join("tmp"), &trusted(&repo).await).await.unwrap();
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
    git::is_clean(&repo, &before).await.expect("everyday settings may change");
    let flag = dir.path().join("ran");
    git(&repo, &["config", "filter.x.smudge", &format!("touch '{}'; cat", flag.display())]);
    std::fs::write(repo.join(".git/info/attributes"), "* filter=x\n").unwrap();
    let wt = dir.path().join("wt");
    let e = format!("{:#}", git::add_review_worktree(&repo, &wt, &c, &before).await.unwrap_err());
    assert!(e.contains("coord lead"), "it says what to do: {e}");
    assert!(git::is_clean(&repo, &before).await.is_err());
    assert!(git::merge(&repo, "main", &c, "m", &wt, &before).await.is_err());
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
    let tmp = dir.path().join("tmp");
    let trusted = trusted(&repo).await;
    let e = git::merge(&repo, "main", &c, "m", &tmp, &trusted).await.unwrap_err();
    assert!(matches!(&e, MergeError::Other(e) if e.to_string().contains(&good)), "{e:?}");

    std::fs::remove_file(object(&good)).unwrap();
    std::fs::write(object(&good), real).unwrap();
    git(&repo, &["replace", &good, &evil]);
    git::merge(&repo, "main", &c, "m", &tmp, &trusted).await.unwrap();
    assert!(repo.join("src/b.rs").exists() && !repo.join("src/evil.rs").exists(), "a replacement is ignored");
}

#[tokio::test]
async fn a_merge_that_was_cut_off_is_cleaned_up() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    git(&repo, &["switch", "-q", "-c", "work"]);
    let c = commit(&repo, "a.txt", "1");
    let tmp = dir.path().join("tmp");
    git(&repo, &["worktree", "add", "-q", tmp.to_str().unwrap(), "main"]);
    std::fs::write(tmp.join("half.txt"), "x").unwrap();
    git::merge(&repo, "main", &c, "m", &tmp, &trusted(&repo).await).await.unwrap();
    assert!(!tmp.exists());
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
