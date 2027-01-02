//! The whole program running: the real `coord` binary, a real local Board, a real repository, and
//! the stand-in for Termic. The test plays the lead, the coders and the reviewers.
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, ElicitRequestParams, ElicitResult, ElicitationAction,
    Implementation, ProtocolVersion,
};
use rmcp::service::{RequestContext, RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientHandler, ClientLifecycleMode, ClientServiceExt, ErrorData};
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::support::{Board, commit, eventually, fake_termic, free_port, git, repo, signal};

/// How the person at the lead's chat answers when the program asks.
#[derive(Clone, Copy, PartialEq)]
pub enum Person {
    Approves,
    Declines,
    /// The chat can't show questions at all.
    CannotBeAsked,
}

/// Which way of asking the client speaks.
#[derive(Clone, Copy)]
pub enum Protocol {
    Current,
    Legacy,
}

#[derive(Clone)]
pub struct Chat {
    pub person: Arc<Mutex<Person>>,
    pub asked: Arc<Mutex<Vec<String>>>,
}

impl ClientHandler for Chat {
    fn get_info(&self) -> ClientConfig {
        let caps = match *self.person.lock().unwrap() {
            Person::CannotBeAsked => ClientCapabilities::default(),
            _ => ClientCapabilities::builder().enable_elicitation().build(),
        };
        ClientConfig::new(caps, Implementation::new("test-chat", "1"))
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        if let ElicitRequestParams::FormElicitationParams { message, requested_schema, .. } = request {
            let schema = serde_json::to_value(requested_schema).unwrap();
            assert_eq!(schema["properties"]["decision"]["enum"][0], "reject", "a stray Enter approves nothing");
            self.asked.lock().unwrap().push(message);
        }
        Ok(match *self.person.lock().unwrap() {
            Person::Approves => {
                ElicitResult::new(ElicitationAction::Accept).with_content(json!({"decision": "approve"}))
            }
            _ => ElicitResult::new(ElicitationAction::Decline),
        })
    }
}

pub struct Client {
    service: RunningService<RoleClient, Chat>,
    pub chat: Chat,
}

impl Client {
    pub async fn connect(url: &str, token: &str, person: Person, protocol: Protocol) -> anyhow::Result<Client> {
        let chat = Chat { person: Arc::new(Mutex::new(person)), asked: Arc::default() };
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
        );
        let lifecycle = match protocol {
            Protocol::Current => {
                ClientLifecycleMode::Discover { preferred_versions: vec![ProtocolVersion::V_2026_07_28] }
            }
            Protocol::Legacy => ClientLifecycleMode::Initialize,
        };
        let service = chat.clone().serve_with_lifecycle(transport, lifecycle).await?;
        Ok(Client { service, chat })
    }

    pub async fn tools(&self) -> Vec<String> {
        let mut names: Vec<_> =
            self.service.list_all_tools().await.unwrap().into_iter().map(|t| t.name.to_string()).collect();
        names.sort();
        names
    }

    /// Calls a tool: `Ok` with its text, or `Err` with the reason it refused.
    pub async fn call(&self, tool: &str, args: Value) -> Result<String, String> {
        let params = CallToolRequestParams::new(tool.to_string()).with_arguments(args.as_object().unwrap().clone());
        let result = self.service.call_tool(params).await.map_err(|e| e.to_string())?;
        let text: Vec<_> = result.content.iter().filter_map(|c| c.as_text().map(|t| t.text.clone())).collect();
        if result.is_error == Some(true) { Err(text.join("\n")) } else { Ok(text.join("\n")) }
    }

    pub async fn json(&self, tool: &str, args: Value) -> Value {
        let text = self.call(tool, args).await.unwrap_or_else(|e| panic!("{tool} refused: {e}"));
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("{tool} answered {text}"))
    }
}

pub struct World {
    pub dir: TempDir,
    pub repo: PathBuf,
    pub board: Board,
    pub port: u16,
    daemon: Option<Child>,
}

impl World {
    pub async fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(dir.path());
        let board = Board::start(dir.path());
        let mut w = World { repo, board, port: free_port(), daemon: None, dir };
        std::fs::create_dir_all(w.home()).unwrap();
        std::fs::write(
            w.home().join("config.toml"),
            format!(
                "listen = \"127.0.0.1:{}\"\nreviewer_isolation = \"best-effort\"\nask_before_start = true\n\
                 [board]\nurl = \"{}\"\nstart = false\n\
                 [termic]\ncommand = \"{}\"\n\
                 [timing]\ntick_ms = 40\nwait_secs = 1\nnudge_ms = 150\nmax_nudges = 2\n",
                w.port,
                w.board.url,
                fake_termic().display()
            ),
        )
        .unwrap();
        w.start_daemon().await;
        w
    }

    pub fn home(&self) -> PathBuf {
        self.dir.path().join("coord")
    }

    pub fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_coord"));
        c.env("COORD_HOME", self.home())
            .env("XDG_CONFIG_HOME", &self.board.config_home)
            .env("FAKE_TERMIC_DIR", self.dir.path().join("termic"))
            .stdin(Stdio::null());
        c
    }

    pub fn coord(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    pub fn coord_says(&self, args: &[&str]) -> String {
        String::from_utf8(self.coord(args).stdout).unwrap()
    }

    pub async fn start_daemon(&mut self) {
        // Written once it listens.
        let token = self.home().join("admin.token");
        let _ = std::fs::remove_file(&token);
        let log = std::fs::File::options().create(true).append(true).open(self.dir.path().join("coord.log")).unwrap();
        self.daemon = Some(self.command().arg("serve").stdout(Stdio::null()).stderr(log).spawn().unwrap());
        eventually("the coordinator", async || token.exists().then_some(())).await;
    }

    /// What the coordinator printed.
    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("coord.log")).unwrap_or_default()
    }

    /// Sends the coordinator a signal, such as `-TERM`.
    pub fn signal(&self, name: &str) {
        assert!(signal(name, &self.daemon.as_ref().unwrap().id().to_string()));
    }

    pub fn has_ended(&mut self) -> bool {
        self.daemon.as_mut().unwrap().try_wait().unwrap().is_some()
    }

    fn admin_token(&self) -> String {
        std::fs::read_to_string(self.home().join("admin.token")).unwrap().trim().into()
    }

    /// The questions that wait for the person, as the terminal gets them.
    pub async fn questions(&self) -> Value {
        let url = format!("http://127.0.0.1:{}/admin/approvals", self.port);
        let answer = reqwest::Client::new().get(url).bearer_auth(self.admin_token()).send().await.unwrap();
        serde_json::from_str(&answer.text().await.unwrap()).unwrap()
    }

    /// The person's yes in a terminal to a question as they read it, sent with this token or their own.
    /// Returns the status.
    pub async fn approve(&self, question: &Value, token: Option<&str>) -> u16 {
        let url = format!("http://127.0.0.1:{}/admin/approvals/{}", self.port, question["id"]);
        let answer = json!({"approve": true, "nonce": question["nonce"]});
        let own = self.admin_token();
        let request = reqwest::Client::new().post(url).bearer_auth(token.unwrap_or(&own)).json(&answer);
        request.send().await.unwrap().status().as_u16()
    }

    /// Puts a line in the settings, in place of one for the same key, and starts the coordinator again.
    pub async fn set(&mut self, line: &str) {
        self.kill_daemon();
        let file = self.home().join("config.toml");
        let config = std::fs::read_to_string(&file).unwrap();
        let key = line.split(' ').next().unwrap();
        let config = match config.lines().find(|l| l.starts_with(key)) {
            Some(old) => config.replace(old, line),
            None => format!("{line}\n{config}"),
        };
        std::fs::write(&file, config).unwrap();
        self.start_daemon().await;
    }

    /// Turns something on that the stand-in for Termic can do, until the file is removed.
    pub fn termic_has(&self, what: &str) -> PathBuf {
        let file = self.dir.path().join("termic").join(what);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "").unwrap();
        file
    }

    pub fn kill_daemon(&mut self) {
        if let Some(mut d) = self.daemon.take() {
            let _ = d.kill();
            let _ = d.wait();
        }
    }

    pub async fn lead(&self, person: Person, protocol: Protocol) -> Client {
        let out = self.coord(&["lead", "--repo", self.repo.to_str().unwrap()]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        self.connect(&self.agent("coord-lead").await, person, protocol).await
    }

    /// Connects the way the agent itself would: with the config file it was started with.
    pub async fn connect(&self, agent: &Agent, person: Person, protocol: Protocol) -> Client {
        let (url, token) = agent.mcp();
        Client::connect(&url, &token, person, protocol).await.unwrap()
    }

    /// Waits for an agent that the coordinator knows. Termic has it a moment earlier.
    pub async fn noted(&self, prefix: &str) -> Agent {
        let a = self.agent(prefix).await;
        eventually("the coordinator to know it", async || {
            self.saved()["features"].to_string().contains(a.info["id"].as_str().unwrap()).then_some(())
        })
        .await;
        a
    }

    pub async fn coder(&self, name: &str) -> (Agent, Client) {
        let a = self.noted(name).await;
        let c = self.connect(&a, Person::CannotBeAsked, Protocol::Current).await;
        (a, c)
    }

    /// Every live agent the stand-in for Termic was asked to start.
    pub fn agents(&self) -> Vec<Agent> {
        let root = self.dir.path().join("termic");
        let Ok(files) = std::fs::read_dir(&root) else { return vec![] };
        files
            .filter_map(|f| {
                let path = f.unwrap().path();
                if !path.to_str().unwrap().ends_with(".task.json") {
                    return None;
                }
                let info: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
                (info["archived"] != true).then(|| Agent { root: root.clone(), info })
            })
            .collect()
    }

    /// Waits for the agent whose name starts with `prefix`.
    pub async fn agent(&self, prefix: &str) -> Agent {
        eventually(&format!("agent {prefix}"), async || {
            self.agents().into_iter().find(|a| a.name().starts_with(prefix))
        })
        .await
    }

    pub async fn gone(&self, prefix: &str) {
        eventually(&format!("{prefix} to stop"), async || {
            self.agents().iter().all(|a| !a.name().starts_with(prefix)).then_some(())
        })
        .await
    }

    /// Everything on Board, as text, to look for things that shouldn't be there.
    pub async fn board_text(&self) -> String {
        let saved = std::fs::read_dir(self.board.config_home.join("board/local")).unwrap().next().unwrap().unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(saved.path()).unwrap()).unwrap();
        let get = async |path: &str| {
            reqwest::Client::new()
                .get(format!("{}{path}", self.board.url))
                .bearer_auth(saved["token"].as_str().unwrap())
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        };
        let mut all = get("/tasks?state=all&limit=100").await;
        let channels: Value = serde_json::from_str(&get("/channels?limit=100").await).unwrap();
        for c in channels["channels"].as_array().unwrap() {
            all += &get(&format!("/messages?channel={}&limit=500", c["path"].as_str().unwrap())).await;
        }
        all
    }

    /// What the coordinator saved.
    pub fn saved(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.home().join("state.json")).unwrap()).unwrap()
    }

    pub fn board_client(&self) -> coordinator_mcp::board::Board {
        coordinator_mcp::board::Board::new(&self.board.url, Some(self.board.config_home.clone()))
    }

    /// Waits until Board has a task for this key in this state, and returns its id there.
    pub async fn on_board(&self, key: &str, state: &str) -> String {
        let board = self.board_client();
        eventually(&format!("{key} to be {state} on Board"), async || {
            let id = self.saved()["board_ids"][key].as_str()?.to_string();
            (board.task_state(&id).await.ok()? == state).then_some(id)
        })
        .await
    }

    /// Drafts and approves a plan with these tasks: `(key, needs)`.
    pub async fn started(&self, lead: &Client, tasks: &[(&str, &[&str])]) -> String {
        let tasks: Vec<_> = tasks
            .iter()
            .map(
                |(k, needs)| json!({"key": k, "title": format!("Build {k}"), "instructions": "Do it.", "needs": needs}),
            )
            .collect();
        let plan =
            lead.json("draft_plan", json!({"title": "Retry uploads", "request": "Add retry", "tasks": tasks})).await;
        let id = plan["feature"].as_str().unwrap().to_string();
        lead.call("start_plan", json!({"feature": id})).await.unwrap();
        id
    }

    /// Has the coder commit a change and report it.
    pub async fn report(&self, agent: &Agent, coder: &Client, file: &str, text: &str) -> String {
        let c = commit(&agent.path(), file, text);
        coder.call("report", json!({"status": "done", "summary": format!("Changed {file}")})).await.unwrap();
        c
    }

    /// The same, and then the lead asks everybody for a review.
    pub async fn finish(&self, agent: &Agent, coder: &Client, file: &str, text: &str) -> String {
        let c = self.report(agent, coder, file, text).await;
        let lead = self.connect(&self.agent("coord-lead").await, Person::CannotBeAsked, Protocol::Current).await;
        let features = self.saved()["features"].clone();
        let id = &agent.info["id"];
        for f in features.as_array().unwrap() {
            for t in f["tasks"].as_array().unwrap().iter().filter(|t| t["worker"]["agent"]["id"] == *id) {
                lead.call("start_reviews", json!({"feature": f["id"], "task": t["key"]})).await.unwrap();
            }
        }
        c
    }

    /// Has the reviewers of one round write these reviews and stop.
    pub async fn review(&self, task: &str, round: u32, provider: &str, review: Value) {
        let a = self.agent(&format!("{task}_r{round}-{provider}")).await;
        a.write("REVIEW.json", &review.to_string());
        a.stops();
    }

    pub async fn all_approve(&self, task: &str, round: u32, commit: &str, fixed: &[&str]) {
        for p in ["claude", "codex", "antigravity"] {
            self.review(task, round, p, approve(commit, fixed)).await;
        }
    }

    /// Waits until the round is complete and returns the reviews.
    pub async fn reviews(&self, lead: &Client, feature: &str, task: &str) -> Value {
        let text = eventually("the reviews", async || {
            lead.call("read_reviews", json!({"feature": feature, "task": task})).await.ok()
        })
        .await;
        serde_json::from_str(&text).unwrap()
    }

    pub fn main_has(&self, file: &str) -> bool {
        git(&self.repo, &["ls-tree", "--name-only", "main"]).lines().any(|l| l == file)
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.kill_daemon();
        if std::thread::panicking() {
            eprintln!("{}", std::fs::read_to_string(self.dir.path().join("coord.log")).unwrap_or_default());
        }
    }
}

pub fn approve(commit: &str, fixed: &[&str]) -> Value {
    let previous: Vec<_> = fixed.iter().map(|id| json!({"id": id, "status": "fixed"})).collect();
    json!({"commit": commit, "verdict": "approve", "summary": "Looks right", "findings": [], "previous": previous})
}

pub fn block(commit: &str, title: &str) -> Value {
    json!({"commit": commit, "verdict": "request_changes", "summary": "One bug",
           "findings": [{"severity": "blocking", "file": "a.rs", "line": 1, "title": title, "detail": "Breaks on empty input."}]})
}

/// An agent the stand-in for Termic "runs". The test decides what it does.
#[derive(Clone)]
pub struct Agent {
    root: PathBuf,
    pub info: Value,
}

impl Agent {
    pub fn name(&self) -> &str {
        self.info["name"].as_str().unwrap()
    }
    pub fn path(&self) -> PathBuf {
        PathBuf::from(self.info["path"].as_str().unwrap())
    }
    pub fn prompt(&self) -> &str {
        self.info["prompt"].as_str().unwrap()
    }
    fn file(&self, ext: &str) -> PathBuf {
        self.root.join(format!("{}.{ext}", self.info["id"].as_str().unwrap()))
    }
    pub fn works(&self) -> bool {
        std::fs::read_to_string(self.file("state")).is_ok_and(|s| s == "working")
    }
    pub fn stops(&self) {
        std::fs::write(self.file("state"), "done").unwrap();
    }
    pub fn waits_for_input(&self) {
        std::fs::write(self.file("state"), "needs_input").unwrap();
    }
    /// The person closes its tab, and keeps the task.
    pub fn closes(&self) {
        std::fs::write(self.file("state"), "inactive").unwrap();
    }
    /// Its program ends, and its tab stays open.
    pub fn exits(&self) {
        std::fs::write(self.file("state"), "exited").unwrap();
    }
    pub fn is_stopped(&self) -> bool {
        std::fs::read_to_string(self.file("state")).unwrap() == "inactive"
    }
    /// The person gives its tab another name.
    pub fn is_renamed(&self, name: &str) {
        let mut info = self.info.clone();
        info["name"] = json!(name);
        let new = self.file("renamed");
        std::fs::write(&new, info.to_string()).unwrap();
        std::fs::rename(new, self.file("task.json")).unwrap();
    }
    /// The person archives it in Termic.
    pub fn is_archived(&self) {
        let id = self.info["id"].as_str().unwrap();
        let mut c = Command::new(fake_termic());
        c.args(["archive", id, "--yes", "--json", "--no-launch"])
            .env("FAKE_TERMIC_DIR", &self.root)
            .stdout(Stdio::null());
        assert!(c.status().unwrap().success());
    }
    /// Waits until the panel beside this agent looks right, and returns it.
    pub async fn panel(&self, what: &str, ok: impl Fn(&Value) -> bool) -> Value {
        eventually(&format!("the panel to show {what}"), async || {
            serde_json::from_str(&std::fs::read_to_string(self.file("panel")).ok()?).ok().filter(&ok)
        })
        .await
    }
    /// Waits for a question in the panel that contains `needle`.
    pub async fn asked(&self, needle: &str) -> Value {
        let find = |p: &Value| {
            let items = p["sections"][0]["items"].as_array()?;
            items.iter().find(|i| i["text"].as_str().unwrap().contains(needle)).cloned()
        };
        find(&self.panel(needle, |p| find(p).is_some()).await).unwrap()
    }
    /// The person presses a button in the panel.
    pub fn press(&self, item: &Value, button: &str) {
        let press = json!({"item": item["id"], "version": item["version"], "button": button});
        let new = self.file("press-new");
        std::fs::write(&new, press.to_string()).unwrap();
        std::fs::rename(new, self.file("press")).unwrap();
    }
    pub fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path().join(name), text).unwrap();
    }
    pub fn inbox(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self.file("inbox")).unwrap_or_default();
        text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }
    /// Waits for a message containing `needle` to be typed into this agent's tab.
    pub async fn told(&self, needle: &str) -> String {
        eventually(&format!("{} to be told {needle:?}", self.name()), async || {
            self.inbox().into_iter().find(|m| m.contains(needle))
        })
        .await
    }
    /// The address and token in the MCP config file this agent was started with.
    pub fn mcp(&self) -> (String, String) {
        let args = self.info["args"].as_array().unwrap();
        let file = args.iter().find_map(|a| a.as_str().unwrap().strip_prefix("--mcp-config=")).unwrap();
        let config: Value = serde_json::from_str(&std::fs::read_to_string(Path::new(file)).unwrap()).unwrap();
        let server = &config["mcpServers"]["coordinator"];
        let token = server["headers"]["Authorization"].as_str().unwrap().strip_prefix("Bearer ").unwrap();
        (server["url"].as_str().unwrap().into(), token.into())
    }
}
