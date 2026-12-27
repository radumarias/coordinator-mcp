//! Vercel Board's HTTP API, as far as the coordinator uses it.
//!
//! The coordinator is the only one that talks to Board. It writes under a profile for each agent,
//! and it owns every task, so an agent can take only the task made for it.

use std::path::PathBuf;
use std::sync::RwLock;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// How long a claim lasts unless it is renewed: the longest a local board gives.
pub const LEASE: Duration = Duration::from_secs(3600);
const MAX_TEXT: usize = 9_500;
const MAX_REASON: usize = 900;

#[derive(Debug)]
pub enum BoardError {
    /// Board can't be reached, or didn't let us in. Worth trying again.
    Unavailable(String),
    /// Board understood and said no.
    Refused { code: String, message: String },
}

impl std::fmt::Display for BoardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BoardError::Unavailable(why) => write!(f, "Board can't be reached: {why}"),
            BoardError::Refused { code, message } => write!(f, "Board refused ({code}): {message}"),
        }
    }
}

impl std::error::Error for BoardError {}

type Result<T> = std::result::Result<T, BoardError>;

/// Proof that an agent holds a task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claim {
    pub epoch: u64,
    pub token: String,
}

pub struct NewTask<'a> {
    pub idempotency: &'a str,
    pub channel: &'a str,
    pub text: &'a str,
    pub step: &'a str,
    /// The profile that may take it.
    pub assignee: &'a str,
    /// Board ids of the tasks it waits for.
    pub needs: &'a [String],
}

#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub from: String,
    pub text: String,
    pub at: String,
    #[serde(skip)]
    pub id: String,
}

#[derive(Clone)]
struct Session {
    token: String,
    principal: String,
}

pub struct Board {
    url: String,
    config_home: Option<PathBuf>,
    http: reqwest::Client,
    session: RwLock<Option<Session>>,
}

/// Cuts `text` to at most `max` bytes, at a character.
pub fn shorten(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.into();
    }
    format!("{}…", &text[..text.floor_char_boundary(max)])
}

impl Board {
    pub fn new(url: &str, config_home: Option<PathBuf>) -> Board {
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("a client with no TLS always builds");
        Board { url: url.trim_end_matches('/').into(), config_home, http, session: RwLock::new(None) }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// Whether something answers at the board's address.
    pub async fn is_up(&self) -> bool {
        self.http.get(&self.url).send().await.is_ok_and(|r| r.status().is_success())
    }

    /// The token `board serve` leaves in a file only this user can read.
    fn token(&self) -> Result<String> {
        let home = self
            .config_home
            .clone()
            .or_else(|| std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map(PathBuf::from))
            .or_else(|| std::env::home_dir().map(|h| h.join(".config")))
            .ok_or_else(|| BoardError::Unavailable("no home folder".into()))?;
        let hash = format!("{:x}", Sha256::digest(&self.url));
        let file = home.join("board/local").join(format!("{}.json", &hash[..32]));
        let saved = std::fs::read_to_string(&file)
            .map_err(|e| BoardError::Unavailable(format!("no token at {}: {e}", file.display())))?;
        let saved: Value = serde_json::from_str(&saved).unwrap_or_default();
        saved["token"]
            .as_str()
            .map(Into::into)
            .ok_or_else(|| BoardError::Unavailable("its token file is damaged".into()))
    }

    async fn session(&self) -> Result<Session> {
        if let Some(s) = self.session.read().unwrap().clone() {
            return Ok(s);
        }
        let token = self.token()?;
        let me = self.send(Method::GET, "/me", None, None, &token).await?;
        let principal = string(&me["principal"]);
        let session = Session { token, principal };
        *self.session.write().unwrap() = Some(session.clone());
        Ok(session)
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        who: Option<&str>,
        body: Option<&Value>,
        token: &str,
    ) -> Result<Value> {
        let mut request = self.http.request(method, format!("{}{path}", self.url)).bearer_auth(token);
        if let Some(who) = who {
            request = request.header("x-board-profile", who);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(|e| BoardError::Unavailable(e.without_url().to_string()))?;
        let status = response.status();
        let body = response.text().await.map_err(|e| BoardError::Unavailable(e.without_url().to_string()))?;
        let body: Value = serde_json::from_str(&body).unwrap_or_default();
        if status.is_success() {
            return Ok(body);
        }
        let message = string(&body["error"]["message"]);
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            // A board that was restarted leaves a new token.
            *self.session.write().unwrap() = None;
            return Err(BoardError::Unavailable(format!("{status} {message}")));
        }
        Err(BoardError::Refused { code: string(&body["error"]["code"]), message })
    }

    async fn get(&self, path: &str, who: Option<&str>) -> Result<Value> {
        let s = self.session().await?;
        self.send(Method::GET, path, who, None, &s.token).await
    }

    async fn post_json(&self, path: &str, who: Option<&str>, body: Value) -> Result<Value> {
        let s = self.session().await?;
        self.send(Method::POST, path, who, Some(&body), &s.token).await
    }

    fn actor(&self, principal: &str, who: &str) -> String {
        format!("{principal}+{who}")
    }

    /// Text that makes a message reach `who`'s inbox.
    pub async fn mention(&self, who: &str) -> Result<String> {
        Ok(format!("@[{}]", self.actor(&self.session().await?.principal, who)))
    }

    /// Starts a thread, once for each idempotency key.
    pub async fn start_thread(&self, key: &str, channel: &str, who: &str, text: &str) -> Result<String> {
        self.post(who, json!({"channel": channel, "text": shorten(text, MAX_TEXT), "id": key})).await
    }

    /// Posts in a thread, once for each idempotency key.
    pub async fn reply(&self, key: &str, thread: &str, who: &str, text: &str) -> Result<String> {
        self.post(who, json!({"re": thread, "text": shorten(text, MAX_TEXT), "id": key})).await
    }

    async fn post(&self, who: &str, body: Value) -> Result<String> {
        Ok(string(&self.post_json("/messages", Some(who), body).await?["message"]["id"]))
    }

    pub async fn thread(&self, id: &str) -> Result<Vec<Message>> {
        self.thread_from(id, None).await
    }

    /// A thread's messages, from this one on. Without it among the last 500, all of those.
    async fn thread_from(&self, id: &str, first: Option<&str>) -> Result<Vec<Message>> {
        let v = self.get(&format!("/messages/{id}?limit=500"), None).await?;
        let all: Vec<_> = std::iter::once(&v["message"]).chain(v["replies"].as_array().into_iter().flatten()).collect();
        let start = first.and_then(|first| all.iter().position(|m| string(&m["id"]) == first)).unwrap_or(0);
        Ok(all[start..].iter().filter(|m| m["deleted"] != true).map(|m| message(m)).collect())
    }

    /// What is new for `who` since they last looked.
    pub async fn inbox(&self, who: &str) -> Result<Vec<Message>> {
        let page = self.get("/me/inbox?unread=true&limit=50", Some(who)).await?;
        let (mut news, mut read) = (vec![], vec![]);
        for item in page["items"].as_array().into_iter().flatten() {
            let id = string(&item["thread"]);
            if let Some(from) = item["unreadFrom"].as_str() {
                news.extend(self.thread_from(&id, Some(from)).await?.into_iter().filter(|m| m.from != who));
            }
            if let Some(what) = item["unreadTask"].as_str() {
                let mut m = message(&item["first"]);
                m.text = format!("Task {what}: {}", m.text);
                news.push(m);
            }
            let last = string(&item["last"]["id"]);
            read.push(if last.is_empty() { id } else { last });
        }
        // Only now, so that a request that fails loses nothing. One that fails here brings the same
        // messages again.
        for id in read {
            let _ = self.post_json("/me/inbox/read", Some(who), json!({"id": id})).await;
        }
        Ok(news)
    }

    pub async fn create_task(&self, t: &NewTask<'_>) -> Result<String> {
        let principal = self.session().await?.principal;
        let mut body = json!({
            "id": t.idempotency,
            "channel": t.channel,
            "text": shorten(t.text, MAX_TEXT),
            "labels": {"step": t.step},
            "for": self.actor(&principal, t.assignee),
            "needs": t.needs,
        });
        let mut made = self.post_json("/tasks", None, body.clone()).await;
        if matches!(&made, Err(BoardError::Refused { code, .. }) if code == "invalid_needs") {
            // Somebody cancelled a task it needs, so on Board it would wait for ever.
            body["needs"] = json!([]);
            made = self.post_json("/tasks", None, body).await;
        }
        Ok(string(&made?["task"]["id"]))
    }

    async fn task_write(&self, id: &str, verb: &str, who: Option<&str>, body: Value) -> Result<Value> {
        self.post_json(&format!("/tasks/{id}/{verb}"), who, body).await
    }

    pub async fn claim(&self, id: &str, who: &str) -> Result<Claim> {
        let answer = self.task_write(id, "claim", Some(who), json!({"lease": LEASE.as_secs()})).await?;
        serde_json::from_value(answer["claim"].clone())
            .map_err(|e| BoardError::Refused { code: "unexpected_answer".into(), message: e.to_string() })
    }

    pub async fn renew(&self, id: &str, who: &str, claim: &Claim) -> Result<()> {
        let body = json!({"epoch": claim.epoch, "token": claim.token, "lease": LEASE.as_secs()});
        self.task_write(id, "renew", Some(who), body).await.map(drop)
    }

    pub async fn complete(&self, id: &str, who: &str, claim: &Claim, result: &str) -> Result<()> {
        let body = json!({"epoch": claim.epoch, "token": claim.token, "result": shorten(result, MAX_REASON)});
        self.task_write(id, "complete", Some(who), body).await.map(drop)
    }

    /// Holds a task until [`Board::unblock`]. This ends the claim.
    pub async fn block(&self, id: &str, who: &str, claim: Option<&Claim>, question: &str) -> Result<()> {
        let mut body = json!({"reason": shorten(question, MAX_REASON), "kind": "needs_input"});
        if let Some(c) = claim {
            body["epoch"] = json!(c.epoch);
            body["token"] = json!(c.token);
        }
        self.task_write(id, "block", claim.map(|_| who), body).await.map(drop)
    }

    pub async fn unblock(&self, id: &str) -> Result<()> {
        self.task_write(id, "unblock", None, json!({})).await.map(drop)
    }

    pub async fn set_needs(&self, id: &str, needs: &[String]) -> Result<()> {
        self.task_write(id, "needs", None, json!({"needs": needs})).await.map(drop)
    }

    pub async fn cancel(&self, id: &str, reason: &str) -> Result<()> {
        self.task_write(id, "cancel", None, json!({"reason": shorten(reason, MAX_REASON)})).await.map(drop)
    }

    pub async fn task_state(&self, id: &str) -> Result<String> {
        Ok(string(&self.get(&format!("/messages/{id}?limit=1"), None).await?["message"]["task"]["state"]))
    }
}

fn string(v: &Value) -> String {
    v.as_str().unwrap_or_default().into()
}

fn message(m: &Value) -> Message {
    let from = m["by"]["profile"].as_str().or(m["author"]["name"].as_str()).unwrap_or("?");
    Message { from: from.into(), text: string(&m["text"]), at: string(&m["createdAt"]), id: string(&m["id"]) }
}
