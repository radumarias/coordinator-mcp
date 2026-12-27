//! The tools agents call: one set for leads, one for coders. Reviewers get none.

pub mod agent;
pub mod lead;

use rmcp::ErrorData;
use rmcp::handler::server::common::FromContextPart;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::model::{CallToolResult, ContentBlock};

use crate::coordinator::CoderId;

/// The lead behind a call.
#[derive(Debug, Clone)]
pub struct LeadId(pub String);

/// Who is calling, as the door they came through established.
fn caller<S, T: Clone + Send + Sync + 'static>(call: &ToolCallContext<'_, S>) -> Result<T, ErrorData> {
    let parts = call.request_context.extensions.get::<axum::http::request::Parts>();
    parts
        .and_then(|p| p.extensions.get::<T>().cloned())
        .ok_or_else(|| ErrorData::internal_error("the caller is unknown", None))
}

impl<S> FromContextPart<ToolCallContext<'_, S>> for LeadId {
    fn from_context_part(call: &mut ToolCallContext<'_, S>) -> Result<Self, ErrorData> {
        caller(call)
    }
}

impl<S> FromContextPart<ToolCallContext<'_, S>> for CoderId {
    fn from_context_part(call: &mut ToolCallContext<'_, S>) -> Result<Self, ErrorData> {
        caller(call)
    }
}

/// A refusal is an answer the agent can act on, so it is a tool error and not a protocol error.
fn answer(result: anyhow::Result<impl Into<Text>>) -> CallToolResult {
    match result {
        Ok(text) => CallToolResult::success(vec![ContentBlock::text(text.into().0)]),
        Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
    }
}

struct Text(String);

impl From<String> for Text {
    fn from(text: String) -> Text {
        Text(text)
    }
}

impl From<serde_json::Value> for Text {
    fn from(value: serde_json::Value) -> Text {
        Text(value.to_string())
    }
}

impl From<Vec<crate::board::Message>> for Text {
    fn from(messages: Vec<crate::board::Message>) -> Text {
        if messages.is_empty() {
            return Text("Nothing new.".into());
        }
        Text(messages.iter().map(|m| format!("[{}] {}:\n{}", m.at, m.from, m.text)).collect::<Vec<_>>().join("\n\n"))
    }
}
