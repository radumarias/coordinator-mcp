//! Settings, from `config.toml` in the data folder. Every one has a default.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::model::Provider;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Isolation {
    /// Refuse to start reviewers where Termic has no sandbox to keep them apart.
    Required,
    /// Start them anyway. They are asked not to look at each other's work, and nothing stops them.
    BestEffort,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Where the coordinator listens. Loopback only.
    pub listen: String,
    /// Who can be asked to review.
    pub reviewers: Vec<Provider>,
    /// Leave out reviewers that aren't enabled in Termic and installed, and refuse such coders.
    pub only_available_agents: bool,
    pub reviewer_isolation: Isolation,
    /// Ask the person before a plan starts. A plan that merges without a question always asks.
    pub ask_before_start: bool,
    /// Merge without asking the person, unless a blocking finding is open.
    pub auto_merge: bool,
    pub board: BoardConfig,
    pub termic: TermicConfig,
    pub timing: Timing,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BoardConfig {
    pub url: String,
    /// Start Board with `npx` when nothing answers at `url`.
    pub start: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TermicConfig {
    /// The `termic` command line. Without one, `$TERMIC_CLI`, then `termic` on the path.
    pub command: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Timing {
    /// How often the coordinator looks for work to start.
    pub tick_ms: u64,
    /// How long one wait for an agent lasts before it is asked again.
    pub wait_secs: u64,
    /// How long an agent may be idle, with nothing to show, before it is reminded.
    pub nudge_ms: u64,
    pub max_nudges: u32,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            listen: "127.0.0.1:4110".into(),
            reviewers: Provider::ALL.to_vec(),
            only_available_agents: false,
            reviewer_isolation: Isolation::Required,
            ask_before_start: false,
            auto_merge: false,
            board: BoardConfig::default(),
            termic: TermicConfig::default(),
            timing: Timing::default(),
        }
    }
}

impl Default for BoardConfig {
    fn default() -> Self {
        BoardConfig { url: "http://127.0.0.1:4100/api/board".into(), start: true }
    }
}

impl Default for Timing {
    fn default() -> Self {
        Timing { tick_ms: 2_000, wait_secs: 600, nudge_ms: 60_000, max_nudges: 3 }
    }
}

impl Config {
    pub fn load(home: &Path) -> Result<Config> {
        let file = home.join("config.toml");
        match std::fs::read_to_string(&file) {
            Ok(text) => Config::parse(&text).with_context(|| format!("in {}", file.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("can't read {}", file.display())),
        }
    }

    pub fn parse(text: &str) -> Result<Config> {
        let config: Config = toml::from_str(text)?;
        ensure!(config.address()?.ip().is_loopback(), "listen must be a loopback address, such as 127.0.0.1:4110");
        let mut distinct = config.reviewers.clone();
        distinct.sort();
        distinct.dedup();
        ensure!(
            !distinct.is_empty() && distinct.len() == config.reviewers.len(),
            "reviewers must name one or more of claude, codex and antigravity, each once"
        );
        let board = reqwest::Url::parse(&config.board.url).context("board.url isn't a URL")?;
        ensure!(
            board.host_str() == Some("127.0.0.1"),
            "board.url must start with http://127.0.0.1, which is where a local Board listens"
        );
        Ok(config)
    }

    pub fn address(&self) -> Result<SocketAddr> {
        self.listen.parse().context("listen must be an address and a port, such as 127.0.0.1:4110")
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.listen)
    }
}

/// A `coord` command for the person to run, which reaches the coordinator with this data folder
/// from any terminal.
pub fn command(home: &Path, args: &str) -> String {
    if std::env::home_dir().is_some_and(|dir| dir.join(".coord") == home) {
        return format!("coord {args}");
    }
    format!("COORD_HOME='{}' coord {args}", home.display().to_string().replace('\'', r"'\''"))
}

/// Holds the folder of every review.
pub fn review_folders(home: &Path) -> PathBuf {
    home.join("worktrees")
}

/// The data folder: `$COORD_HOME`, or `~/.coord`.
pub fn home() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("COORD_HOME") {
        // Agents and git run in other folders.
        return std::path::absolute(dir).context("COORD_HOME isn't a usable path");
    }
    Ok(std::env::home_dir().context("no home folder: set COORD_HOME")?.join(".coord"))
}
