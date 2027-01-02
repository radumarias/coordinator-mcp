//! The doors: `/lead` and `/agent` speak MCP, and `/admin` is for the `coord` command. Each needs
//! its own kind of token, and all of them are on this machine only.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde::{Deserialize, Serialize};

use crate::coordinator::{Coordinator, new_token, token_sha};
use crate::mcp::LeadId;
use crate::mcp::agent::AgentTools;
use crate::mcp::lead::LeadTools;
use crate::store::write_private;

pub const ADMIN_TOKEN_FILE: &str = "admin.token";

#[derive(Debug, Serialize, Deserialize)]
pub struct NewLead {
    pub repo: std::path::PathBuf,
    pub target: Option<String>,
    pub accept: Accept,
}

/// What the person said about git settings that changed since the last lead was started.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Accept {
    Nothing,
    All,
    /// What they were shown, which is the `changed` of an earlier [`LeadThere`].
    Shown(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LeadThere {
    /// What became of the lead, or nothing when none was started.
    pub said: Option<String>,
    /// Git settings that the person has to accept first.
    pub changed: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Decision {
    pub approve: bool,
    /// From the [`Question`] that was read. A yes needs it.
    pub nonce: Option<String>,
}

/// What the `coord` command shows about a question before it asks for an answer.
#[derive(Debug, Serialize, Deserialize)]
pub struct Question {
    pub id: u32,
    pub question: String,
    /// Another one for each text of the question.
    pub nonce: String,
}

fn token(headers: &HeaderMap) -> &str {
    let value = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    value.and_then(|v| v.strip_prefix("Bearer ")).unwrap_or_default()
}

async fn lead_door(State(c): State<Arc<Coordinator>>, mut request: Request, next: Next) -> Response {
    let Some(id) = c.lead_by_token(token(request.headers())).await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    request.extensions_mut().insert(LeadId(id));
    next.run(request).await
}

async fn agent_door(State(c): State<Arc<Coordinator>>, mut request: Request, next: Next) -> Response {
    let Some(id) = c.coder_by_token(token(request.headers())).await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    request.extensions_mut().insert(id);
    next.run(request).await
}

async fn admin_door(State(admin_sha): State<Arc<str>>, request: Request, next: Next) -> Response {
    if *token_sha(token(request.headers())) != *admin_sha {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(request).await
}

/// Text for the terminal, or what went wrong. The work goes on when whoever asked hangs up.
async fn finish(work: impl Future<Output = Result<String>> + Send + 'static) -> Response {
    match tokio::spawn(work).await.unwrap_or_else(|e| Err(e.into())) {
        Ok(text) => text.into_response(),
        Err(e) => (StatusCode::CONFLICT, format!("{e:#}")).into_response(),
    }
}

/// Builds the server, and leaves a new admin token in the data folder.
pub fn router(coordinator: Arc<Coordinator>, home: &Path) -> Result<Router> {
    let admin = new_token();
    write_private(&home.join(ADMIN_TOKEN_FILE), admin.as_bytes()).context("can't write the admin token")?;

    // A web page in the person's browser can reach this port, but not with an accepted origin.
    let config = StreamableHttpServerConfig::default().enforce_origin_validation();
    let sessions = || Arc::new(LocalSessionManager::default());
    let c = coordinator.clone();
    let lead = StreamableHttpService::new(move || Ok(LeadTools(c.clone())), sessions(), config.clone());
    let c = coordinator.clone();
    let agent = StreamableHttpService::new(move || Ok(AgentTools(c.clone())), sessions(), config);

    let lead = Router::new()
        .route_service("/lead", lead)
        .layer(middleware::from_fn_with_state(coordinator.clone(), lead_door));
    let agent = Router::new()
        .route_service("/agent", agent)
        .layer(middleware::from_fn_with_state(coordinator.clone(), agent_door));
    let admin = Router::new()
        .route("/admin/status", get(async |State(c): State<Arc<Coordinator>>| Json(c.status(None).await)))
        .route(
            "/admin/leads",
            post(async |State(c): State<Arc<Coordinator>>, Json(new): Json<NewLead>| {
                finish(async move { Ok(serde_json::to_string(&c.add_lead(new.repo, new.target, new.accept).await?)?) })
                    .await
            }),
        )
        .route(
            "/admin/approvals",
            get(async |State(c): State<Arc<Coordinator>>| {
                let open = c.approvals().await;
                let shown = open.into_iter().map(|a| Question { id: a.id, question: a.question, nonce: a.nonce });
                Json(shown.collect::<Vec<_>>())
            }),
        )
        .route(
            "/admin/approvals/{id}",
            post(async |State(c): State<Arc<Coordinator>>, UrlPath(id): UrlPath<u32>, Json(d): Json<Decision>| {
                finish(async move { c.decide_outside_chat(id, d.nonce, d.approve).await }).await
            }),
        )
        .layer(middleware::from_fn_with_state(Arc::<str>::from(token_sha(&admin)), admin_door))
        .with_state(coordinator);
    Ok(lead.merge(agent).merge(admin))
}
