//! What the lead can do. Starting a plan, merging and accepting a finding wait for the person:
//! the program asks them, and the lead can't answer.

use std::sync::Arc;
use std::time::Duration;

use rmcp::handler::server::tool::{InputResponses, RequestState};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResponse, CallToolResult, ElicitRequest, ElicitRequestParams, ElicitationSchema, EnumSchema, InputRequest,
    InputRequests, InputRequiredResult, ProtocolVersion, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use super::{LeadId, answer};
use crate::coordinator::Coordinator;
use crate::model::{Approval, PlanDraft, Provider};
use crate::prompts::LEAD_INSTRUCTIONS;

type Called = Result<CallToolResult, ErrorData>;
type Asked = Result<CallToolResponse, ErrorData>;

/// How long a chat on the older protocol may leave a question open. Claude Code gives up on a
/// call after five silent minutes.
const ASK_LIMIT: Duration = Duration::from_secs(240);
/// The name of the one question in a round trip.
const DECISION: &str = "decision";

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
struct ReviewArgs {
    feature: String,
    task: String,
    /// Who reviews. Leave out to ask all there are.
    #[serde(default)]
    reviewers: Vec<Provider>,
    /// What they should do or look at, besides checking the commit against the task.
    brief: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct FindArgs {
    /// Words from the request, a file, or a commit. Leave out for the newest tasks.
    #[serde(default)]
    query: String,
}

#[derive(Deserialize, JsonSchema)]
struct ReopenArgs {
    feature: String,
    task: String,
    /// What came up, with everything the coder needs to know about it.
    issue: String,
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

fn form(question: &str) -> ElicitRequestParams {
    // The one a stray Enter may pick comes first.
    let choices = EnumSchema::builder(vec!["reject".into(), "approve".into()]).title("Your decision").build();
    let schema = ElicitationSchema::builder().required_enum_schema(DECISION, choices).build();
    ElicitRequestParams::FormElicitationParams {
        meta: None,
        message: question.into(),
        requested_schema: schema.expect("a constant schema"),
    }
}

#[tool_router]
impl LeadTools {
    #[tool(description = "Save a plan for a feature: its coding tasks and what each needs. Nothing starts yet.")]
    async fn draft_plan(&self, LeadId(lead): LeadId, Parameters(draft): Parameters<PlanDraft>) -> Called {
        Ok(answer(self.0.draft_plan(&lead, draft).await))
    }

    #[tool(description = "Start the coders of a drafted plan. It asks the person first where that is needed.")]
    async fn start_plan(
        &self,
        LeadId(lead): LeadId,
        Parameters(a): Parameters<FeatureArgs>,
        state: RequestState,
        responses: InputResponses,
        context: RequestContext<RoleServer>,
    ) -> Asked {
        if let Some(done) = self.0.approved_before(&lead, &a.feature, None).await {
            return Ok(answer(Ok(done)).into());
        }
        if let Some(done) = self.0.start_unasked(&lead, &a.feature).await {
            return Ok(answer(done).into());
        }
        let approval = self.0.propose_start(&lead, &a.feature).await;
        self.ask(approval, Reply(state, responses), &context).await
    }

    #[tool(description = "Stop a feature's agents. Finished merges and all branches stay.")]
    async fn cancel_plan(&self, LeadId(lead): LeadId, Parameters(a): Parameters<FeatureArgs>) -> Called {
        Ok(answer(self.0.cancel_plan(&lead, &a.feature).await))
    }

    #[tool(description = "See what runs and what needs you or the person.")]
    async fn status(&self, LeadId(lead): LeadId) -> Called {
        Ok(answer(Ok(self.0.status(Some(&lead)).await)))
    }

    #[tool(description = "Answer a coder or a reviewer that asked something, or tell a coder at work something new.")]
    async fn message_agent(&self, LeadId(lead): LeadId, Parameters(a): Parameters<MessageArgs>) -> Called {
        Ok(answer(self.0.message_agent(&lead, &a.feature, &a.agent, &a.text).await))
    }

    #[tool(description = "Read the discussion of a feature.")]
    async fn read_thread(&self, LeadId(lead): LeadId, Parameters(a): Parameters<FeatureArgs>) -> Called {
        Ok(answer(self.0.read_thread(Some(&lead), &a.feature).await))
    }

    #[tool(
        description = "Have agents from different providers review the commit that a coder reported, each on its own. Calling it again for the same commit asks for more reviews."
    )]
    async fn start_reviews(&self, LeadId(lead): LeadId, Parameters(a): Parameters<ReviewArgs>) -> Called {
        Ok(answer(self.0.start_reviews(&lead, &a.feature, &a.task, a.reviewers, a.brief).await))
    }

    #[tool(description = "Go on without the reviews of a task that aren't in yet.")]
    async fn stop_reviews(&self, LeadId(lead): LeadId, Parameters(a): Parameters<TaskArgs>) -> Called {
        Ok(answer(self.0.stop_reviews(&lead, &a.feature, &a.task).await))
    }

    #[tool(
        description = "Read the reviews of a task's commit, and the findings that are open. It refuses until all reviews are in."
    )]
    async fn read_reviews(&self, LeadId(lead): LeadId, Parameters(a): Parameters<TaskArgs>) -> Called {
        Ok(answer(self.0.read_reviews(&lead, &a.feature, &a.task).await))
    }

    #[tool(description = "Send a reported task back to its coder, with the findings to fix and your note.")]
    async fn request_changes(&self, LeadId(lead): LeadId, Parameters(a): Parameters<ChangesArgs>) -> Called {
        Ok(answer(self.0.request_changes(&lead, &a.feature, &a.task, &a.findings, a.note.as_deref()).await))
    }

    #[tool(description = "Ask the person to accept a blocking finding as it is.")]
    async fn waive_finding(
        &self,
        LeadId(lead): LeadId,
        Parameters(a): Parameters<WaiveArgs>,
        state: RequestState,
        responses: InputResponses,
        context: RequestContext<RoleServer>,
    ) -> Asked {
        let approval = self.0.propose_waive(&lead, &a.feature, &a.task, &a.finding, &a.reason).await;
        self.ask(approval, Reply(state, responses), &context).await
    }

    #[tool(
        description = "Merge a reported task, once the person approves that or if they agreed to merges without a question. It refuses while reviews are under way or when the code changed since the report."
    )]
    async fn merge(
        &self,
        LeadId(lead): LeadId,
        Parameters(a): Parameters<TaskArgs>,
        state: RequestState,
        responses: InputResponses,
        context: RequestContext<RoleServer>,
    ) -> Asked {
        if let Some(done) = self.0.approved_before(&lead, &a.feature, Some(&a.task)).await {
            return Ok(answer(Ok(done)).into());
        }
        if let Some(done) = self.0.merge_unasked(&lead, &a.feature, &a.task).await {
            return Ok(answer(done).into());
        }
        let approval = self.0.propose_merge(&lead, &a.feature, &a.task).await;
        self.ask(approval, Reply(state, responses), &context).await
    }

    #[tool(
        description = "Search everything that was planned before, to see which task something belongs to: by words, files or commits."
    )]
    async fn find_tasks(&self, LeadId(lead): LeadId, Parameters(a): Parameters<FindArgs>) -> Called {
        Ok(answer(Ok(self.0.find_tasks(&lead, &a.query).await)))
    }

    #[tool(
        description = "Give a merged task back to its coder because of something that came up since. Its worktree and its conversation come back."
    )]
    async fn reopen_task(&self, LeadId(lead): LeadId, Parameters(a): Parameters<ReopenArgs>) -> Called {
        Ok(answer(self.0.reopen_task(&lead, &a.feature, &a.task, &a.issue).await))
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
                    let ask = InputRequest::Elicitation(ElicitRequest::new(form(&approval.question)));
                    let requests = InputRequests::from([(DECISION.to_string(), ask)]);
                    return Ok(InputRequiredResult::new(Some(requests), Some(approval.nonce)).into());
                }
            }
        } else {
            match context.peer.create_elicitation_with_timeout(form(&approval.question), Some(ASK_LIMIT)).await {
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
                "This waits for the person, who hasn't answered here. Ask them to press Approve in the Coordinator \
                 tab, if Termic shows one, or to run this in a terminal:\n\n{}\n\nYou can't run it for them. A message arrives here once they have decided.",
                self.0.command(&format!("approve {}", approval.id))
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
