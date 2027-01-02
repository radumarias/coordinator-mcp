//! The git commands the coordinator runs itself.

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use sha2::{Digest, Sha256};
use tokio::process::Command;

/// How many commits before the reviewed ones a reviewer can look back on.
const HISTORY: u32 = 50;
/// The folder with the commit, in the folder of its reviewer.
pub const REPO: &str = "repo";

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

/// How long one git command may take. One can hang on a passphrase that nobody types.
const LIMIT: Duration = Duration::from_secs(300);

async fn run(dir: &Path, args: &[&str]) -> Result<Output> {
    let done = Command::new("git")
        .current_dir(dir)
        // The repository's hooks are for the people who work in it. A file system monitor is a program
        // too, and Termic's sandbox lets agents write the person's own git settings.
        .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        // Lets a partial clone load files it left out, also when a reviewer's folder is made from it.
        .env("GIT_NO_LAZY_FETCH", "0")
        .stdin(Stdio::null())
        // Ctrl-C in the coordinator's terminal must not cut a merge short.
        .process_group(0)
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(LIMIT, done).await;
    out.with_context(|| format!("git didn't finish in {} seconds", LIMIT.as_secs()))?.context("can't run git")
}

async fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = run(dir, args).await?;
    if !out.status.success() {
        // Past the settings that come first.
        let verb = args.iter().find(|a| !a.starts_with('-') && !a.contains('=')).copied().unwrap_or_default();
        bail!("git {verb} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

fn text(path: &Path) -> Result<&str> {
    path.to_str().with_context(|| format!("{} isn't valid UTF-8", path.display()))
}

/// The settings in the repository's own config, as `key=value`, without those that make no
/// difference to the commands here. An agent that can commit can write them. Many have git run a
/// program, and the coordinator has no sandbox. The hooks that git runs for a new worktree are listed
/// too, because Termic makes one outside the sandbox.
pub async fn settings(dir: &Path) -> Result<Vec<String>> {
    let list = git(dir, &["config", "--list", "--show-scope", "--includes", "-z"]).await?;
    let fields: Vec<_> = list.split('\0').collect();
    let own = fields.as_chunks::<2>().0.iter().filter(|f| matches!(f[0], "local" | "worktree")).map(|f| f[1]);
    let matters = own.filter(|setting| !is_harmless(setting.lines().next().unwrap_or_default()));
    let mut all: Vec<_> = matters.map(|setting| setting.replacen('\n', "=", 1)).collect();
    let hooks = common_dir(dir).await?.join("hooks");
    for name in ["post-checkout", "post-index-change", "reference-transaction"] {
        if let Ok(hook) = std::fs::read(hooks.join(name)) {
            all.push(format!("hooks.{name}={:x}", Sha256::digest(hook)));
        }
    }
    Ok(all)
}

/// Settings that git, git-lfs and the person write in the course of ordinary work.
fn is_harmless(key: &str) -> bool {
    let (section, rest) = key.split_once('.').unwrap_or((key, ""));
    let name = rest.rsplit('.').next().unwrap_or_default();
    match section {
        "branch" => true,
        "remote" => ["url", "pushurl", "fetch", "gh-resolved"].contains(&name),
        "submodule" => ["url", "active"].contains(&name),
        "lfs" => {
            !rest.starts_with("extension.")
                && !rest.starts_with("customtransfer.")
                && !rest.ends_with("standalonetransferagent")
        }
        _ => false,
    }
}

/// Whether the person has commits here signed.
async fn signs(repo: &Path) -> Result<bool> {
    Ok(git(repo, &["config", "--type=bool", "--default=false", "--get", "commit.gpgsign"]).await? == "true")
}

/// The same, with GPG.
pub async fn signs_with_gpg(repo: &Path) -> bool {
    let format = git(repo, &["config", "--default=openpgp", "--get", "gpg.format"]).await;
    format.is_ok_and(|f| f == "openpgp") && signs(repo).await.unwrap_or(false)
}

/// What git asks GPG to sign with: the key that is set, or the committer.
pub async fn signing_key(repo: &Path) -> Result<String> {
    let set = git(repo, &["config", "--default=", "--get", "user.signingkey"]).await?;
    if !set.is_empty() {
        return Ok(set);
    }
    let committer = git(repo, &["var", "GIT_COMMITTER_IDENT"]).await?;
    let (name, _) = committer.rsplit_once('>').context("git doesn't know who commits")?;
    Ok(format!("{name}>"))
}

/// The files that differ between two commits.
pub async fn changed_files(repo: &Path, from: &str, to: &str) -> Result<Vec<String>> {
    let list = git(repo, &["diff", "--name-only", "--no-renames", "-z", from, to]).await?;
    Ok(list.split('\0').filter(|f| !f.is_empty()).map(Into::into).collect())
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

/// Whether a branch or a tag holds the current commit, so that it stays when this worktree goes.
pub async fn is_on_a_branch(dir: &Path) -> Result<bool> {
    let kept = ["refs/heads", "refs/tags", "refs/remotes"];
    let args = [&["for-each-ref", "--count=1", "--contains", "HEAD"], &kept[..]].concat();
    Ok(!git(dir, &args).await?.is_empty())
}

/// The main checkout's folder and the branch it is on, also from a linked worktree.
pub async fn checkout(dir: &Path) -> Result<(PathBuf, Option<String>)> {
    let dirs = git(dir, &["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir"]).await;
    let dirs = dirs.context("not a git repository")?;
    let main = if dirs.lines().next() == dirs.lines().last() {
        let main = git(dir, &["rev-parse", "--show-toplevel"]).await?;
        ensure!(
            dir.canonicalize()?.starts_with(&main),
            "this repository's git settings say that its files are in {main}"
        );
        main
    } else {
        let list = git(dir, &["worktree", "list", "--porcelain"]).await?;
        list.lines().next().and_then(|l| l.strip_prefix("worktree ")).context("no worktree")?.to_string()
    };
    // The short form says heads/main when there is a tag called main.
    let branch = git(Path::new(&main), &["symbolic-ref", "HEAD"]).await.ok();
    Ok((main.into(), branch.and_then(|b| b.strip_prefix("refs/heads/").map(Into::into))))
}

pub async fn is_branch(repo: &Path, name: &str) -> Result<bool> {
    Ok(run(repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{name}")]).await?.status.success())
}

/// The branch's shortest name that git takes for nothing else: "heads/main" when a tag is called main.
pub async fn clear_name(repo: &Path, branch: &str) -> Result<String> {
    let name = git(repo, &["for-each-ref", "--format=%(refname:short)", &format!("refs/heads/{branch}")]).await?;
    name.lines().next().map(Into::into).with_context(|| format!("there is no branch {branch}"))
}

/// The commit where `commit` left `target`.
pub async fn merge_base(repo: &Path, target: &str, commit: &str) -> Result<String> {
    git(repo, &["merge-base", &format!("refs/heads/{target}"), commit]).await
}

/// The folder inside `place` that a reviewer works in. Its sandbox lets it change this folder and
/// not `place`, so a program that outlives the reviewer can't make the folder again.
fn review_copy(place: &Path) -> PathBuf {
    place.join(place.file_name().unwrap_or_default())
}

/// What all worktrees of a repository share: its `.git`.
pub async fn common_dir(repo: &Path) -> Result<PathBuf> {
    Ok(git(repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).await?.into())
}

/// Puts `commit` in a new folder inside `place`, for a reviewer, and returns that folder. One left
/// there by a crash is replaced.
///
/// The folder is listed as a worktree of the repository, which is what Termic asks for. But it
/// holds a small repository of its own in [`REPO`], so a sandboxed reviewer can't change anything in
/// the real one. The folder itself is no repository, because agents ask for each new repository
/// whether to trust it.
pub async fn add_review_copy(repo: &Path, place: &Path, commit: &str, base: &str) -> Result<PathBuf> {
    remove_review_copy(repo, place).await?;
    let path = &review_copy(place);
    git(repo, &["worktree", "add", "--quiet", "--detach", "--no-checkout", "--lock", text(path)?, commit]).await?;
    // The lock keeps it listed while it has no `.git`.
    std::fs::remove_file(path.join(".git"))?;
    let format = git(repo, &["rev-parse", "--show-object-format"]).await?;
    let copy = &path.join(REPO);
    std::fs::create_dir(copy)?;
    git(copy, &["init", "--quiet", "--object-format", &format]).await?;
    let ahead: u32 = git(repo, &["rev-list", "--count", &format!("{base}..{commit}")]).await?.parse()?;
    let depth = (ahead + HISTORY).to_string();
    git(copy, &["fetch", "--quiet", "--no-tags", "--depth", &depth, text(repo)?, commit]).await?;
    // Files in Git LFS aren't there to copy, so they stay pointers.
    let no_lfs = ["-c", "filter.lfs.smudge=", "-c", "filter.lfs.process=", "-c", "filter.lfs.required=false"];
    git(copy, &[&no_lfs[..], &["checkout", "--quiet", "--detach", commit]].concat()).await?;
    Ok(path.clone())
}

/// Removes what [`add_review_copy`] made in `place`, and `place` too. One that is already gone is
/// fine.
pub async fn remove_review_copy(repo: &Path, place: &Path) -> Result<()> {
    // Git lists it by its real path, and can't work that out once the folder is gone.
    let above = place.parent().and_then(|p| p.canonicalize().ok());
    let place = &above.zip(place.file_name()).map_or_else(|| place.to_path_buf(), |(above, name)| above.join(name));
    let gone = |result: std::io::Result<()>| match result {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("can't remove {}", place.display()))
        }
        _ => Ok(()),
    };
    // Moved away first, because a program that is left in there may still write to it.
    let mut away = place.as_os_str().to_owned();
    away.push(".gone");
    gone(std::fs::remove_dir_all(&away))?;
    gone(std::fs::rename(place, &away))?;
    gone(std::fs::remove_dir_all(&away))?;
    let path = &review_copy(place);
    // Takes it off the list of worktrees. It fails when it isn't there any more.
    run(repo, &["worktree", "remove", "--force", "--force", text(path)?]).await.map(drop)
}

/// The worktree that has `branch` checked out, if one does.
pub async fn worktree_of(repo: &Path, branch: &str) -> Result<Option<PathBuf>> {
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
/// of the worktree that has it checked out. Uncommitted work there stops it. A merge that was made
/// before, just as the coordinator went down, is returned as it is.
pub async fn merge(repo: &Path, target: &str, commit: &str, message: &str) -> Result<String, MergeError> {
    let branch = format!("refs/heads/{target}");
    let old = git(repo, &["rev-parse", "--verify", &branch]).await?;
    if merge_base(repo, target, commit).await? == commit {
        let since = git(repo, &["rev-list", "--merges", "--parents", &old, &format!("^{commit}")]).await?;
        let made = since.lines().filter_map(|l| l.split_once(' ')).find(|(_, parents)| parents.ends_with(commit));
        return Ok(made.map_or(old, |(merge, _)| merge.into()));
    }
    let checked_out = worktree_of(repo, target).await?.filter(|dir| dir.exists());
    if let Some(dir) = &checked_out
        && !is_clean(dir).await?
    {
        return Err(MergeError::Dirty(dir.clone()));
    }
    let merged = merge_commit(repo, &old, commit, message).await?;
    // Both ways refuse when the branch has moved in the meantime.
    let moved = match &checked_out {
        Some(dir) => {
            let options = format!("branch.{target}.mergeoptions=");
            // An ignored file that the merge would replace may be the only copy.
            let how = ["merge", "--quiet", "--ff-only", "--no-overwrite-ignore", &merged];
            git(dir, &[&["-c", &options], &how[..]].concat()).await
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
    if signs(repo).await? {
        args.push("-S");
    }
    Ok(git(repo, &args).await?)
}
