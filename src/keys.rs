//! The person's keys, for agents in a sandbox. The private ones stay with the key agents, which run
//! outside it.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::git;
use crate::store::create_private_dir;

const LIMIT: Duration = Duration::from_secs(20);
/// What `ssh-add -l` answers when the agent runs and holds no key.
const NO_KEYS: i32 = 1;

/// The programs that know them.
#[derive(Debug, Clone)]
pub struct Keys {
    pub gpg: PathBuf,
    pub gpgconf: PathBuf,
    pub ssh_add: PathBuf,
}

impl Default for Keys {
    fn default() -> Keys {
        Keys { gpg: "gpg".into(), gpgconf: "gpgconf".into(), ssh_add: "ssh-add".into() }
    }
}

impl Keys {
    /// Has the key agents run, for whoever signs commits in `repo` or pushes from it.
    pub async fn wake(&self, repo: &Path) {
        // Only keys whose passphrase is in the keychain. Nothing is asked.
        if matches!(run(&self.ssh_add, &["-l"], &[]).await, Ok((NO_KEYS, _))) {
            let _ = run(&self.ssh_add, &["--apple-load-keychain"], &[]).await;
        }
        if git::signs_with_gpg(repo).await
            && let Err(e) = done(&self.gpgconf, &["--launch", "gpg-agent"], &[]).await
        {
            tracing::warn!("agents in a sandbox can't sign commits: {e:#}");
        }
    }

    /// Makes a GnuPG home that signs commits in `repo` as the person does. It holds their public key, and
    /// says where their own gpg-agent listens. An agent may write to it, so nobody else may use it: GnuPG
    /// starts programs that are named in there. Returns false when commits aren't signed with GPG.
    pub async fn make_home(&self, repo: &Path, home: &Path) -> Result<bool> {
        if !git::signs_with_gpg(repo).await {
            return Ok(false);
        }
        let key = git::signing_key(repo).await?;
        let public = done(&self.gpg, &["--batch", "--export", "--", &key], &[]).await?;
        if public.is_empty() {
            bail!("GPG has no key {key}");
        }
        // Signs, but doesn't give keys away or delete them, as the usual one does.
        let socket = done(&self.gpgconf, &["--list-dirs", "agent-extra-socket"], &[]).await?;
        let socket = String::from_utf8(socket)?.trim().to_string();
        // gpgconf doesn't look at the gpg-agent.conf that can move it or turn it off.
        if !Path::new(&socket).exists() {
            bail!("gpg-agent has no extra socket at {socket}");
        }
        create_private_dir(home)?;
        let home_arg = home.to_str().context("that folder isn't valid UTF-8")?;
        // Done with this folder from the start, so that none of the person's own options count.
        done(&self.gpg, &["--homedir", home_arg, "--batch", "--no-autostart", "--import"], &public).await?;
        std::fs::write(home.join("gpg.conf"), "no-autostart\n")?;
        // GnuPG follows this to the real socket.
        std::fs::write(home.join("S.gpg-agent"), format!("%Assuan%\nsocket={socket}\n"))?;
        Ok(true)
    }
}

async fn done(program: &Path, args: &[&str], stdin: &[u8]) -> Result<Vec<u8>> {
    match run(program, args, stdin).await? {
        (0, said) => Ok(said),
        (code, _) => bail!("{} {} failed with {code}", program.display(), args.join(" ")),
    }
}

async fn run(program: &Path, args: &[&str], stdin: &[u8]) -> Result<(i32, Vec<u8>)> {
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    let mut child = command.spawn().with_context(|| format!("can't run {}", program.display()))?;
    if let Some(mut pipe) = child.stdin.take() {
        // One that doesn't read it may be gone already.
        let _ = pipe.write_all(stdin).await;
    }
    let out = tokio::time::timeout(LIMIT, child.wait_with_output()).await;
    let out = out.with_context(|| format!("{} didn't answer", program.display()))??;
    Ok((out.status.code().unwrap_or(-1), out.stdout))
}
