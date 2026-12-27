//! The tools agents call: one set for leads, one for coders. Reviewers get none.

pub mod agent;
pub mod lead;

use rmcp::ErrorData;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::service::{RequestContext, RoleServer};

/// Who is calling, as the door they came through established.
fn caller<T: Clone + Send + Sync + 'static>(context: &RequestContext<RoleServer>) -> Result<T, ErrorData> {
    let parts = context.extensions.get::<axum::http::request::Parts>();
    parts
        .and_then(|p| p.extensions.get::<T>().cloned())
        .ok_or_else(|| ErrorData::internal_error("the caller is unknown", None))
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
