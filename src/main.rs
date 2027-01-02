use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use coordinator_mcp::board::Board;
use coordinator_mcp::config::{self, Config};
use coordinator_mcp::coordinator::Coordinator;
use coordinator_mcp::hook;
use coordinator_mcp::runner::termic::TermicRunner;
use coordinator_mcp::server::{self, ADMIN_TOKEN_FILE, Accept, Decision, LeadThere, NewLead, Question};
use coordinator_mcp::store::{Store, create_private_dir};
use coordinator_mcp::text::plain;
use serde_json::Value;
use tokio::process::{Child, Command};
use tokio::signal::unix::{Signal, SignalKind, signal};

/// The Board release this program is tested with.
const BOARD_PACKAGE: &str = "@vercel/board@0.88.0";

/// Leads coding agents through a plan, hidden reviews and a merge you approve.
#[derive(Parser)]
#[command(name = "coord", version)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the coordinator. Leave it running while agents work.
    Serve,
    /// Open a lead agent for a repository, in Termic.
    Lead {
        /// The repository. Without it, the current folder's.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// The branch finished work is merged into. Without it, the one that is checked out.
        #[arg(long)]
        target: Option<String>,
        /// Go on with the repository's git settings as they are now, though they changed since the last lead.
        #[arg(long)]
        accept_git_settings: bool,
        /// When the coordinator is still starting, wait for it.
        #[arg(long)]
        wait: bool,
    },
    /// Trust the folder of the reviews in Claude Code, so that it asks once and not at every review.
    Trust,
    /// Show what runs and what waits for you.
    Status,
    /// Answer yes to a question the coordinator asked.
    Approve { id: u32 },
    /// Answer no to a question the coordinator asked.
    Reject { id: u32 },
    /// What a lead's Claude Code asks before it acts. It reads the event from its input.
    #[command(hide = true)]
    Hook,
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,rmcp=warn".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();
    let command = Cli::parse().command;
    // It works without the rest, which may be stopped or broken.
    if let Cmd::Hook = command {
        if let Some(answer) = hook::answer(&std::io::read_to_string(std::io::stdin())?) {
            println!("{answer}");
        }
        return Ok(());
    }
    let home = config::home()?;
    let config = Config::load(&home)?;
    match command {
        Cmd::Hook => unreachable!("answered above"),
        Cmd::Serve => serve(home, config).await,
        Cmd::Lead { repo, target, accept_git_settings, wait } => {
            let repo = repo.canonicalize().with_context(|| format!("there is no folder {}", repo.display()))?;
            if wait {
                wait_for_coordinator(&home, &config).await;
            }
            lead(&Api::new(&home, &config)?, repo, target, accept_git_settings).await
        }
        Cmd::Trust => trust(&home).await,
        Cmd::Status => {
            let status: Value = serde_json::from_str(&Api::new(&home, &config)?.get("status").await?)?;
            print_status(&status);
            Ok(())
        }
        Cmd::Approve { id } => decide(&Api::new(&home, &config)?, id, true).await,
        Cmd::Reject { id } => decide(&Api::new(&home, &config)?, id, false).await,
    }
}

/// Termic runs `coord lead` with this set when it opens a companion for a project.
const COMPANION: &str = "TERMIC_COMPANION";
/// What the person said yes to there, as this program printed it.
const CONFIRMED: &str = "TERMIC_CONFIRMED";
/// The exit code that has Termic ask them.
const ASKS: i32 = 10;
/// Comes first, where it is in view however long the list is.
const CONTINUE: &str = "Remove what isn't yours first. Continue accepts all of these.\n\n";

/// Opens a repository's lead, or says what the person has to accept before.
async fn lead(api: &Api, repo: PathBuf, target: Option<String>, accept: bool) -> Result<()> {
    let companion = std::env::var_os(COMPANION).is_some();
    let confirmed = std::env::var(CONFIRMED).ok().filter(|_| companion);
    let accept = match confirmed.as_deref().and_then(|text| text.strip_prefix(CONTINUE)) {
        _ if accept => Accept::All,
        Some(shown) => Accept::Shown(shown.into()),
        None => Accept::Nothing,
    };
    let there: LeadThere = serde_json::from_str(&api.post("leads", &NewLead { repo, target, accept }).await?)?;
    match (there.said, there.changed) {
        (_, Some(changed)) if companion => {
            println!("{CONTINUE}{changed}");
            std::process::exit(ASKS)
        }
        (said, Some(changed)) => {
            let how = format!("{changed}\n\nRemove what isn't yours. To accept the rest, add --accept-git-settings.");
            let Some(said) = said else { bail!("no new lead is started.\n\n{how}") };
            println!("{said}\n\n{how}");
        }
        (said, None) => println!("{}", said.unwrap_or_default()),
    }
    Ok(())
}

/// Until it answers, or for as long as a first start with its download of Board may take. What is
/// wrong after that, the command itself says.
async fn wait_for_coordinator(home: &Path, config: &Config) {
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(150) {
        if let Ok(api) = Api::new(home, config)
            && api.get("status").await.is_ok()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// Claude Code asks for each new folder whether to trust it, and every review gets a new one. A yes
/// for the folder that holds them all covers them, and only the person can give it.
async fn trust(home: &Path) -> Result<()> {
    let folder = config::review_folders(home);
    create_private_dir(&folder)?;
    println!("Claude opens in the folder that holds all reviews. Trust it there, and then leave with /exit.");
    let status = Command::new("claude").current_dir(&folder).status().await.context("can't run claude")?;
    ensure!(status.success(), "claude ended with {status}");
    Ok(())
}

async fn serve(home: PathBuf, config: Config) -> Result<()> {
    let store = Store::open(&home)?;
    let board = Board::new(&config.board.url, None);
    let mut told_to_stop = StopSignals::listen()?;
    let _ = std::fs::remove_file(home.join("board.log"));
    let board_process = if config.board.start {
        tokio::select! {
            started = start_board(&board, &home) => started?,
            () = told_to_stop.next() => return Ok(()),
        }
    } else {
        None
    };
    let command = config.termic.command.clone();
    let command =
        command.or_else(|| std::env::var_os("TERMIC_CLI").map(PathBuf::from)).unwrap_or_else(|| "termic".into());
    let listener = tokio::net::TcpListener::bind(config.address()?)
        .await
        .with_context(|| format!("can't listen on {}", config.listen))?;
    tracing::info!("listening on {}, with Board at {}", config.url(), board.url());
    let runner = Arc::new(TermicRunner::new(command, home.join("agents")));
    let for_agents = Board::new(board.url(), None);
    let coordinator = Coordinator::new(home.clone(), config, store, for_agents, runner);
    let router = server::router(coordinator.clone(), &home)?;
    let result = tokio::select! {
        result = axum::serve(listener, router) => result.context("the server stopped"),
        () = coordinator.clone().run() => Ok(()),
        () = keep_board(board_process, &board, &home) => Ok(()),
        () = told_to_stop.next() => Ok(()),
    };
    tokio::select! {
        () = coordinator.finish() => {}
        // Told twice: a merge may hang, for example on a passphrase.
        () = told_to_stop.next() => {}
    }
    result
}

/// Ctrl-C, a plain kill, and a terminal window that is closed.
struct StopSignals([Signal; 3]);

impl StopSignals {
    fn listen() -> Result<StopSignals> {
        let kinds = [SignalKind::interrupt(), SignalKind::terminate(), SignalKind::hangup()];
        let [a, b, c] = kinds.map(signal);
        Ok(StopSignals([a?, b?, c?]))
    }

    async fn next(&mut self) {
        let [a, b, c] = &mut self.0;
        tokio::select! {
            _ = a.recv() => {}
            _ = b.recv() => {}
            _ = c.recv() => {}
        }
    }
}

/// A Board this program started, which stops with it.
struct BoardProcess(Child);

impl Drop for BoardProcess {
    fn drop(&mut self) {
        // npx runs Board as a child of its own, so the whole group has to stop.
        if let Some(group) = self.0.id() {
            // SAFETY: only sends a signal, to the group made for this child, which hasn't been
            // waited for.
            unsafe { libc::kill(-(group as i32), libc::SIGTERM) };
        }
    }
}

/// Starts Board unless one already answers.
async fn start_board(board: &Board, home: &Path) -> Result<Option<BoardProcess>> {
    if board.is_up().await {
        return Ok(None);
    }
    let url = reqwest::Url::parse(board.url())?;
    let port = url.port().context("board.url needs a port")?.to_string();
    tracing::info!("starting {BOARD_PACKAGE} on port {port}");
    // What an earlier one said before it stopped is worth keeping.
    let log = std::fs::File::options().create(true).append(true).open(home.join("board.log"))?;
    let child = Command::new("npx")
        .args(["-y", BOARD_PACKAGE, "serve", "--port", &port, "--no-open", "--dir"])
        .arg(home.join("board"))
        // Its own cache, because Termic's sandbox lets agents write the usual one.
        .env("npm_config_cache", home.join("npm"))
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .context("can't run npx. Install Node.js 22 or newer, or start Board yourself and set board.start = false")?;
    let mut child = BoardProcess(child);
    // The first start downloads it.
    for _ in 0..240 {
        if board.is_up().await {
            return Ok(Some(child));
        }
        if let Some(status) = child.0.try_wait()? {
            bail!("Board stopped ({status}). See {}", home.join("board.log").display());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    bail!("Board didn't start in two minutes. See {}", home.join("board.log").display())
}

/// Starts Board again whenever the one this program started stops. Never returns.
async fn keep_board(mut process: Option<BoardProcess>, board: &Board, home: &Path) {
    let mut pause = 1;
    while let Some(running) = &mut process {
        let began = Instant::now();
        let status = running.0.wait().await;
        tracing::warn!("Board stopped ({status:?}). Starting it again");
        if began.elapsed() > Duration::from_secs(60) {
            pause = 1;
        }
        process = loop {
            tokio::time::sleep(Duration::from_secs(pause)).await;
            pause = (pause * 2).min(60);
            match start_board(board, home).await {
                Ok(started) => break started,
                Err(e) => tracing::error!("{e:#}"),
            }
        };
    }
    std::future::pending().await
}

/// Shows the question and carries out the answer. A yes has to be typed by a person, so an agent
/// that runs this command by mistake approves nothing.
async fn decide(api: &Api, id: u32, approve: bool) -> Result<()> {
    let mut nonce = None;
    if approve {
        let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        ensure!(terminal, "approving needs a person at a terminal");
        let open: Vec<Question> = serde_json::from_str(&api.get("approvals").await?)?;
        let q = open
            .into_iter()
            .find(|q| q.id == id)
            .with_context(|| format!("question {id} isn't waiting for an answer"))?;
        print!("{}\n\nType yes to approve: ", q.question);
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        ensure!(line.trim().eq_ignore_ascii_case("yes"), "nothing was approved. The question stays open");
        nonce = Some(q.nonce);
    }
    println!("{}", api.post(&format!("approvals/{id}"), &Decision { approve, nonce }).await?);
    Ok(())
}

fn print_status(status: &Value) {
    let text = |v: &Value| plain(&v.as_str().map_or_else(|| v.to_string(), str::to_string));
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    println!("Board: {}", text(&status["board"]));
    for f in list(&status["features"]) {
        println!("\n{} {} ({})", text(&f["id"]), text(&f["title"]), text(&f["state"]));
        for t in list(&f["tasks"]) {
            println!("  {}: {}", text(&t["key"]), text(&t["phase"]));
            for (reviewer, state) in t["reviews"].as_object().into_iter().flatten() {
                println!("    {reviewer}: {}", text(&state["state"]));
            }
        }
    }
    let needs = list(&status["needs_you"]);
    if needs.is_empty() {
        println!("\nNothing needs you.");
    } else {
        println!("\nNeeds you:");
        needs.iter().for_each(|n| println!("- {}", text(n)));
    }
}

/// With the folder, because a coordinator may well be running on another one.
fn not_running(home: &Path) -> String {
    let start = config::command(home, "serve");
    format!("no coordinator is running with its data in {}. Start it with: {start}", home.display())
}

/// The running coordinator, as this command reaches it.
struct Api {
    home: PathBuf,
    base: String,
    token: String,
    http: reqwest::Client,
}

impl Api {
    fn new(home: &Path, config: &Config) -> Result<Api> {
        let token = std::fs::read_to_string(home.join(ADMIN_TOKEN_FILE)).with_context(|| not_running(home))?;
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Api { home: home.into(), base: format!("{}/admin", config.url()), token, http })
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<String> {
        let answer = request.bearer_auth(&self.token).send().await.with_context(|| not_running(&self.home))?;
        let status = answer.status();
        let text = answer.text().await?;
        ensure!(status.is_success(), if text.is_empty() { format!("the coordinator answered {status}") } else { text });
        Ok(text)
    }

    async fn get(&self, path: &str) -> Result<String> {
        self.send(self.http.get(format!("{}/{path}", self.base))).await
    }

    async fn post(&self, path: &str, body: &impl serde::Serialize) -> Result<String> {
        self.send(self.http.post(format!("{}/{path}", self.base)).json(body)).await
    }
}
