//! Agents in Termic, through its command line.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};

use super::{AgentRunner, Defaults, Found, McpAccess, PanelEnd, Place, Press, Sandbox, StartSpec, WaitOutcome};
use crate::git;
use crate::keys::Keys;
use crate::model::{AgentRef, Provider};
use crate::panel::Panel;
use crate::store::{create_private_dir, move_dir, write_private};
use crate::text::plain;

/// Termic's documented exit codes.
/// Also what a version without the command answers.
const USAGE: i32 = 2;
const NEEDS_INPUT: i32 = 3;
const NOT_RUNNING: i32 = 4;
const TIMED_OUT: i32 = 7;
const NOT_DELIVERED: i32 = 9;

/// How long any command but `wait` may take. Making a worktree can run a project's setup.
const COMMAND_LIMIT: Duration = Duration::from_secs(300);
/// How long a panel may take to end.
const LET_GO: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct TermicRunner {
    command: PathBuf,
    /// A private folder for the files that carry tokens to agents.
    tokens: PathBuf,
    env: Vec<(OsString, OsString)>,
    keys: Keys,
    /// Set once this Termic is known to. One that doesn't may be updated meanwhile.
    sees_questions: OnceLock<()>,
}

struct Answer {
    code: i32,
    stdout: String,
    stderr: String,
}

impl From<Output> for Answer {
    fn from(out: Output) -> Answer {
        Answer {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into(),
            stderr: String::from_utf8_lossy(&out.stderr).into(),
        }
    }
}

/// In the help of `termic send` since it looks at the screen before it types.
const SEES_MENUS: &str = "menu on the agent's screen";

/// What `termic panel` prints.
#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum PanelEvent {
    Press(Press),
    Error {
        message: String,
    },
    #[serde(other)]
    Other,
}

impl Answer {
    fn error(&self, verb: &str) -> anyhow::Error {
        let said = self.stderr.trim();
        if self.code == NOT_RUNNING {
            return anyhow!("Termic is not running. Open it and try again ({said})");
        }
        if self.code == NOT_DELIVERED {
            return anyhow!("Termic lost a message before it was typed");
        }
        anyhow!("termic {verb} failed: {said}")
    }
}

impl TermicRunner {
    pub fn new(command: impl Into<PathBuf>, tokens: impl Into<PathBuf>) -> TermicRunner {
        TermicRunner {
            command: command.into(),
            tokens: tokens.into(),
            env: vec![],
            keys: Keys::default(),
            sees_questions: OnceLock::new(),
        }
    }

    pub fn with_env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> TermicRunner {
        self.env.push((key.as_ref().into(), value.as_ref().into()));
        self
    }

    fn launch(&self, dir: Option<&Path>, args: &[String], stdin: Stdio) -> Result<Child> {
        let mut command = Command::new(&self.command);
        command
            .args(args)
            // The person may have quit it on purpose.
            .arg("--no-launch")
            // The coordinator may itself run in a Termic tab. Its agents aren't that tab's.
            .env_remove("TERMIC_TASK_ID")
            .env_remove("TERMIC_TASK")
            .env_remove("TERMIC_TAB_ID")
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = dir {
            command.current_dir(dir);
        }
        command
            .spawn()
            .with_context(|| format!("can't run {}. Is Termic's command line installed?", self.command.display()))
    }

    async fn spawn(&self, dir: Option<&Path>, args: &[String], stdin: Option<&str>) -> Result<Child> {
        let mut child = self.launch(dir, args, if stdin.is_some() { Stdio::piped() } else { Stdio::null() })?;
        if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
            // A command that fails early closes its input. What it says matters more than that.
            let _ = pipe.write_all(text.as_bytes()).await;
        }
        Ok(child)
    }

    async fn run(&self, dir: Option<&Path>, args: &[String], stdin: Option<&str>, limit: Duration) -> Result<Answer> {
        let child = self.spawn(dir, args, stdin).await?;
        let out = tokio::time::timeout(limit, child.wait_with_output())
            .await
            .with_context(|| format!("termic {} didn't answer", args[0]))??;
        Ok(out.into())
    }

    /// Runs `termic send` until the message was typed. Termic would go on until the agent's answer to
    /// it is complete.
    async fn type_in(&self, args: &[String], text: &str) -> Result<Answer> {
        let mut child = self.spawn(None, args, Some(text)).await?;
        let mut events = BufReader::new(child.stdout.take().context("no output")?).lines();
        while let Some(line) = events.next_line().await? {
            if serde_json::from_str::<Value>(&line).is_ok_and(|e| e["event"] == "prompt_delivered") {
                return Ok(Answer { code: 0, stdout: line, stderr: String::new() });
            }
        }
        let mut stderr = String::new();
        child.stderr.take().context("no output")?.read_to_string(&mut stderr).await?;
        Ok(Answer { code: child.wait().await?.code().unwrap_or(-1), stdout: String::new(), stderr })
    }

    async fn status(&self, agent: &str) -> Result<Value> {
        let mut answer = self.check(None, &strings(&["status", agent, "--json"]), None).await?;
        Ok(answer["task"].take())
    }

    /// Whether the help of this command says so, noted in `known`.
    async fn help_says(&self, verb: &str, what: &str, known: &OnceLock<()>) -> bool {
        if known.get().is_none() {
            let help = self.run(None, &strings(&[verb, "--help"]), None, COMMAND_LIMIT).await;
            let says = |a: Answer| a.stdout.split_whitespace().collect::<Vec<_>>().join(" ").contains(what);
            if !help.is_ok_and(says) {
                return false;
            }
        }
        known.get_or_init(|| ());
        true
    }

    /// Writes the file that an agent reads its token from, and returns where that is.
    async fn give_token(&self, spec: &StartSpec) -> Result<PathBuf> {
        let Some(mcp) = &spec.mcp else { return Ok(PathBuf::new()) };
        let file = token_place(spec).await?;
        write_token_file(&file, &token_link(&self.tokens, &spec.name), mcp, spec)?;
        Ok(file)
    }

    /// Gives an agent in the sandbox what it needs to sign commits as the person does, beside its token.
    async fn give_signing_home(&self, spec: &StartSpec) -> Option<PathBuf> {
        // Without a sandbox it has the person's own, and a reviewer commits nothing.
        if !self.isolates() || spec.sandbox != Sandbox::Files {
            return None;
        }
        self.keys.wake(&spec.repo).await;
        let made = async {
            // Out of reach of agents, so that none has a file here lead somewhere else meanwhile.
            let stage = self.tokens.join(format!("{}.gpg", spec.name));
            let _ = std::fs::remove_dir_all(&stage);
            if !self.keys.make_home(&spec.repo, &stage).await? {
                return Ok(None);
            }
            let home = signing_home(&token_place(spec).await?);
            remove_signing_home(&home);
            move_dir(&stage, &home)?;
            anyhow::Ok(Some(home))
        };
        made.await.unwrap_or_else(|e| {
            tracing::warn!("{} can't sign commits: {e:#}", spec.name);
            None
        })
    }

    /// Termic's id for the project in this folder. A new one gets there with its lead.
    async fn project(&self, repo: &Path) -> Result<String> {
        let answer = self.check(None, &strings(&["project", "list", "--json"]), None).await?;
        let here = |p: &&Value| {
            let root = p["root_path"].as_str().map(Path::new);
            root.is_some_and(|r| r == repo || r.canonicalize().is_ok_and(|r| r == repo))
        };
        let known = answer["projects"].as_array().into_iter().flatten().find(here).cloned();
        let project = match known {
            Some(project) => project,
            None => {
                let args = ["project".into(), "add".into(), repo.to_string_lossy().into(), "--json".into()];
                self.check(None, &args, None).await?["project"].take()
            }
        };
        let id = project["id"].as_str();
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
/// neither shows in the process list. `developer_dir` is where the sandbox finds git and other tools.
/// `gnupg` is the GnuPG home it signs commits with there.
pub fn new_args(spec: &StartSpec, token: &Path, developer_dir: Option<&Path>, gnupg: Option<&Path>) -> Vec<String> {
    let mut args = strings(&["new", &spec.name, "--agent", agent_id(spec.provider), "--json", "-p", "-"]);
    if spec.beside.is_none() {
        args.push("--no-group".into());
    }
    match &spec.place {
        Place::NewWorktree { base } => args.extend(strings(&["--worktree", "--base", base])),
        Place::Existing { path } => args.extend(["--from".into(), path.to_string_lossy().into()]),
        Place::MainCheckout => args.push("--main".into()),
    }
    // Said either way, because a project can have a default of its own.
    args.extend(strings(&["--sandbox", mode(spec.sandbox)]));
    let caged = matches!(spec.sandbox, Sandbox::Files | Sandbox::Full);
    if spec.yolo {
        args.push("--yolo".into());
    } else if !caged && spec.provider == Provider::Codex {
        // The others begin in their own Auto mode, unless the person set something else there.
        args.extend(strings(&["--arg=-c", "--arg=approvals_reviewer=\"auto_review\""]));
    }
    if let Some(mcp) = &spec.mcp {
        match spec.provider {
            Provider::Codex => {
                let url = toml::Value::String(mcp.url.clone());
                let helper = toml::Value::String(format!("cat {}", shell_quote(&token.to_string_lossy())));
                let free = "default_tools_approval_mode=\"approve\"".to_string();
                for setting in [format!("url={url}"), format!("http_headers_helper={helper}"), free] {
                    args.extend(["--arg=-c".into(), format!("--arg=mcp_servers.coordinator.{setting}")]);
                }
            }
            _ => args.push(format!("--arg=--mcp-config={}", token.display())),
        }
    }
    let variables = [("DEVELOPER_DIR", developer_dir), ("GNUPGHOME", gnupg)];
    let set: Vec<_> = variables.iter().filter_map(|(key, dir)| Some((*key, (*dir)?.to_string_lossy()))).collect();
    match spec.provider {
        Provider::Claude => {
            let mut settings = Map::new();
            if !set.is_empty() {
                let env: Map<_, _> = set.iter().map(|(key, dir)| (key.to_string(), json!(dir))).collect();
                settings.insert("env".into(), env.into());
            }
            let mut permissions = Map::new();
            if spec.mcp.is_some() {
                // The coordinator asks the person itself where that is needed.
                permissions.insert("allow".into(), json!(["mcp__coordinator__*"]));
            }
            if !spec.edits {
                permissions.insert("deny".into(), json!(["Edit", "Write", "NotebookEdit"]));
                // Without it the lead still works, and only its instructions keep it from more.
                if let Ok(coord) = std::env::current_exe() {
                    let hook = json!({"type": "command", "command": format!("{} hook", shell_quote(&coord.to_string_lossy()))});
                    let hooks = json!({
                        "UserPromptSubmit": [{"hooks": [hook]}],
                        "PreToolUse": [{"matcher": "Bash", "hooks": [hook]}],
                    });
                    settings.insert("hooks".into(), hooks);
                }
            }
            if !permissions.is_empty() {
                settings.insert("permissions".into(), permissions.into());
            }
            if !settings.is_empty() {
                args.push(format!("--arg=--settings={}", Value::from(settings)));
            }
        }
        Provider::Codex => {
            for (key, dir) in set {
                let dir = toml::Value::String(dir.into());
                args.extend(["--arg=-c".into(), format!("--arg=shell_environment_policy.set.{key}={dir}")]);
            }
        }
        _ => {}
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

/// Which providers `termic agents` has enabled and installed. Termic looks for programs only when it
/// starts, so one that it misses may be there by now, and `installed` looks once more.
pub fn available_agents(answer: &Value, installed: impl Fn(&str) -> bool) -> Vec<Provider> {
    let agents = || answer["agents"].as_array().into_iter().flatten();
    let there = |p: &Provider| {
        agents().any(|a| {
            a["id"] == agent_id(*p) && a["enabled"] == true && (a["usable"] == true || installed(agent_id(*p)))
        })
    };
    Provider::ALL.into_iter().filter(there).collect()
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

fn mode(sandbox: Sandbox) -> &'static str {
    match sandbox {
        Sandbox::Off => "off",
        Sandbox::Watched => "monitor",
        Sandbox::Files => "enforce-fs",
        Sandbox::Full => "enforce",
    }
}

/// The command line tools. Termic's sandbox lets agents read these and not Xcode, so with Xcode
/// selected even git fails there.
fn developer_dir() -> Option<&'static Path> {
    let dir = Path::new("/Library/Developer/CommandLineTools");
    dir.join("usr/bin/git").exists().then_some(dir)
}

/// Where an agent's sandbox lets it read its token. A coder can read the repository's `.git`, and
/// nothing else of the main checkout, so a lead's token is safe from coders beside it.
async fn token_place(spec: &StartSpec) -> Result<PathBuf> {
    let dir = match spec.place {
        Place::MainCheckout => spec.repo.join(".coord"),
        _ => git::common_dir(&spec.repo).await?.join("coord"),
    };
    // An agent, or a commit, could have it lead to where others can read.
    ensure!(!dir.is_symlink(), "{} is a link. Remove it, because tokens go there", dir.display());
    create_private_dir(&dir)?;
    if spec.place == Place::MainCheckout {
        // Git never sees this folder, and the repository's own .gitignore stays as it is.
        write_private(&dir.join(".gitignore"), b"*\n")?;
    }
    Ok(dir.join(format!("{}.json", spec.name)))
}

/// Links to an agent's token, so that it is found again when the agent stops.
fn token_link(tokens: &Path, name: &str) -> PathBuf {
    tokens.join(format!("{name}.json"))
}

/// The GnuPG home of the agent with this token.
fn signing_home(token: &Path) -> PathBuf {
    token.with_extension("gpg")
}

fn remove_signing_home(home: &Path) {
    let _ = std::fs::remove_dir_all(home);
    // An agent may have put something else there.
    let _ = std::fs::remove_file(home);
}

/// Takes an agent's token away, and what it signs with.
fn remove_token(link: &Path) {
    if let Ok(file) = std::fs::read_link(link) {
        remove_signing_home(&signing_home(&file));
        let _ = std::fs::remove_file(file);
    }
    let _ = std::fs::remove_file(link);
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Codex reads only the headers from the file. Claude Code reads the whole server from it.
fn write_token_file(file: &Path, link: &Path, mcp: &McpAccess, spec: &StartSpec) -> Result<()> {
    let headers = json!({"Authorization": format!("Bearer {}", mcp.token)});
    let content = match spec.provider {
        Provider::Codex => headers,
        _ => json!({"mcpServers": {"coordinator": {"type": "http", "url": mcp.url, "headers": headers}}}),
    };
    remove_token(link);
    for path in [file, link] {
        create_private_dir(path.parent().context("no folder for the token")?)?;
    }
    // First, or a crash in between would leave a token that nothing takes away.
    std::os::unix::fs::symlink(file, link)?;
    write_private(file, content.to_string().as_bytes())
}

/// The tabs of a task in which an agent's program runs.
fn running(task: &Value) -> impl Iterator<Item = &Value> {
    let tabs = task["tabs"].as_array().into_iter().flatten();
    tabs.filter(|t| t["kind"] == "agent" && t["live"] == true)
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
        let token = self.give_token(spec).await?;
        let gnupg = self.give_signing_home(spec).await;
        let mut args = new_args(spec, &token, developer_dir(), gnupg.as_deref());
        if let Place::Existing { .. } = spec.place {
            args.extend(["--project".into(), self.project(&spec.repo).await?]);
        }
        // Termic lists a new task with the one it was started from.
        let from = match &spec.beside {
            Some(id) => &self.clone().with_env("TERMIC_TASK_ID", id),
            None => self,
        };
        let answer = from.check(Some(&spec.repo), &args, Some(&plain(&spec.prompt))).await?;
        agent_ref(&answer["task"])
    }

    async fn restore(&self, agent: &AgentRef, spec: &StartSpec) -> Result<Option<AgentRef>> {
        // First, because it may run as soon as it is back. It looks for them where they were.
        self.give_token(spec).await?;
        // The sandbox that counts is the one it was started in. Without one, it takes no notice of this.
        self.give_signing_home(&StartSpec { sandbox: Sandbox::Files, ..spec.clone() }).await;
        if self.find(&agent.id).await?.is_none() {
            // The setup script would run outside the sandbox, on a branch that the agent wrote.
            let restore = strings(&["restore", &agent.id, "--no-setup", "--json"]);
            let a = self.run(None, &restore, None, COMMAND_LIMIT).await?;
            match a.code {
                0 => {}
                NOT_RUNNING => return Err(a.error("restore")),
                _ => {
                    tracing::warn!("{} can't be brought back: {}", agent.name, a.stderr.trim());
                    return Ok(None);
                }
            }
        }
        let found = self.find(&agent.id).await?.context("Termic brought it back and doesn't have it")?;
        // Its token goes by the name it was started with.
        Ok(Some(AgentRef { name: spec.name.clone(), ..found.agent }))
    }

    async fn defaults(&self, repo: &Path) -> Result<Defaults> {
        let args = strings(&["project", "defaults", &self.project(repo).await?, "--json"]);
        let a = self.run(None, &args, None, COMMAND_LIMIT).await?;
        // One that can't say starts them in its sandbox, as before it could.
        if a.code == USAGE {
            return Ok(Defaults { sandbox: Sandbox::Full, yolo: false });
        }
        ensure!(a.code == 0, a.error("project defaults"));
        let said: Value = serde_json::from_str(&a.stdout)?;
        let sandbox = match said["sandbox"].as_str() {
            Some("off") => Sandbox::Off,
            Some("monitor") => Sandbox::Watched,
            Some("enforce-fs") => Sandbox::Files,
            _ => Sandbox::Full,
        };
        Ok(Defaults { sandbox, yolo: said["yolo"] == true })
    }

    async fn open_keys(&self, repo: &Path) {
        if self.isolates() {
            self.keys.wake(repo).await;
        }
    }

    async fn find(&self, agent: &str) -> Result<Option<Found>> {
        let task = match self.status(agent).await {
            Ok(task) => task,
            // Whether it is gone, or something else went wrong. The list takes Termic much longer.
            Err(_) => {
                let answer = self.check(None, &strings(&["list", "--json"]), None).await?;
                let tasks = answer["tasks"].as_array().context("termic list left out the tasks")?;
                let found = ["id", "name"].iter().find_map(|field| tasks.iter().find(|t| t[field] == agent));
                let Some(found) = found else { return Ok(None) };
                self.status(&agent_ref(found)?.id).await?
            }
        };
        // A program that ended leaves its tab open. Without the tabs, Termic doesn't know yet.
        let open = task["work_state"] != "inactive" && (task["tabs"].is_null() || running(&task).next().is_some());
        Ok(Some(Found { agent: agent_ref(&task)?, open }))
    }

    async fn send(&self, agent: &str, text: &str, reopen: bool) -> Result<bool> {
        ensure!(!text.trim().is_empty(), "there is nothing to send");
        let text = &plain(text);
        let task = self.status(agent).await?;
        if running(&task).any(|tab| tab["state"] == "waiting") {
            return Ok(false);
        }
        // Only an agent whose tab has a state can be followed until the message was typed.
        let follow = running(&task).all(|tab| !tab["state"].is_null());
        let send = async |how: &str| {
            let mut args = strings(&["send", agent, how, "-p", "-", "--output-format", "stream-json"]);
            args.extend(follow.then(|| "--wait".into()));
            self.type_in(&args, text).await
        };
        let mut a = send("--queue").await?;
        if ![0, NEEDS_INPUT, NOT_RUNNING, NOT_DELIVERED].contains(&a.code) && reopen && running(&task).next().is_none()
        {
            let resumed = send("--resume").await?;
            if resumed.code == 0 {
                a = resumed;
            }
        }
        match a.code {
            // The agent stopped at a prompt meanwhile. Termic keeps the message until the person answers.
            0 | NEEDS_INPUT => Ok(true),
            _ => Err(a.error("send")),
        }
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

    async fn stop(&self, agent: &AgentRef) -> Result<Option<AgentRef>> {
        // First, because an agent without its token can do nothing more here.
        remove_token(&token_link(&self.tokens, &agent.name));
        let Some(found) = self.find(&agent.id).await? else { return Ok(None) };
        self.check(None, &strings(&["stop", &found.agent.id, "--json"]), None).await?;
        Ok(Some(found.agent))
    }

    async fn remove(&self, agent: &AgentRef) -> Result<()> {
        self.check(None, &strings(&["archive", &agent.id, "--yes", "--json"]), None).await.map(drop)
    }

    async fn show(&self, agent: &str) -> Result<()> {
        self.check(None, &strings(&["open", agent, "--json"]), None).await.map(drop)
    }

    async fn panel(
        &self,
        beside: &str,
        mut lists: watch::Receiver<Panel>,
        presses: mpsc::Sender<Press>,
    ) -> Result<PanelEnd> {
        let mut child = self.launch(None, &strings(&["panel", beside]), Stdio::piped())?;
        let (Some(mut pipe), Some(out)) = (child.stdin.take(), child.stdout.take()) else { bail!("no pipes") };
        let mut events = BufReader::new(out).lines();
        lists.mark_changed();
        loop {
            tokio::select! {
                changed = lists.changed() => {
                    if changed.is_err() {
                        // It ends by itself, once it has passed on the last list.
                        drop(pipe);
                        let _ = tokio::time::timeout(LET_GO, child.wait()).await;
                        return Ok(PanelEnd::LetGo);
                    }
                    let list = serde_json::to_string(&*lists.borrow_and_update())? + "\n";
                    // When it has ended, what it said comes next.
                    let _ = pipe.write_all(list.as_bytes()).await;
                }
                line = events.next_line() => match line? {
                    Some(line) => match serde_json::from_str(&line) {
                        Ok(PanelEvent::Press(press)) => presses.send(press).await?,
                        Ok(PanelEvent::Error { message }) => tracing::warn!("Termic didn't take the panel: {message}"),
                        Ok(PanelEvent::Other) => {}
                        Err(e) => tracing::warn!("termic panel said something unexpected: {e}"),
                    },
                    None => break,
                },
            }
        }
        drop(pipe);
        let answer: Answer = child.wait_with_output().await?.into();
        if answer.code == USAGE { Ok(PanelEnd::Unsupported) } else { Err(answer.error("panel")) }
    }

    async fn sees_questions(&self) -> bool {
        self.help_says("send", SEES_MENUS, &self.sees_questions).await
    }

    async fn available(&self) -> Result<Vec<Provider>> {
        Ok(available_agents(&self.check(None, &strings(&["agents", "--json"]), None).await?, on_path))
    }

    async fn is_sandboxed(&self, agent: &AgentRef, sandbox: Sandbox) -> Result<bool> {
        Ok(!self.isolates() || self.status(&agent.id).await?["sandbox"] == mode(sandbox))
    }

    fn isolates(&self) -> bool {
        // Termic's sandbox is Seatbelt.
        cfg!(target_os = "macos")
    }
}
