//! What a coder can do.

use std::sync::Arc;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ServerCapabilities, ServerConfig};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use super::{answer, caller};
use crate::coordinator::Coordinator;

type Called = Result<CallToolResult, ErrorData>;

#[derive(Clone)]
pub struct AgentTools(pub Arc<Coordinator>);

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Status {
    Done,
    Stuck,
}

#[derive(Deserialize, JsonSchema)]
struct ReportArgs {
    /// "done" when everything is committed and ready for review, "stuck" when you can't go on.
    status: Status,
    /// What you did, or what stops you.
    summary: String,
}

#[derive(Deserialize, JsonSchema)]
struct AskArgs {
    question: String,
}

#[derive(Deserialize, JsonSchema)]
struct PostArgs {
    text: String,
    /// The task key of the coder it is for, or "lead". Leave out to tell every coder.
    to: Option<String>,
}

#[tool_router]
impl AgentTools {
    #[tool(
        description = "Say that your task is done, which sends your commit to three reviewers, or that you are stuck."
    )]
    async fn report(&self, Parameters(a): Parameters<ReportArgs>, context: RequestContext<RoleServer>) -> Called {
        let who = caller(&context)?;
        Ok(answer(match a.status {
            Status::Done => self.0.report_done(&who, &a.summary).await,
            Status::Stuck => self.0.ask_lead(&who, &format!("I'm stuck: {}", a.summary)).await,
        }))
    }

    #[tool(description = "Ask the lead for a decision. Then stop: the answer is typed to you.")]
    async fn ask_lead(&self, Parameters(a): Parameters<AskArgs>, context: RequestContext<RoleServer>) -> Called {
        Ok(answer(self.0.ask_lead(&caller(&context)?, &a.question).await))
    }

    #[tool(description = "Write to the other coders on this feature, or to one of them.")]
    async fn post(&self, Parameters(a): Parameters<PostArgs>, context: RequestContext<RoleServer>) -> Called {
        Ok(answer(self.0.post(&caller(&context)?, &a.text, a.to.as_deref()).await))
    }

    #[tool(description = "Read what is new for you since you last looked.")]
    async fn inbox(&self, context: RequestContext<RoleServer>) -> Called {
        Ok(answer(self.0.inbox(&caller(&context)?).await))
    }

    #[tool(description = "Read the whole discussion of this feature.")]
    async fn read_thread(&self, context: RequestContext<RoleServer>) -> Called {
        let who: crate::coordinator::CoderId = caller(&context)?;
        Ok(answer(self.0.read_thread(None, &who.feature).await))
    }
}

#[tool_handler]
impl ServerHandler for AgentTools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}
