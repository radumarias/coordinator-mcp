//! The git commands the coordinator runs itself.
//!
//! Agents can write to the repository's shared `.git`, even from Termic's sandbox, so hooks and
//! the file-system monitor set there are switched off for these commands.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use tokio::process::Command;

#[derive(Debug)]
pub enum MergeError {
    /// The branch is checked out here, with uncommitted changes.
    Dirty(PathBuf),
    /// The files that conflict, or git's own words.
    Conflict(String),
    Other(anyhow::Error),
}

impl From<anyhow::Error> for MergeError {
    fn from(e: anyhow::Error) -> Self {
        MergeError::Other(e)
    }
}

async fn run(dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .current_dir(dir)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("can't run git")
}

async fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = run(dir, args).await?;
    if !out.status.success() {
        bail!("git {} failed: {}", args[0], String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

fn text(path: &Path) -> Result<&str> {
    path.to_str().with_context(|| format!("{} isn't valid UTF-8", path.display()))
}

pub async fn head(dir: &Path) -> Result<String> {
    git(dir, &["rev-parse", "HEAD"]).await
}

/// Whether nothing is uncommitted, untracked files included.
pub async fn is_clean(dir: &Path) -> Result<bool> {
    Ok(git(dir, &["status", "--porcelain", "--untracked-files=normal"]).await?.is_empty())
}

/// The main checkout's folder and the branch it is on.
pub async fn checkout(dir: &Path) -> Result<(PathBuf, String)> {
    let top = git(dir, &["rev-parse", "--show-toplevel"]).await.context("not a git repository")?;
    let branch = git(dir, &["symbolic-ref", "--short", "HEAD"]).await.context("no branch is checked out")?;
    Ok((top.into(), branch))
}

pub async fn is_branch(repo: &Path, name: &str) -> Result<bool> {
    Ok(run(repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{name}")]).await?.status.success())
}

/// The commit where `commit` left `target`.
pub async fn merge_base(repo: &Path, target: &str, commit: &str) -> Result<String> {
    git(repo, &["merge-base", &format!("refs/heads/{target}"), commit]).await
}

/// Checks out `commit`, on no branch, in a new worktree at `path`. One left there by a crash is
/// replaced.
pub async fn add_review_worktree(repo: &Path, path: &Path, commit: &str) -> Result<()> {
    remove_worktree(repo, path).await?;
    git(repo, &["worktree", "add", "--quiet", "--detach", text(path)?, commit]).await?;
    Ok(())
}

/// Removes a worktree and whatever is in it. One that is already gone is fine.
pub async fn remove_worktree(repo: &Path, path: &Path) -> Result<()> {
    if path.exists() {
        git(repo, &["worktree", "remove", "--force", "--force", text(path)?]).await?;
    }
    git(repo, &["worktree", "prune"]).await?;
    Ok(())
}

/// The worktree that has `branch` checked out, if one does.
async fn worktree_of(repo: &Path, branch: &str) -> Result<Option<PathBuf>> {
    let list = git(repo, &["worktree", "list", "--porcelain"]).await?;
    let wanted = format!("branch refs/heads/{branch}");
    let mut path = None;
    for line in list.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(PathBuf::from(p));
        } else if line == wanted {
            return Ok(path);
        }
    }
    Ok(None)
}

/// Merges `commit` into `target` with a merge commit, and returns where `target` is then.
///
/// The merge happens in the worktree that has `target` checked out, so its files stay in step, or
/// in a temporary one at `scratch`. It never touches uncommitted work, and one that conflicts is
/// undone.
pub async fn merge(
    repo: &Path,
    target: &str,
    commit: &str,
    message: &str,
    scratch: &Path,
) -> Result<String, MergeError> {
    let checked_out = worktree_of(repo, target).await?;
    let temporary = checked_out.is_none();
    let dir = match checked_out {
        Some(dir) => dir,
        None => {
            remove_worktree(repo, scratch).await?;
            git(repo, &["worktree", "add", "--quiet", text(scratch)?, target]).await?;
            scratch.to_path_buf()
        }
    };
    let result = merge_in(&dir, commit, message).await;
    if temporary {
        remove_worktree(repo, scratch).await?;
    }
    result
}

async fn merge_in(dir: &Path, commit: &str, message: &str) -> Result<String, MergeError> {
    if !is_clean(dir).await? {
        return Err(MergeError::Dirty(dir.to_path_buf()));
    }
    let out = run(dir, &["merge", "--no-ff", "-m", message, commit]).await?;
    if out.status.success() {
        return Ok(head(dir).await?);
    }
    let conflicts = git(dir, &["diff", "--name-only", "--diff-filter=U"]).await?;
    // Fails when the merge never started, and then there is nothing to undo.
    let _ = run(dir, &["merge", "--abort"]).await?;
    if conflicts.is_empty() {
        let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(MergeError::Other(anyhow::anyhow!("git merge failed: {said}")));
    }
    Err(MergeError::Conflict(conflicts.lines().collect::<Vec<_>>().join(", ")))
}
