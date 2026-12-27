//! The git commands the coordinator runs itself.

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use tokio::process::Command;

/// How many commits before the reviewed ones a reviewer can look back on.
const HISTORY: u32 = 50;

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

async fn run(dir: &Path, args: &[&str]) -> Result<Output> {
    Command::new("git")
        .current_dir(dir)
        // The repository's hooks are for the people who work in it.
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        // Files in Git LFS aren't there to copy.
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .stdin(Stdio::null())
        // Ctrl-C in the coordinator's terminal must not cut a merge short.
        .process_group(0)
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
    // Changes inside a submodule are no part of a commit here.
    let args = ["status", "--porcelain", "--untracked-files=normal", "--ignore-submodules=dirty"];
    Ok(git(dir, &args).await?.is_empty())
}

/// The main checkout's folder and the branch it is on, also from a linked worktree.
pub async fn checkout(dir: &Path) -> Result<(PathBuf, Option<String>)> {
    let dirs = git(dir, &["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir"]).await;
    let dirs = dirs.context("not a git repository")?;
    let main = if dirs.lines().next() == dirs.lines().last() {
        git(dir, &["rev-parse", "--show-toplevel"]).await?
    } else {
        let list = git(dir, &["worktree", "list", "--porcelain"]).await?;
        list.lines().next().and_then(|l| l.strip_prefix("worktree ")).context("no worktree")?.to_string()
    };
    let branch = git(Path::new(&main), &["symbolic-ref", "--short", "HEAD"]).await.ok();
    Ok((main.into(), branch))
}

pub async fn is_branch(repo: &Path, name: &str) -> Result<bool> {
    Ok(run(repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{name}")]).await?.status.success())
}

/// The commit where `commit` left `target`.
pub async fn merge_base(repo: &Path, target: &str, commit: &str) -> Result<String> {
    git(repo, &["merge-base", &format!("refs/heads/{target}"), commit]).await
}

/// Puts `commit` in a new folder at `path`, for a reviewer. One left there by a crash is replaced.
///
/// The folder is listed as a worktree of the repository, which is what Termic asks for. But it
/// holds a small repository of its own, so a sandboxed reviewer can't change anything in the real
/// one.
pub async fn add_review_copy(repo: &Path, path: &Path, commit: &str, base: &str) -> Result<()> {
    remove_review_copy(repo, path).await?;
    git(repo, &["worktree", "add", "--quiet", "--detach", "--no-checkout", text(path)?, commit]).await?;
    std::fs::remove_file(path.join(".git"))?;
    let format = git(repo, &["rev-parse", "--show-object-format"]).await?;
    git(path, &["init", "--quiet", "--object-format", &format]).await?;
    let ahead: u32 = git(repo, &["rev-list", "--count", &format!("{base}..{commit}")]).await?.parse()?;
    let depth = (ahead + HISTORY).to_string();
    git(path, &["fetch", "--quiet", "--no-tags", "--depth", &depth, text(repo)?, commit]).await?;
    git(path, &["checkout", "--quiet", "--detach", commit]).await?;
    Ok(())
}

/// Removes a reviewer's folder. One that is already gone is fine.
pub async fn remove_review_copy(repo: &Path, path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("can't remove {}", path.display()));
        }
        _ => {}
    }
    // Takes it off the list of worktrees. It fails when it isn't there any more.
    run(repo, &["worktree", "remove", "--force", "--force", text(path)?]).await.map(drop)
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

/// Merges `commit` into `target` with a merge commit, and returns that.
///
/// The merge is made without touching any files. Then `target` moves to it, along with the files
/// of the worktree that has it checked out. Uncommitted work there stops it.
pub async fn merge(repo: &Path, target: &str, commit: &str, message: &str) -> Result<String, MergeError> {
    let checked_out = worktree_of(repo, target).await?.filter(|dir| dir.exists());
    if let Some(dir) = &checked_out
        && !is_clean(dir).await?
    {
        return Err(MergeError::Dirty(dir.clone()));
    }
    let branch = format!("refs/heads/{target}");
    let old = git(repo, &["rev-parse", "--verify", &branch]).await?;
    let merged = merge_commit(repo, &old, commit, message).await?;
    // Both ways refuse when the branch has moved in the meantime.
    let moved = match &checked_out {
        Some(dir) => {
            let options = format!("branch.{target}.mergeoptions=");
            git(dir, &["-c", &options, "merge", "--quiet", "--ff-only", &merged]).await
        }
        None => {
            // Unlike `git update-ref`, this leaves a branch alone that is being rebased.
            let to = format!("{merged}:{branch}");
            let keep = ["--no-tags", "--no-prune", "--no-prune-tags", "--no-write-fetch-head"];
            git(repo, &[&["fetch", "--quiet"], &keep[..], &[".", &to]].concat()).await
        }
    };
    moved.with_context(|| format!("can't bring {target} to the merge"))?;
    if git(repo, &["rev-parse", &branch]).await? != merged {
        return Err(anyhow!("git didn't bring {target} to the merge {merged}").into());
    }
    Ok(merged)
}

/// Makes the merge commit. No branch points to it yet.
async fn merge_commit(repo: &Path, target: &str, commit: &str, message: &str) -> Result<String, MergeError> {
    let out = run(repo, &["merge-tree", "--write-tree", "--name-only", "--no-messages", target, commit]).await?;
    let said = String::from_utf8_lossy(&out.stdout);
    let mut lines = said.lines();
    let tree = lines.next().unwrap_or_default();
    match out.status.code() {
        Some(0) => {}
        Some(1) if !tree.is_empty() => return Err(MergeError::Conflict(lines.collect::<Vec<_>>().join(", "))),
        _ => {
            let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(MergeError::Other(anyhow!("git merge-tree failed: {why}")));
        }
    }
    let mut args = vec!["commit-tree", tree, "-p", target, "-p", commit, "-m", message];
    // Unlike `git merge`, this signs only when it is told to.
    if git(repo, &["config", "--type=bool", "--default=false", "--get", "commit.gpgsign"]).await? == "true" {
        args.push("-S");
    }
    Ok(git(repo, &args).await?)
}
