//! What the lead can do. Starting a plan, merging and accepting a finding wait for the person:
//! the program asks them, and the lead can't answer.

use std::sync::Arc;
use std::time::Duration;

use rmcp::handler::server::tool::{InputResponses, RequestState};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResponse, CallToolResult, ElicitRequest, ElicitRequestParams, InputRequest, InputRequests,
    InputRequiredResult, ProtocolVersion, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{answer, caller};
use crate::coordinator::Coordinator;
use crate::model::{Approval, PlanDraft};
use crate::prompts::LEAD_INSTRUCTIONS;

type Called = Result<CallToolResult, ErrorData>;
type Asked = Result<CallToolResponse, ErrorData>;

/// How long a chat on the older protocol may leave a question open. Claude Code gives up on a
/// call after five silent minutes.
const ASK_LIMIT: Duration = Duration::from_secs(240);
/// The name of the one question in a round trip.
const DECISION: &str = "decision";

#[derive(Debug, Clone)]
pub struct LeadId(pub String);

#[derive(Clone)]
pub struct LeadTools(pub Arc<Coordinator>);

#[derive(Deserialize, JsonSchema)]
struct FeatureArgs {
    /// The feature's id, such as "f1".
    feature: String,
}

#[derive(Deserialize, JsonSchema)]
struct TaskArgs {
    feature: String,
    /// The task's key.
    task: String,
}

#[derive(Deserialize, JsonSchema)]
struct ChangesArgs {
    feature: String,
    task: String,
    /// Ids of minor findings to fix as well. Open blocking findings are always sent.
    #[serde(default)]
    findings: Vec<String>,
    /// Anything the coder should know besides the findings.
    note: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct WaiveArgs {
    feature: String,
    task: String,
    /// The finding's id, such as "F2".
    finding: String,
    /// Why it is fine as it is. The person sees this.
    reason: String,
}

#[derive(Deserialize, JsonSchema)]
struct MessageArgs {
    feature: String,
    /// A task key for its coder, such as "api", or "api/codex" for a reviewer that asked.
    agent: String,
    text: String,
}

/// What came back with a repeated call: the person's answer, and the question it belongs to.
struct Reply(RequestState, InputResponses);

enum Decision {
    Yes,
    No,
    /// The question was closed without an answer.
    None,
}

/// Reads the answer to [`form`]. Anything but a clear yes isn't one.
fn decision(answer: &Value) -> Decision {
    match (answer["action"].as_str(), answer["content"][DECISION].as_str()) {
        (Some("accept"), Some("approve")) => Decision::Yes,
        (Some("accept" | "decline"), _) => Decision::No,
        _ => Decision::None,
    }
}

fn form(question: &str) -> Result<ElicitRequestParams, ErrorData> {
    let schema = json!({
        "type": "object",
        "properties": {DECISION: {"type": "string", "title": "Your decision", "enum": ["approve", "reject"]}},
        "required": [DECISION],
    });
    let requested_schema =
        serde_json::from_value(schema).map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
    Ok(ElicitRequestParams::FormElicitationParams { meta: None, message: question.into(), requested_schema })
}

#[tool_router]
impl LeadTools {
    #[tool(description = "Save a plan for a feature: its coding tasks and what each needs. Nothing starts yet.")]
    async fn draft_plan(
        &self,
        Parameters(draft): Parameters<PlanDraft>,
        context: RequestContext<RoleServer>,
    ) -> Called {
        Ok(answer(self.0.draft_plan(&caller::<LeadId>(&context)?.0, draft).await))
    }

    #[tool(description = "Ask the person to approve a drafted plan, and start its coders.")]
    async fn start_plan(
        &self,
        Parameters(a): Parameters<FeatureArgs>,
        state: RequestState,
        responses: InputResponses,
        context: RequestContext<RoleServer>,
    ) -> Asked {
        let approval = self.0.propose_start(&caller::<LeadId>(&context)?.0, &a.feature).await;
        self.ask(approval, Reply(state, responses), &context).await
    }

    #[tool(description = "Stop a feature's agents. Finished merges and all branches stay.")]
    async fn cancel_plan(&self, Parameters(a): Parameters<FeatureArgs>, context: RequestContext<RoleServer>) -> Called {
        Ok(answer(self.0.cancel_plan(&caller::<LeadId>(&context)?.0, &a.feature).await))
    }

    #[tool(description = "See what runs and what needs you or the person.")]
    async fn status(&self, context: RequestContext<RoleServer>) -> Called {
        Ok(answer(Ok(self.0.status(Some(&caller::<LeadId>(&context)?.0)).await)))
    }

    #[tool(description = "Answer a coder, or a reviewer that asked something.")]
    async fn message_agent(
        &self,
        Parameters(a): Parameters<MessageArgs>,
        context: RequestContext<RoleServer>,
    ) -> Called {
        Ok(answer(self.0.message_agent(&caller::<LeadId>(&context)?.0, &a.feature, &a.agent, &a.text).await))
    }

    #[tool(description = "Read the discussion of a feature.")]
    async fn read_thread(&self, Parameters(a): Parameters<FeatureArgs>, context: RequestContext<RoleServer>) -> Called {
        Ok(answer(self.0.read_thread(Some(&caller::<LeadId>(&context)?.0), &a.feature).await))
    }

    #[tool(description = "Read the three reviews of a task's commit. It refuses until all three are in.")]
    async fn read_reviews(&self, Parameters(a): Parameters<TaskArgs>, context: RequestContext<RoleServer>) -> Called {
        Ok(answer(self.0.read_reviews(&caller::<LeadId>(&context)?.0, &a.feature, &a.task).await))
    }

    #[tool(description = "Send a reviewed task back to its coder with the findings to fix.")]
    async fn request_changes(
        &self,
        Parameters(a): Parameters<ChangesArgs>,
        context: RequestContext<RoleServer>,
    ) -> Called {
        let lead = caller::<LeadId>(&context)?.0;
        Ok(answer(self.0.request_changes(&lead, &a.feature, &a.task, &a.findings, a.note.as_deref()).await))
    }

    #[tool(description = "Ask the person to accept a blocking finding as it is.")]
    async fn waive_finding(
        &self,
        Parameters(a): Parameters<WaiveArgs>,
        state: RequestState,
        responses: InputResponses,
        context: RequestContext<RoleServer>,
    ) -> Asked {
        let lead = caller::<LeadId>(&context)?.0;
        let approval = self.0.propose_waive(&lead, &a.feature, &a.task, &a.finding, &a.reason).await;
        self.ask(approval, Reply(state, responses), &context).await
    }

    #[tool(
        description = "Ask the person to approve the merge of a reviewed task, and merge it. It refuses when a review is missing, the code changed since, or a blocking finding is open."
    )]
    async fn merge(
        &self,
        Parameters(a): Parameters<TaskArgs>,
        state: RequestState,
        responses: InputResponses,
        context: RequestContext<RoleServer>,
    ) -> Asked {
        let approval = self.0.propose_merge(&caller::<LeadId>(&context)?.0, &a.feature, &a.task).await;
        self.ask(approval, Reply(state, responses), &context).await
    }
}

impl LeadTools {
    /// Puts a question to the person and carries out their answer.
    async fn ask(
        &self,
        approval: anyhow::Result<Approval>,
        Reply(state, responses): Reply,
        context: &RequestContext<RoleServer>,
    ) -> Asked {
        let approval = match approval {
            Ok(approval) => approval,
            Err(refused) => return Ok(answer(Err::<String, _>(refused)).into()),
        };
        let can_show = context.client_capabilities().and_then(|c| c.elicitation).is_some_and(|e| e.supports_form());
        let said = if !can_show {
            Decision::None
        } else if context.protocol_version().is_some_and(|v| v >= ProtocolVersion::V_2026_07_28) {
            // The chat asks, and repeats the call with the answer and the question's nonce.
            let reply = responses.0.as_ref().and_then(|r| r.get(DECISION));
            match reply.filter(|_| state.0.as_ref() == Some(&approval.nonce)) {
                Some(reply) => decision(reply),
                None => {
                    let ask = InputRequest::Elicitation(ElicitRequest::new(form(&approval.question)?));
                    let requests = InputRequests::from([(DECISION.to_string(), ask)]);
                    return Ok(InputRequiredResult::new(Some(requests), Some(approval.nonce)).into());
                }
            }
        } else {
            match context.peer.create_elicitation_with_timeout(form(&approval.question)?, Some(ASK_LIMIT)).await {
                Ok(reply) => decision(&serde_json::to_value(reply).unwrap_or_default()),
                Err(e) => {
                    tracing::warn!("the chat couldn't ask: {e}");
                    Decision::None
                }
            }
        };
        let result = match said {
            Decision::Yes => self.0.decide(approval.id, Some(&approval.nonce), true).await,
            Decision::No => {
                self.0.decide(approval.id, Some(&approval.nonce), false).await.and_then(|no| Err(anyhow::anyhow!(no)))
            }
            Decision::None => Ok(format!(
                "This waits for the person, who hasn't answered here. Ask them to run this in a terminal:\n\n\
                 coord approve {}\n\nYou can't run it for them. A message arrives here once they have decided.",
                approval.id
            )),
        };
        Ok(answer(result).into())
    }
}

#[tool_handler]
impl ServerHandler for LeadTools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(LEAD_INSTRUCTIONS)
    }
}
