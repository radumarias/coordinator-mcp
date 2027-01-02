//! The person's keys, for agents in a sandbox. The private ones stay with the key agents, which run
//! outside it.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::process::Command;

use crate::git;

const LIMIT: Duration = Duration::from_secs(20);
/// What `ssh-add -l` answers when the agent runs and holds no key.
const NO_KEYS: i32 = 1;

/// The programs that hold them.
#[derive(Debug, Clone)]
pub struct Keys {
    pub gpgconf: PathBuf,
    pub ssh_add: PathBuf,
}

impl Default for Keys {
    fn default() -> Keys {
        Keys { gpgconf: "gpgconf".into(), ssh_add: "ssh-add".into() }
    }
}

impl Keys {
    /// Has the key agents run, and returns the files that git needs in a sandbox to sign commits in
    /// `repo`. What doesn't work here, the agent hears from git.
    pub async fn open(&self, repo: &Path) -> Vec<PathBuf> {
        // Only keys whose passphrase is in the keychain. Nothing is asked.
        if matches!(run(&self.ssh_add, &["-l"]).await, Ok((NO_KEYS, _))) {
            let _ = run(&self.ssh_add, &["--apple-load-keychain"]).await;
        }
        if !git::signs_with_gpg(repo).await {
            return vec![];
        }
        self.gpg().await.unwrap_or_else(|e| {
            tracing::warn!("agents in a sandbox can't sign commits: {e:#}");
            vec![]
        })
    }

    async fn gpg(&self) -> Result<Vec<PathBuf>> {
        let home = self.gpgconf(&["--list-dirs", "homedir"]).await?;
        // The sandbox goes by real paths.
        let home = Path::new(home.trim()).canonicalize().with_context(|| format!("there is no folder {home}"))?;
        let common = home.join("common.conf");
        // Newer versions keep the public keys with a program of their own.
        let keyboxd = std::fs::read_to_string(&common).is_ok_and(|c| c.lines().any(|l| l.trim() == "use-keyboxd"));
        self.gpgconf(&["--launch", "gpg-agent"]).await?;
        let mut files = if keyboxd {
            self.gpgconf(&["--launch", "keyboxd"]).await?;
            vec![common]
        } else {
            vec![home.join("pubring.kbx"), home.join("trustdb.gpg")]
        };
        files.retain(|f| f.exists());
        Ok(files)
    }

    async fn gpgconf(&self, args: &[&str]) -> Result<String> {
        match run(&self.gpgconf, args).await? {
            (0, said) => Ok(said),
            (code, _) => bail!("gpgconf {} failed with {code}", args.join(" ")),
        }
    }
}

async fn run(program: &Path, args: &[&str]) -> Result<(i32, String)> {
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(LIMIT, command.output()).await;
    let out = out.context("it didn't answer")?.with_context(|| format!("can't run {}", program.display()))?;
    Ok((out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into()))
}
