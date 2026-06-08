use crate::agent::AgentStatus;
use crate::function_tool::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::multi_agents_common::build_agent_resume_config;
use crate::tools::handlers::multi_agents_common::collab_agent_error;
use crate::tools::handlers::multi_agents_common::function_arguments;
use crate::tools::handlers::multi_agents_common::tool_output_code_mode_result;
use crate::tools::handlers::multi_agents_common::tool_output_json_text;
use crate::tools::handlers::multi_agents_common::tool_output_response_item;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::InterAgentCommunication;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use serde_json::json;
use std::collections::BTreeMap;

const AGENT_MAIL_NAMESPACE: &str = "agent_mail";
const AGENT_MAIL_NAMESPACE_DESCRIPTION: &str =
    "Agent Mail tools for coordinating with Codex main agents and subagents.";

#[derive(Debug, Clone, Copy)]
pub(crate) enum AgentMailTool {
    MyTeam,
    Write,
}

impl AgentMailTool {
    pub(crate) fn handler(self) -> Handler {
        Handler { tool: self }
    }
}

pub(crate) struct Handler {
    tool: AgentMailTool,
}

#[async_trait::async_trait]
impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(AGENT_MAIL_NAMESPACE, self.tool.name())
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Namespace(ResponsesApiNamespace {
            name: AGENT_MAIL_NAMESPACE.to_string(),
            description: AGENT_MAIL_NAMESPACE_DESCRIPTION.to_string(),
            tools: vec![ResponsesApiNamespaceTool::Function(self.tool.spec())],
        })
    }

    async fn handle(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
        match self.tool {
            AgentMailTool::MyTeam => handle_my_team(invocation).await.map(boxed_tool_output),
            AgentMailTool::Write => handle_write(invocation).await.map(boxed_tool_output),
        }
    }
}

impl CoreToolRuntime for Handler {
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}

impl AgentMailTool {
    fn name(self) -> &'static str {
        match self {
            Self::MyTeam => "my_team",
            Self::Write => "write",
        }
    }

    fn spec(self) -> ResponsesApiTool {
        match self {
            Self::MyTeam => ResponsesApiTool {
                name: self.name().to_string(),
                description: "List your current Agent Mail team: the main agent and its subagents. Use this before writing when you need a valid teammate handle.".to_string(),
                strict: false,
                defer_loading: None,
                parameters: JsonSchema::object(
                    BTreeMap::from([(
                        "closed".to_string(),
                        JsonSchema::boolean(Some(
                            "Include closed safely resumable teammates. Spike implementation currently lists live teammates only.".to_string(),
                        )),
                    )]),
                    /*required*/ None,
                    Some(false.into()),
                ),
                output_schema: None,
            },
            Self::Write => ResponsesApiTool {
                name: self.name().to_string(),
                description: "Send Agent Mail to another Codex agent. Queues by default, forwards your next visible context messages by default, and can require a linked reply.".to_string(),
                strict: false,
                defer_loading: None,
                parameters: JsonSchema::object(
                    BTreeMap::from([
                        (
                            "to".to_string(),
                            JsonSchema::string(Some(
                                "Agent Mail handle from my_team. Spike supports main, subagent, and subagent:N.".to_string(),
                            )),
                        ),
                        (
                            "body".to_string(),
                            JsonSchema::string(Some("Message to send.".to_string())).with_encrypted(),
                        ),
                        (
                            "interrupt".to_string(),
                            JsonSchema::boolean(Some(
                                "True when the recipient should change course immediately.".to_string(),
                            )),
                        ),
                        (
                            "forwardNext".to_string(),
                            JsonSchema::integer(Some(
                                "Number of next visible messages to forward as context. Accepted range is 0..5; capture is not implemented in this spike.".to_string(),
                            )),
                        ),
                        (
                            "requireReply".to_string(),
                            JsonSchema::boolean(Some(
                                "True when the recipient should send a linked reply. Reply tracking is not implemented in this spike.".to_string(),
                            )),
                        ),
                    ]),
                    Some(vec!["to".to_string(), "body".to_string()]),
                    Some(false.into()),
                ),
                output_schema: None,
            },
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MyTeamArgs {
    #[serde(default)]
    closed: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WriteArgs {
    to: String,
    body: String,
    #[serde(default)]
    interrupt: bool,
    #[serde(default = "default_forward_next")]
    forward_next: u8,
    #[serde(default)]
    require_reply: bool,
}

fn default_forward_next() -> u8 {
    3
}

#[derive(Debug, Clone)]
struct AgentMailTarget {
    identity: AgentMailIdentity,
    thread_id: ThreadId,
    agent_path: AgentPath,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum AgentMailState {
    Queued,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum AgentMailAgentState {
    Open,
    Unavailable,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct AgentMailIdentity {
    handle: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    state: AgentMailAgentState,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct AgentMailTeam {
    main: AgentMailIdentity,
    subagents: Vec<AgentMailIdentity>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct AgentMailReceipt {
    mail_id: String,
    state: AgentMailState,
    to: AgentMailIdentity,
    forward_next: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_required: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase", tag = "type")]
enum AgentMailEnvelope {
    #[serde(rename_all = "camelCase")]
    Mail {
        version: u32,
        mail_id: String,
        from: AgentMailIdentity,
        to: AgentMailIdentity,
        body: String,
        interrupt: bool,
        forward_next: u8,
        require_reply: bool,
    },
}

async fn handle_my_team(
    invocation: ToolInvocation,
) -> Result<AgentMailJsonOutput, FunctionCallError> {
    let ToolInvocation {
        session,
        turn,
        payload,
        ..
    } = invocation;
    let arguments = function_arguments(payload)?;
    let args: MyTeamArgs = parse_arguments(&arguments)?;
    if args.closed {
        return Err(FunctionCallError::RespondToModel(
            "agent_mail.my_team closed=true is not implemented in this spike".to_string(),
        ));
    }
    let targets = list_open_team(session.as_ref(), turn.as_ref()).await?;
    let team = team_from_targets(targets)?;
    Ok(AgentMailJsonOutput::new(team))
}

async fn handle_write(
    invocation: ToolInvocation,
) -> Result<AgentMailJsonOutput, FunctionCallError> {
    let ToolInvocation {
        session,
        turn,
        payload,
        ..
    } = invocation;
    let arguments = function_arguments(payload)?;
    let args: WriteArgs = parse_arguments(&arguments)?;
    if args.body.trim().is_empty() {
        return Err(FunctionCallError::RespondToModel(
            "agent_mail.write body must be non-empty".to_string(),
        ));
    }
    if args.forward_next > 5 {
        return Err(FunctionCallError::RespondToModel(
            "agent_mail.write forwardNext must be between 0 and 5".to_string(),
        ));
    }

    let targets = list_open_team(session.as_ref(), turn.as_ref()).await?;
    let from = current_identity(session.thread_id, turn.as_ref(), &targets);
    let target = resolve_agent_mail_target(args.to.as_str(), &targets)?;
    let mail_id = uuid::Uuid::now_v7().to_string();
    let envelope = AgentMailEnvelope::Mail {
        version: 1,
        mail_id: mail_id.clone(),
        from,
        to: target.identity.clone(),
        body: args.body,
        interrupt: args.interrupt,
        forward_next: args.forward_next,
        require_reply: args.require_reply,
    };
    let envelope = serde_json::to_string(&envelope).map_err(|err| {
        FunctionCallError::RespondToModel(format!("failed to serialize Agent Mail envelope: {err}"))
    })?;
    let author = turn
        .session_source
        .get_agent_path()
        .unwrap_or_else(AgentPath::root);
    let resume_config = build_agent_resume_config(turn.as_ref())?;
    session
        .services
        .agent_control
        .ensure_v2_agent_loaded(resume_config, target.thread_id)
        .await
        .map_err(|err| collab_agent_error(target.thread_id, err))?;
    session
        .services
        .agent_control
        .send_inter_agent_communication(
            target.thread_id,
            InterAgentCommunication::new_encrypted(
                author,
                target.agent_path,
                Vec::new(),
                envelope,
                args.interrupt,
            ),
        )
        .await
        .map_err(|err| collab_agent_error(target.thread_id, err))?;

    Ok(AgentMailJsonOutput::new(AgentMailReceipt {
        mail_id,
        state: AgentMailState::Queued,
        to: target.identity,
        forward_next: args.forward_next,
        reply_required: args.require_reply.then_some(true),
    }))
}

async fn list_open_team(
    session: &crate::session::session::Session,
    turn: &crate::session::turn_context::TurnContext,
) -> Result<Vec<AgentMailTarget>, FunctionCallError> {
    session
        .services
        .agent_control
        .register_session_root(session.thread_id, turn.parent_thread_id);
    let agents = session
        .services
        .agent_control
        .list_agents(&turn.session_source, /*path_prefix*/ None)
        .await
        .map_err(crate::tools::handlers::multi_agents_common::collab_spawn_error)?;

    let mut targets = Vec::new();
    let mut subagent_index = 1usize;
    for agent in agents {
        let agent_path = AgentPath::try_from(agent.agent_name.as_str())
            .map_err(FunctionCallError::RespondToModel)?;
        let thread_id = session
            .services
            .agent_control
            .resolve_agent_reference(
                session.thread_id,
                &turn.session_source,
                agent.agent_name.as_str(),
            )
            .await
            .map_err(|err| FunctionCallError::RespondToModel(err.to_string()))?;
        let handle = if agent_path.is_root() {
            "main".to_string()
        } else {
            let handle = format!("subagent:{subagent_index}");
            subagent_index += 1;
            handle
        };
        targets.push(AgentMailTarget {
            identity: AgentMailIdentity {
                handle,
                name: Some(agent.agent_name),
                role: None,
                state: agent_mail_agent_state(&agent.agent_status),
            },
            thread_id,
            agent_path,
        });
    }
    Ok(targets)
}

fn team_from_targets(targets: Vec<AgentMailTarget>) -> Result<AgentMailTeam, FunctionCallError> {
    let mut main = None;
    let mut subagents = Vec::new();
    for target in targets {
        if target.identity.handle == "main" {
            main = Some(target.identity);
        } else {
            subagents.push(target.identity);
        }
    }
    let main = main.ok_or_else(|| {
        FunctionCallError::RespondToModel(
            "agent_mail.my_team could not find main agent".to_string(),
        )
    })?;
    Ok(AgentMailTeam { main, subagents })
}

fn current_identity(
    current_thread_id: ThreadId,
    turn: &crate::session::turn_context::TurnContext,
    targets: &[AgentMailTarget],
) -> AgentMailIdentity {
    targets
        .iter()
        .find(|target| target.thread_id == current_thread_id)
        .map(|target| target.identity.clone())
        .unwrap_or_else(|| AgentMailIdentity {
            handle: "main".to_string(),
            name: turn
                .session_source
                .get_agent_path()
                .map(|path| path.to_string()),
            role: None,
            state: AgentMailAgentState::Open,
        })
}

fn resolve_agent_mail_target(
    target: &str,
    targets: &[AgentMailTarget],
) -> Result<AgentMailTarget, FunctionCallError> {
    let target = target.trim();
    if target.is_empty() {
        return Err(FunctionCallError::RespondToModel(
            "agent_mail.write target must be non-empty".to_string(),
        ));
    }
    if ThreadId::from_string(target).is_ok() || target.starts_with('/') {
        return Err(FunctionCallError::RespondToModel(
            "agent_mail.write targets must use Agent Mail handles from agent_mail.my_team"
                .to_string(),
        ));
    }
    if target == "subagent" {
        let subagents = targets
            .iter()
            .filter(|candidate| candidate.identity.handle != "main")
            .collect::<Vec<_>>();
        return match subagents.as_slice() {
            [single] => Ok((*single).clone()),
            [] => Err(FunctionCallError::RespondToModel(
                "target `subagent` was not found; run agent_mail.my_team".to_string(),
            )),
            _ => Err(FunctionCallError::RespondToModel(
                "target `subagent` is ambiguous; use subagent:N from agent_mail.my_team"
                    .to_string(),
            )),
        };
    }
    targets
        .iter()
        .find(|candidate| candidate.identity.handle == target)
        .cloned()
        .ok_or_else(|| {
            FunctionCallError::RespondToModel(format!(
                "target `{target}` was not found in agent_mail.my_team"
            ))
        })
}

fn agent_mail_agent_state(status: &AgentStatus) -> AgentMailAgentState {
    match status {
        AgentStatus::PendingInit
        | AgentStatus::Running
        | AgentStatus::Interrupted
        | AgentStatus::Completed(_) => AgentMailAgentState::Open,
        AgentStatus::Errored(_) | AgentStatus::Shutdown | AgentStatus::NotFound => {
            AgentMailAgentState::Unavailable
        }
    }
}

pub(crate) struct AgentMailJsonOutput {
    value: JsonValue,
}

impl AgentMailJsonOutput {
    fn new(value: impl Serialize) -> Self {
        Self {
            value: serde_json::to_value(value).unwrap_or_else(
                |err| json!({ "error": format!("failed to serialize Agent Mail output: {err}") }),
            ),
        }
    }
}

impl ToolOutput for AgentMailJsonOutput {
    fn log_preview(&self) -> String {
        tool_output_json_text(&self.value, "agent_mail")
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        tool_output_response_item(call_id, payload, &self.value, Some(true), "agent_mail")
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        tool_output_code_mode_result(&self.value, "agent_mail")
    }
}
