//! Agents in Termic, through its command line.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use super::{AgentRunner, Found, McpAccess, Place, StartSpec, WaitOutcome};
use crate::model::{AgentRef, Provider};
use crate::store::{create_private_dir, write_private};
use crate::text::plain;

/// Termic's documented exit codes.
const NEEDS_INPUT: i32 = 3;
const NOT_RUNNING: i32 = 4;
const TIMED_OUT: i32 = 7;

/// How long any command but `wait` may take. Making a worktree can run a project's setup.
const COMMAND_LIMIT: Duration = Duration::from_secs(300);

pub struct TermicRunner {
    command: PathBuf,
    /// A private folder for the files that carry tokens to agents.
    tokens: PathBuf,
    env: Vec<(OsString, OsString)>,
}

struct Answer {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Answer {
    fn error(&self, verb: &str) -> anyhow::Error {
        let said = self.stderr.trim();
        if self.code == NOT_RUNNING {
            return anyhow!("Termic is not running. Open it and try again ({said})");
        }
        anyhow!("termic {verb} failed: {said}")
    }
}

impl TermicRunner {
    pub fn new(command: impl Into<PathBuf>, tokens: impl Into<PathBuf>) -> TermicRunner {
        TermicRunner { command: command.into(), tokens: tokens.into(), env: vec![] }
    }

    pub fn with_env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> TermicRunner {
        self.env.push((key.as_ref().into(), value.as_ref().into()));
        self
    }

    async fn run(&self, dir: Option<&Path>, args: &[String], stdin: Option<&str>, limit: Duration) -> Result<Answer> {
        let mut command = Command::new(&self.command);
        command
            .args(args)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            // The coordinator may itself run in a Termic tab. Its agents aren't that tab's.
            .env_remove("TERMIC_TASK_ID")
            .env_remove("TERMIC_TASK")
            .env_remove("TERMIC_TAB_ID")
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = dir {
            command.current_dir(dir);
        }
        let mut child = command
            .spawn()
            .with_context(|| format!("can't run {}. Is Termic's command line installed?", self.command.display()))?;
        if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
            // A command that fails early closes its input. What it says matters more than that.
            let _ = pipe.write_all(text.as_bytes()).await;
        }
        let out = tokio::time::timeout(limit, child.wait_with_output())
            .await
            .with_context(|| format!("termic {} didn't answer", args[0]))??;
        Ok(Answer {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into(),
            stderr: String::from_utf8_lossy(&out.stderr).into(),
        })
    }

    /// Termic's id for the project in this folder.
    async fn project(&self, repo: &Path) -> Result<String> {
        let answer = self.check(None, &strings(&["project", "list", "--json"]), None).await?;
        let here = |p: &&Value| {
            let root = p["root_path"].as_str().map(Path::new);
            root.is_some_and(|r| r == repo || r.canonicalize().is_ok_and(|r| r == repo))
        };
        let project = answer["projects"].as_array().into_iter().flatten().find(here);
        let id = project.and_then(|p| p["id"].as_str());
        Ok(id.with_context(|| format!("Termic has no project for {}", repo.display()))?.into())
    }

    async fn check(&self, dir: Option<&Path>, args: &[String], stdin: Option<&str>) -> Result<Value> {
        let a = self.run(dir, args, stdin, COMMAND_LIMIT).await?;
        if a.code != 0 {
            return Err(a.error(&args[0]));
        }
        serde_json::from_str(&a.stdout).with_context(|| format!("termic {} answered something unexpected", args[0]))
    }
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

/// `termic new` for this agent. The prompt goes in on standard input and the token in a file, so
/// neither shows in the process list.
pub fn new_args(spec: &StartSpec, tokens: &Path) -> Vec<String> {
    let mut args = strings(&["new", &spec.name, "--agent", agent_id(spec.provider), "--json", "--no-group", "-p", "-"]);
    match &spec.place {
        Place::NewWorktree { base } => args.extend(strings(&["--worktree", "--base", base])),
        Place::Existing { path } => args.extend(["--from".into(), path.to_string_lossy().into()]),
        Place::MainCheckout => args.push("--main".into()),
    }
    // Said either way, because a project can have a default of its own.
    args.extend(strings(&["--sandbox", if spec.sandboxed { "enforce" } else { "off" }]));
    if spec.yolo {
        args.push("--yolo".into());
    }
    if let Some(mcp) = &spec.mcp {
        let file = token_file(tokens, &spec.name);
        match spec.provider {
            Provider::Codex => {
                let url = toml::Value::String(mcp.url.clone());
                let helper = toml::Value::String(format!("cat {}", shell_quote(&file.to_string_lossy())));
                for setting in [format!("url={url}"), format!("http_headers_helper={helper}")] {
                    args.extend(["--arg=-c".into(), format!("--arg=mcp_servers.coordinator.{setting}")]);
                }
            }
            _ => args.push(format!("--arg=--mcp-config={}", file.display())),
        }
    }
    args
}

/// What Termic calls this provider's agent.
fn agent_id(provider: Provider) -> &'static str {
    match provider {
        Provider::Antigravity => "agy",
        other => other.slug(),
    }
}

fn token_file(tokens: &Path, name: &str) -> PathBuf {
    tokens.join(format!("{name}.json"))
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Codex reads only the headers from the file. Claude Code reads the whole server from it.
fn write_token_file(tokens: &Path, mcp: &McpAccess, spec: &StartSpec) -> Result<()> {
    let headers = json!({"Authorization": format!("Bearer {}", mcp.token)});
    let content = match spec.provider {
        Provider::Codex => headers,
        _ => json!({"mcpServers": {"coordinator": {"type": "http", "url": mcp.url, "headers": headers}}}),
    };
    create_private_dir(tokens)?;
    write_private(&token_file(tokens, &spec.name), content.to_string().as_bytes())
}

fn agent_ref(task: &Value) -> Result<AgentRef> {
    let field = |name: &str| {
        task[name].as_str().map(str::to_string).with_context(|| format!("termic left out the task's {name}"))
    };
    Ok(AgentRef { id: field("id")?, name: field("name")?, path: field("path")?.into() })
}

#[async_trait]
impl AgentRunner for TermicRunner {
    async fn start(&self, spec: &StartSpec) -> Result<AgentRef> {
        if let Some(mcp) = &spec.mcp {
            write_token_file(&self.tokens, mcp, spec)?;
        }
        let mut args = new_args(spec, &self.tokens);
        if let Place::Existing { .. } = spec.place {
            args.extend(["--project".into(), self.project(&spec.repo).await?]);
        }
        let answer = self.check(Some(&spec.repo), &args, Some(&plain(&spec.prompt))).await?;
        let agent = agent_ref(&answer["task"])?;
        if spec.sandboxed && self.isolates() {
            let status = self.check(None, &strings(&["status", &agent.id, "--json"]), None).await?;
            if status["task"]["sandbox"] != "enforce" {
                self.stop(&agent).await?;
                bail!(
                    "Termic didn't use its own sandbox. If this project runs in Docker by default, turn that off in \
                     the project's settings in Termic"
                );
            }
        }
        Ok(agent)
    }

    async fn find(&self, agent: &str) -> Result<Option<Found>> {
        let answer = self.check(None, &strings(&["list", "--json"]), None).await?;
        let tasks = answer["tasks"].as_array().context("termic list left out the tasks")?;
        let found = ["id", "name"].iter().find_map(|field| tasks.iter().find(|t| t[field] == agent));
        let Some(task) = found else { return Ok(None) };
        Ok(Some(Found { agent: agent_ref(task)?, open: task["work_state"] != "inactive" }))
    }

    async fn send(&self, agent: &str, text: &str) -> Result<()> {
        ensure!(!text.trim().is_empty(), "there is nothing to send");
        let text = &plain(text);
        let send = async |how: &str| {
            self.run(None, &strings(&["send", agent, how, "--json", "-p", "-"]), Some(text), COMMAND_LIMIT).await
        };
        let mut a = send("--queue").await?;
        if a.code != 0 && a.code != NOT_RUNNING {
            // Nothing runs in the tab any more: bring the conversation back.
            let resumed = send("--resume").await?;
            if resumed.code == 0 {
                a = resumed;
            }
        }
        if a.code == 0 { Ok(()) } else { Err(a.error("send")) }
    }

    async fn wait(&self, agent: &str, limit: Duration) -> Result<WaitOutcome> {
        let args = strings(&["wait", agent, "--json", "--timeout", &format!("{}s", limit.as_secs().max(1))]);
        let a = self.run(None, &args, None, limit + Duration::from_secs(30)).await?;
        match a.code {
            0 => Ok(WaitOutcome::Stopped),
            NEEDS_INPUT => Ok(WaitOutcome::NeedsInput),
            TIMED_OUT => Ok(WaitOutcome::Running),
            _ => bail!(a.error("wait")),
        }
    }

    async fn stop(&self, agent: &AgentRef) -> Result<()> {
        // First, because an agent without its token can do nothing more here.
        let _ = std::fs::remove_file(token_file(&self.tokens, &agent.name));
        self.check(None, &strings(&["archive", &agent.id, "--yes", "--json"]), None).await.map(drop)
    }

    fn isolates(&self) -> bool {
        // Termic's sandbox is Seatbelt.
        cfg!(target_os = "macos")
    }
}
