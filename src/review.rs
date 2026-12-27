//! What a reviewer leaves in its folder: a review in `REVIEW.json`, or a question.

use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::text::plain;

pub const REVIEW_FILE: &str = "REVIEW.json";
pub const QUESTION_FILE: &str = "QUESTION.md";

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

impl ReviewFinding {
    /// Where it is, such as `src/x.rs:12`.
    pub fn place(&self) -> Option<String> {
        let file = self.file.as_ref()?;
        Some(self.line.map_or_else(|| file.clone(), |line| format!("{file}:{line}")))
    }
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
        let mut json: Value = serde_json::from_str(text).context("it isn't valid review JSON")?;
        make_plain(&mut json);
        let doc: ReviewDoc = serde_json::from_value(json).context("it isn't valid review JSON")?;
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

fn make_plain(value: &mut Value) {
    match value {
        Value::String(s) => *s = plain(s),
        Value::Array(all) => all.iter_mut().for_each(make_plain),
        Value::Object(all) => all.values_mut().for_each(make_plain),
        _ => {}
    }
}

/// The folder a reviewer works in.
pub struct ReviewFolder(pub PathBuf);

pub enum Answer {
    Review(ReviewDoc),
    Question(String),
}

impl ReviewFolder {
    /// Removes files with these names that are part of the commit, which this reviewer didn't
    /// write.
    pub fn clear(&self) {
        let _ = std::fs::remove_file(self.0.join(REVIEW_FILE));
        self.clear_question();
    }

    pub fn clear_question(&self) {
        let _ = std::fs::remove_file(self.0.join(QUESTION_FILE));
    }

    /// The finished review, or else a question. The error says what is wrong with the review.
    pub fn read(&self, commit: &str, previous: &[String]) -> Result<Answer> {
        let review = self.file(REVIEW_FILE).and_then(|text| {
            ReviewDoc::parse(&text.with_context(|| format!("there is no {REVIEW_FILE}"))?, commit, previous)
        });
        match review {
            Ok(review) => Ok(Answer::Review(review)),
            Err(problem) => {
                let question = self.file(QUESTION_FILE)?.filter(|q| !q.trim().is_empty());
                question.map(|q| Answer::Question(plain(&q))).ok_or(problem)
            }
        }
    }

    /// Reads a file the reviewer wrote, or `None` when there is none. It could be anything, so a
    /// link, a pipe or a huge file is refused.
    fn file(&self, name: &str) -> Result<Option<String>> {
        use std::io::Read;
        use std::os::unix::fs::OpenOptionsExt;

        let mut options = std::fs::File::options();
        let file = options.read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(self.0.join(name));
        let file = match file {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("{name} can't be read")),
        };
        let about = file.metadata()?;
        ensure!(about.is_file(), "{name} isn't a normal file");
        ensure!(about.len() <= MAX_FILE_BYTES as u64, "{name} is too large (over {} KB)", MAX_FILE_BYTES / 1024);
        let mut text = String::new();
        file.take(MAX_FILE_BYTES as u64).read_to_string(&mut text).with_context(|| format!("{name} isn't text"))?;
        Ok(Some(text))
    }
}
