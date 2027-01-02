use std::path::{Path, PathBuf};

use coordinator_mcp::git::{self, MergeError};

use crate::support::{commit, git, repo, script};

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
    assert!(git::is_clean(&repo).await.unwrap());
    std::fs::write(repo.join("new.txt"), "x").unwrap();
    assert!(!git::is_clean(&repo).await.unwrap(), "an untracked file counts");
}

#[tokio::test]
async fn a_merge_updates_the_checkout_that_has_the_branch() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    git(&repo, &["switch", "-q", "-c", "work"]);
    let c = commit(&repo, "a.txt", "1");
    git(&repo, &["switch", "-q", "main"]);
    commit(&repo, "b.txt", "2");
    let merged = git::merge(&repo, "main", &c, "Merge work").await.unwrap();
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
    git(&repo, &["config", "fetch.prune", "true"]);
    git::merge(&repo, "main", &c, "Merge work").await.unwrap();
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
    assert!(matches!(git::merge(&repo, "main", &c, "m").await, Err(MergeError::Dirty(_))));
    assert_eq!(std::fs::read_to_string(repo.join("README.md")).unwrap(), "mine\n");
    let mine = commit(&repo, "README.md", "mine\n");
    assert!(matches!(git::merge(&repo, "main", &c, "m").await, Err(MergeError::Conflict(_))));
    assert_ne!(mine, before);
    assert_eq!(git(&repo, &["rev-parse", "main"]), mine);
    assert!(git::is_clean(&repo).await.unwrap(), "the failed merge was undone");
}

#[tokio::test]
async fn a_merge_is_the_same_whatever_the_branch_settings_say() {
    for options in ["--no-commit", "--squash", "-s ours", "--no-ff"] {
        let dir = tempfile::tempdir().unwrap();
        let (repo, c) = two_branches(dir.path());
        git(&repo, &["config", "branch.main.mergeoptions", options]);
        let merged = git::merge(&repo, "main", &c, "m").await.unwrap();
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
    git::merge(&repo, "main", &c, "m").await.unwrap();
    assert!(git(&repo, &["cat-file", "commit", "main"]).contains("gpgsig signature"));
}

#[tokio::test]
async fn a_reviewer_gets_a_repository_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, c) = two_branches(dir.path());
    let base = git(&repo, &["merge-base", "main", &c]);
    let place = dir.path().join("review");
    let folder = git::add_review_copy(&repo, &place, &c, &base).await.unwrap();
    assert_eq!(folder, place.join("review"), "in a folder of its own, that a sandboxed reviewer can't make again");
    assert!(!folder.join(".git").exists(), "or each agent asks whether to trust it");
    let at = folder.join("repo");
    assert_eq!(git(&at, &["rev-parse", "HEAD"]), c);
    assert_eq!(git(&at, &["diff", "--name-only", &base, &c]), "a.txt");
    assert_eq!(git(&at, &["status", "--porcelain"]), "");
    assert!(at.join(".git").is_dir(), "it doesn't point into the repository");
    let listed = git(&repo, &["worktree", "list", "--porcelain"]);
    assert!(listed.contains(folder.canonicalize().unwrap().to_str().unwrap()), "Termic opens only listed worktrees");

    // Nothing it does there reaches the repository.
    git(&at, &["config", "core.hooksPath", "/evil"]);
    commit_as(&at, "b.txt");
    assert_eq!(git(&repo, &["config", "--default=none", "--get", "core.hooksPath"]), "none");
    assert!(!dir.path().join("repo/.git/worktrees/review/logs/HEAD.lock").exists());
    git(&repo, &["fsck", "--strict"]);

    git(&repo, &["worktree", "prune", "--expire", "now"]);
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 2, "Termic prunes while others are being made");

    git::add_review_copy(&repo, &place, &c, &base).await.expect("a second time, after a restart");
    assert!(!at.join("b.txt").exists());
    git::remove_review_copy(&repo, &place).await.unwrap();
    assert!(!place.exists());
    let left = std::fs::read_dir(dir.path()).unwrap().map(|f| f.unwrap().file_name()).collect::<Vec<_>>();
    assert_eq!(left, ["repo"], "nothing else stays");
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
    git::remove_review_copy(&repo, &place).await.expect("already gone is fine");
}

fn commit_as(repo: &Path, file: &str) {
    git(repo, &["config", "user.name", "Reviewer"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    commit(repo, file, "x");
}

#[tokio::test]
async fn a_long_branch_comes_with_all_its_commits() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, _) = two_branches(dir.path());
    let base = git(&repo, &["rev-parse", "main"]);
    for n in 0..60 {
        git(&repo, &["commit", "-q", "--allow-empty", "-m", &n.to_string()]);
    }
    let c = commit(&repo, "c.txt", "3");
    let at = git::add_review_copy(&repo, &dir.path().join("review"), &c, &base).await.unwrap().join("repo");
    assert_eq!(git(&at, &["diff", "--name-only", &base, &c]), "c.txt");
}

#[tokio::test]
async fn a_branch_in_the_middle_of_a_rebase_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, c) = two_branches(dir.path());
    git(&repo, &["switch", "-q", "-c", "up", "HEAD~1"]);
    commit(&repo, "b.txt", "other");
    git(&repo, &["switch", "-q", "main"]);
    let before = git(&repo, &["rev-parse", "main"]);
    let rebase = std::process::Command::new("git").current_dir(&repo).args(["rebase", "-q", "up"]).output().unwrap();
    assert!(!rebase.status.success(), "it stops at the conflict");
    let e = git::merge(&repo, "main", &c, "m").await.unwrap_err();
    assert!(matches!(&e, MergeError::Other(e) if format!("{e:#}").contains("main")), "{e:?}");
    assert_eq!(git(&repo, &["rev-parse", "main"]), before);
}

#[tokio::test]
async fn the_main_checkout_is_found_from_everywhere() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let wt = dir.path().join("wt");
    git(&repo, &["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap()]);
    assert_eq!(git::checkout(&wt).await.unwrap(), (repo.clone(), Some("main".to_string())));
    std::fs::create_dir(repo.join("src")).unwrap();
    assert_eq!(git::checkout(&repo.join("src")).await.unwrap(), (repo.clone(), Some("main".to_string())));
    git(&repo, &["switch", "-q", "--detach"]);
    assert_eq!(git::checkout(&repo).await.unwrap(), (repo.clone(), None));

    git(&repo, &["switch", "-q", "main"]);
    git(&repo, &["tag", "main"]);
    assert_eq!(git::checkout(&repo).await.unwrap().1.unwrap(), "main", "a tag has the same name");

    let other = dir.path().join("other");
    let apart = dir.path().join("apart");
    git(dir.path(), &["init", "-q", "-b", "main", "--separate-git-dir", apart.to_str().unwrap(), "other"]);
    assert_eq!(git::checkout(&other).await.unwrap(), (other.canonicalize().unwrap(), Some("main".to_string())));
}

#[tokio::test]
async fn a_merge_that_is_already_there_is_not_made_twice() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, c) = two_branches(dir.path());
    let merged = git::merge(&repo, "main", &c, "m").await.unwrap();
    commit(&repo, "later.txt", "x");
    let main = git(&repo, &["rev-parse", "main"]);
    assert_eq!(git::merge(&repo, "main", &c, "m").await.unwrap(), merged);
    assert_eq!(git(&repo, &["rev-parse", "main"]), main);
}

#[tokio::test]
async fn files_in_lfs_are_whole_after_a_merge() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    // Stands in for Git LFS, which obeys the same variable.
    let smudge = "if [ -n \"$GIT_LFS_SKIP_SMUDGE\" ]; then cat; else cat >/dev/null; echo whole; fi";
    git(&repo, &["config", "filter.large.smudge", &script(dir.path().join("smudge"), smudge)]);
    git(&repo, &["config", "filter.large.clean", &script(dir.path().join("clean"), "cat >/dev/null; echo pointer")]);
    commit(&repo, ".gitattributes", "*.bin filter=large\n");
    git(&repo, &["switch", "-q", "-c", "work"]);
    let c = commit(&repo, "a.bin", "whole\n");
    git(&repo, &["switch", "-q", "main"]);
    git::merge(&repo, "main", &c, "m").await.unwrap();
    assert_eq!(std::fs::read_to_string(repo.join("a.bin")).unwrap(), "whole\n");
}

#[tokio::test]
async fn a_reviewer_gets_everything_from_a_partial_clone() {
    let dir = tempfile::tempdir().unwrap();
    let origin = repo(dir.path());
    git(&origin, &["config", "uploadpack.allowFilter", "true"]);
    commit(&origin, "README.md", "newer\n");
    let partial = dir.path().join("partial");
    let from = format!("file://{}", origin.display());
    git(dir.path(), &["clone", "-q", "--filter=blob:none", &from, partial.to_str().unwrap()]);
    let base = git(&partial, &["rev-parse", "HEAD"]);
    git(&partial, &["config", "user.name", "Test"]);
    git(&partial, &["config", "user.email", "test@example.com"]);
    git(&partial, &["config", "commit.gpgsign", "false"]);
    let c = commit(&partial, "a.txt", "1");
    let at = git::add_review_copy(&partial, &dir.path().join("review"), &c, &base).await.unwrap().join("repo");
    assert_eq!(git(&at, &["show", "HEAD~2:README.md"]), "hello", "older files come too");
}

#[tokio::test]
async fn a_merge_keeps_files_that_git_ignores() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    commit(&repo, ".gitignore", ".env\n");
    git(&repo, &["switch", "-q", "-c", "work"]);
    std::fs::write(repo.join(".env"), "theirs").unwrap();
    git(&repo, &["add", "--force", ".env"]);
    git(&repo, &["commit", "-q", "-m", "Add .env"]);
    let c = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["switch", "-q", "main"]);
    std::fs::write(repo.join(".env"), "mine").unwrap();
    let before = git(&repo, &["rev-parse", "main"]);
    let e = git::merge(&repo, "main", &c, "m").await.unwrap_err();
    assert!(matches!(&e, MergeError::Other(e) if format!("{e:#}").contains(".env")), "{e:?}");
    assert_eq!(std::fs::read_to_string(repo.join(".env")).unwrap(), "mine");
    assert_eq!(git(&repo, &["rev-parse", "main"]), before);
}

#[tokio::test]
async fn commits_on_no_branch_are_seen() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    assert!(git::is_on_a_branch(&repo).await.unwrap());
    git(&repo, &["switch", "-q", "--detach"]);
    assert!(git::is_on_a_branch(&repo).await.unwrap(), "main still has it");
    commit(&repo, "a.txt", "1");
    assert!(!git::is_on_a_branch(&repo).await.unwrap());
}

#[tokio::test]
async fn a_branch_is_named_so_that_no_tag_can_be_meant() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    assert_eq!(git::clear_name(&repo, "main").await.unwrap(), "main");
    git(&repo, &["tag", "main"]);
    let name = git::clear_name(&repo, "main").await.unwrap();
    git(&repo, &["branch", "new", &name]);
    assert!(git::clear_name(&repo, "nope").await.is_err());
}

#[tokio::test]
async fn a_reviewer_is_taken_off_the_list_when_a_link_leads_to_its_folder() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let c = git(&repo, &["rev-parse", "HEAD"]);
    std::fs::create_dir(dir.path().join("real")).unwrap();
    std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("link")).unwrap();
    let place = dir.path().join("link/worktrees/review");
    git::add_review_copy(&repo, &place, &c, &c).await.unwrap();
    git::remove_review_copy(&repo, &place).await.unwrap();
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
}

#[tokio::test]
async fn settings_that_can_change_what_git_does_are_listed() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let before = git::settings(&repo).await.unwrap();
    let harmless = [
        ("submodule.s.url", "git@example.com:s"),
        ("submodule.s.active", "true"),
        ("remote.origin.gh-resolved", "base"),
        ("branch.main.remote", "origin"),
        ("remote.a.b.url", "git@example.com:a/b"),
        ("lfs.repositoryformatversion", "0"),
        ("lfs.https://example.com/a.git/info/lfs.access", "basic"),
    ];
    for (key, value) in harmless {
        git(&repo, &["config", key, value]);
        assert_eq!(git::settings(&repo).await.unwrap(), before, "{key}");
    }
    let elsewhere = dir.path().join("more");
    std::fs::write(&elsewhere, "[merge \"m\"]\n driver = run me\n").unwrap();
    let settings = [
        ("filter.x.y.clean", "a\nb"),
        // Merges are made in this name.
        ("user.name", "someone else"),
        ("submodule.s.update", "!run"),
        ("gpg.ssh.defaultKeyCommand", "k"),
        ("gc.recentObjectsHook", "h"),
        ("hook.h.command", "h"),
        ("core.sshCommand", "c"),
        ("remote.r.uploadpack", "u"),
        ("lfs.extension.e.clean", "e"),
        ("lfs.customtransfer.t.path", "p"),
        ("lfs.standalonetransferagent", "t"),
        ("include.path", elsewhere.to_str().unwrap()),
    ];
    for (key, value) in settings {
        let known = git::settings(&repo).await.unwrap();
        git(&repo, &["config", key, value]);
        let now = git::settings(&repo).await.unwrap();
        assert!(now.iter().any(|s| !known.contains(s)), "{key}: {now:?}");
    }
    assert!(git::settings(&repo).await.unwrap().iter().any(|s| s.starts_with("merge.m.driver=")));

    // Git runs these when a worktree is made. Others only when somebody commits or pushes.
    let known = git::settings(&repo).await.unwrap();
    let hooks = repo.join(".git/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(hooks.join("pre-push"), "x").unwrap();
    assert_eq!(git::settings(&repo).await.unwrap(), known);
    std::fs::write(hooks.join("post-checkout"), "x").unwrap();
    let one = git::settings(&repo).await.unwrap();
    std::fs::write(hooks.join("post-checkout"), "y").unwrap();
    let other = git::settings(&repo).await.unwrap();
    assert!(known.len() < one.len() && one != other, "{other:?}");
}

#[tokio::test]
async fn a_checkout_that_git_was_told_is_elsewhere_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let other = dir.path().join("other");
    std::fs::create_dir(&other).unwrap();
    git(&repo, &["config", "core.worktree", other.to_str().unwrap()]);
    assert!(git::checkout(&repo).await.is_err());
}
