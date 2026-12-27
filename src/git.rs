//! The git commands the coordinator runs itself.
//!
//! Agents can write to the repository's shared `.git`, even from Termic's sandbox. So these
//! commands run no hooks, no other program that was set up there behind the person's back, and
//! nothing is merged whose content doesn't match its hash.

use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};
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

fn command(dir: &Path, args: &[&str]) -> std::process::Command {
    use std::os::unix::process::CommandExt;

    let mut command = std::process::Command::new("git");
    command
        .current_dir(dir)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false", "-c", "submodule.recurse=false"])
        // Collecting garbage can run programs too.
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
        // A cache of what commits hold, which nothing checks against them.
        .args(["-c", "core.commitGraph=false"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        // An object is what its hash says, and is never fetched.
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", "/dev/null")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .stdin(Stdio::null())
        // Ctrl-C in the coordinator's terminal must not cut a merge short.
        .process_group(0);
    command
}

async fn run(dir: &Path, args: &[&str]) -> Result<Output> {
    Command::from(command(dir, args)).kill_on_drop(true).output().await.context("can't run git")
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

/// The repository's settings that could make git run a program, as they were when the person
/// vouched for them. Only a hash, because settings can hold secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trusted(String);

impl Trusted {
    pub async fn now(dir: &Path) -> Result<Trusted> {
        let all = git(dir, &["config", "--list", "--show-scope", "--includes", "--null"]).await?;
        let mut hash = Sha256::new();
        // Each setting is two fields: its scope, and its key and value.
        let mut fields = all.split('\0');
        while let (Some(scope), Some(setting)) = (fields.next(), fields.next()) {
            if matches!(scope, "local" | "worktree") && !is_harmless(setting) {
                hash.update(setting);
                hash.update([0]);
            }
        }
        Ok(Trusted(format!("{:x}", hash.finalize())))
    }

    async fn check(&self, dir: &Path) -> Result<()> {
        ensure!(
            *self == Trusted::now(dir).await?,
            "the git settings of this repository changed, and git might run other programs than before (see \
             .git/config). If the person changed that, they can run coord lead again to accept it"
        );
        Ok(())
    }
}

/// Whether git runs nothing new because of this setting, given what [`command`] switches off.
/// `setting` is a key, a line break and a value. A setting that isn't known here counts as a risk.
fn is_harmless(setting: &str) -> bool {
    // What git and everyday tools write while people work.
    const SECTIONS: [&str; 18] = [
        "advice.",
        "branch.",
        "color.",
        "column.",
        "fetch.",
        "gitflow.",
        "gui.",
        "init.",
        "log.",
        "maintenance.",
        "pull.",
        "push.",
        "rebase.",
        "remote.",
        "rerere.",
        "status.",
        "submodule.",
        "user.",
    ];
    const KEYS: [&str; 4] = ["core.hookspath", "core.fsmonitor", "core.untrackedcache", "lfs.repositoryformatversion"];
    // What `git lfs install --local` writes.
    const LFS: [&str; 4] = [
        "filter.lfs.clean\ngit-lfs clean -- %f",
        "filter.lfs.smudge\ngit-lfs smudge -- %f",
        "filter.lfs.process\ngit-lfs filter-process",
        "filter.lfs.required\ntrue",
    ];
    let key = setting.split('\n').next().unwrap_or_default();
    SECTIONS.iter().any(|s| key.starts_with(s))
        || KEYS.contains(&key)
        || LFS.contains(&setting)
        || (key.starts_with("lfs.http") && key.ends_with(".access"))
}

pub async fn head(dir: &Path) -> Result<String> {
    git(dir, &["rev-parse", "HEAD"]).await
}

/// Whether nothing is uncommitted, untracked files included.
pub async fn is_clean(dir: &Path, trusted: &Trusted) -> Result<bool> {
    trusted.check(dir).await?;
    // Changes inside a submodule are no part of a commit here.
    let args = ["status", "--porcelain", "--untracked-files=normal", "--ignore-submodules=dirty"];
    Ok(git(dir, &args).await?.is_empty())
}

/// The main checkout's folder and the branch it is on, also from a linked worktree.
pub async fn checkout(dir: &Path) -> Result<(PathBuf, String)> {
    let list = git(dir, &["worktree", "list", "--porcelain"]).await.context("not a git repository")?;
    let main = list.lines().next().and_then(|l| l.strip_prefix("worktree ")).context("no worktree")?;
    let branch = git(Path::new(main), &["symbolic-ref", "--short", "HEAD"]).await;
    Ok((main.into(), branch.context("no branch is checked out")?))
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
pub async fn add_review_worktree(repo: &Path, path: &Path, commit: &str, trusted: &Trusted) -> Result<()> {
    trusted.check(repo).await?;
    remove_worktree(repo, path).await?;
    git(repo, &["worktree", "add", "--quiet", "--detach", text(path)?, commit]).await?;
    Ok(())
}

/// Removes a worktree of ours and whatever is in it. One that is already gone is fine.
pub async fn remove_worktree(repo: &Path, path: &Path) -> Result<()> {
    // Git refuses to remove one that an agent damaged.
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("can't remove {}", path.display()));
        }
        _ => {}
    }
    // Fails when git doesn't know it any more. `git worktree prune` would clean up more, but it
    // follows links that an agent can plant in `.git`.
    let _ = run(repo, &["worktree", "remove", "--force", "--force", text(path)?]).await?;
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

/// Merges `commit` into `target` with a merge commit, and returns that.
///
/// The merge is made without touching any files. Then `target` moves to it, along with the files
/// of the worktree that has it checked out. Uncommitted work there stops it.
pub async fn merge(
    repo: &Path,
    target: &str,
    commit: &str,
    message: &str,
    trusted: &Trusted,
) -> Result<String, MergeError> {
    trusted.check(repo).await?;
    let checked_out = worktree_of(repo, target).await?.filter(|dir| dir.exists());
    if let Some(dir) = &checked_out
        && !is_clean(dir, trusted).await?
    {
        return Err(MergeError::Dirty(dir.clone()));
    }
    let branch = format!("refs/heads/{target}");
    let old = git(repo, &["rev-parse", "--verify", &branch]).await?;
    let bases = git(repo, &["merge-base", "--all", &old, commit]).await?;
    check_objects(repo, &[&[commit, &old], bases.lines().collect::<Vec<_>>().as_slice()].concat()).await?;
    let merged = merge_commit(repo, &old, commit, message).await?;
    match checked_out {
        Some(dir) => {
            let options = format!("branch.{target}.mergeoptions=");
            let moved = git(&dir, &["-c", &options, "merge", "--quiet", "--ff-only", &merged]).await;
            moved.with_context(|| format!("can't bring {target} to the merge"))?;
            if head(&dir).await? != merged {
                return Err(anyhow!("git merge didn't bring {target} to {merged}").into());
            }
        }
        None => drop(git(repo, &["update-ref", "-m", message, &branch, &merged, &old]).await?),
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

/// Makes sure that everything in these commits is what its hash says. Git doesn't check that when
/// it merges, and an agent could have swapped a file in the object store.
async fn check_objects(repo: &Path, commits: &[&str]) -> Result<()> {
    let ids =
        git(repo, &[&["rev-list", "--objects", "--no-object-names", "--no-walk"], commits].concat()).await? + "\n";
    let mut input = tempfile::tempfile()?;
    input.write_all(ids.as_bytes())?;
    input.rewind()?;
    let mut batch = command(repo, &["cat-file", "--batch"]);
    batch.stdin(input).stdout(Stdio::piped()).stderr(Stdio::null());
    tokio::task::spawn_blocking(move || {
        let mut child = batch.spawn().context("can't run git")?;
        let mut objects = BufReader::new(child.stdout.take().context("no output")?);
        let checked = ids.lines().try_for_each(|id| check_object(&mut objects, id));
        if checked.is_err() {
            let _ = child.kill();
        }
        child.wait()?;
        checked
    })
    .await?
}

/// Reads the next object from `git cat-file --batch` and compares its content with its id.
fn check_object(objects: &mut impl BufRead, id: &str) -> Result<()> {
    let mut header = String::new();
    objects.read_line(&mut header)?;
    let about: Vec<&str> = header.trim_end().split(' ').collect();
    let [_, kind, size] = about[..] else { bail!("git object {id} is damaged or missing") };
    let start = format!("{kind} {size}\0");
    let mut content = objects.take(size.parse()?);
    let hash = if id.len() == 40 {
        let mut hash = Sha1::new_with_prefix(start);
        std::io::copy(&mut content, &mut hash)?;
        format!("{:x}", hash.finalize())
    } else {
        let mut hash = Sha256::new_with_prefix(start);
        std::io::copy(&mut content, &mut hash)?;
        format!("{:x}", hash.finalize())
    };
    ensure!(hash == id, "git object {id} was tampered with: its content doesn't match. Nothing was merged");
    objects.read_exact(&mut [0])?;
    Ok(())
}
