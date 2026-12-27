//! The `REVIEW.json` file a reviewer writes.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

/// The largest review or question file that is read.
pub const MAX_FILE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Approve,
    RequestChanges,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Blocking,
    Minor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviousStatus {
    Fixed,
    Open,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewFinding {
    pub severity: Severity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub title: String,
    pub detail: String,
}

/// What a reviewer says about a blocking finding from an earlier round.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Previous {
    pub id: String,
    pub status: PreviousStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewDoc {
    pub commit: String,
    pub verdict: Verdict,
    pub summary: String,
    pub findings: Vec<ReviewFinding>,
    #[serde(default)]
    pub previous: Vec<Previous>,
}

impl ReviewDoc {
    /// Reads a review of `commit`. `previous` are the findings it has to answer. The error says
    /// what to correct, because it goes back to the reviewer.
    pub fn parse(text: &str, commit: &str, previous: &[String]) -> Result<ReviewDoc> {
        ensure!(text.len() <= MAX_FILE_BYTES, "the file is too large (over {} KB)", MAX_FILE_BYTES / 1024);
        let doc: ReviewDoc = serde_json::from_str(text).context("it isn't valid review JSON")?;
        ensure!(doc.commit == commit, "\"commit\" must be {commit}, the commit under review");
        ensure!(!doc.summary.trim().is_empty(), "\"summary\" is empty");
        for id in previous {
            match doc.previous.iter().filter(|p| p.id == *id).count() {
                1 => {}
                0 => bail!("\"previous\" must say whether {id} is \"fixed\" or \"open\""),
                _ => bail!("\"previous\" answers {id} more than once"),
            }
        }
        if let Some(p) = doc.previous.iter().find(|p| !previous.contains(&p.id)) {
            bail!("\"previous\" names {}, which isn't an open finding", p.id);
        }
        let blocks = doc.findings.iter().any(|f| f.severity == Severity::Blocking)
            || doc.previous.iter().any(|p| p.status == PreviousStatus::Open);
        match doc.verdict {
            Verdict::Approve if blocks => bail!("the verdict is \"approve\", but a blocking finding is open"),
            Verdict::RequestChanges if !blocks => {
                bail!("the verdict is \"request_changes\", but no finding is blocking")
            }
            _ => Ok(doc),
        }
    }
}
