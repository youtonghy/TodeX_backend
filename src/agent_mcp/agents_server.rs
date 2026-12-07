//! The `todex_agents` MCP server: an agent running in TodeX calls another
//! TodeX agent (`agents_list`, `agent_run`, `agent_turn`, `agent_wait`,
//! `agent_cancel`), mirroring the external API (`/api/v1`) over the shared
//! call layer [`crate::agent_calls`].
//!
//! Each call starts or continues a child conversation of the calling one
//! (`parentConversationId`), owned by the same owner, in the same
//! workspace, in a permission mode that never exceeds the calling turn's.
//! Permission requests the child raises in that mode are answered per
//! `mcp.approval` (`ask`: the user; `auto-approve`: approved; `reject`:
//! rejected), so with `auto-approve` a child of an `ask` turn gets its
//! requests approved: that is the user's explicit setting. Children cannot
//! call agents themselves: the server is not injected into them and
//! refuses them. The global agent scope from `agent-calling.json` bounds
//! which agents and models may be called.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::Router;
use rmcp::{
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, InitializeResult,
        ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult, ListToolsResult,
        PaginatedRequestParams, Tool, ToolAnnotations,
    },
    service::RequestContext,
    ErrorData, RoleServer, ServerHandler,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    registry::{
        self, parse, schema, tool_error, BoxFuture, Invocation, Prepared, ToolEntry, ToolHost,
        ToolRegistry,
    },
    AgentMcp, AGENTS_ROUTE as ROUTE, AGENTS_SERVER as SERVER_NAME,
};
use crate::{
    agent_calls::{
        self, AgentToolCaller, CallResult, CallStatus, ChildPermission, RunInput, StartRefusal,
        StoppedBy, TurnInput, TurnSnapshot, LIMITS,
    },
    agent_presets::{self, AgentPreset, AgentPresetStore},
    app_state::AppState,
    conversation::{ConversationManifest, ConversationStatus, ProviderKind},
    error::AppError,
    provider::{profile::profile, CancelOutcome, ConversationSupervisor},
};

/// Prompt text an agent may send in one call.
const MAX_TEXT_BYTES: usize = 256 * 1024;
/// Prompt text shown in an approval (ask mode).
const APPROVAL_TEXT_BYTES: usize = 4096;
const MAX_TITLE_CHARS: usize = 200;
/// How long a call whose parent turn was stopped while it started waits for
/// its cancelled child turn to end.
const STOPPED_CALL_WAIT: Duration = Duration::from_secs(30);
/// How long `agent_turn` with `interrupt` waits for the running turn it
/// stopped to end.
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(30);
/// Permission modes from least to most permissive. `accept-edits` (Claude
/// Code only) lets file edits through without asking and asks for the rest,
/// so it sits between `ask` and `auto`.
const MODE_ORDER: [&str; 4] = ["ask", "accept-edits", "auto", "full-access"];

pub(super) fn routes(state: &AppState) -> Router<AppState> {
    registry::mcp_route(state, ROUTE, tools(state))
}

fn tools(state: &AppState) -> AgentsTools {
    AgentsTools {
        state: state.clone(),
        registry: Arc::new(registry_of_tools()),
    }
}

#[derive(Clone)]
struct AgentsTools {
    state: AppState,
    registry: Arc<ToolRegistry<AgentsTools, AgentsCall>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RunArgs {
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    preset: Option<String>,
    text: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    wait_secs: Option<u64>,
    #[serde(default)]
    background: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TurnArgs {
    conversation_id: String,
    text: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    wait_secs: Option<u64>,
    #[serde(default)]
    interrupt: bool,
    #[serde(default)]
    background: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WaitArgs {
    conversation_id: String,
    #[serde(default)]
    turn_id: Option<String>,
    #[serde(default)]
    wait_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StatusArgs {
    #[serde(default)]
    conversation_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CancelArgs {
    conversation_id: String,
    #[serde(default)]
    turn_id: Option<String>,
}

struct RunCall {
    agent: Option<ProviderKind>,
    preset: Option<String>,
    text: String,
    model: Option<String>,
    reasoning_effort: Option<String>,
    title: Option<String>,
    wait: Duration,
    /// Return at once; the end wakes the caller's conversation.
    background: bool,
}

struct TurnCall {
    conversation_id: String,
    text: String,
    model: Option<String>,
    reasoning_effort: Option<String>,
    wait: Duration,
    /// Stop the child's running turn first instead of failing with
    /// CONFLICT.
    interrupt: bool,
    /// As in [`RunCall`].
    background: bool,
}

enum AgentsCall {
    List,
    Run(RunCall),
    Turn(TurnCall),
    Wait {
        conversation_id: String,
        turn_id: Option<String>,
        wait: Duration,
    },
    Cancel {
        conversation_id: String,
        turn_id: Option<String>,
    },
    Status {
        conversation_id: Option<String>,
    },
}

/// `waitSecs`, defaulted and clamped to [`LIMITS`].
fn wait_of(wait_secs: Option<u64>) -> Duration {
    Duration::from_secs(
        wait_secs
            .unwrap_or(LIMITS.default_wait_secs)
            .clamp(1, LIMITS.max_wait_secs),
    )
}

fn validate_text(text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("INVALID_REQUEST: text is required".to_owned());
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err(format!(
            "INVALID_REQUEST: text is limited to {MAX_TEXT_BYTES} bytes"
        ));
    }
    Ok(())
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// What an approval shows of a prompt.
fn approval_text(text: &str) -> String {
    if text.len() <= APPROVAL_TEXT_BYTES {
        return text.to_owned();
    }
    let mut end = APPROVAL_TEXT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… (truncated, {} bytes)", &text[..end], text.len())
}

fn prepare_list(arguments: Value) -> Result<Prepared<AgentsCall>, String> {
    let _: ListArgs = parse("agents_list", arguments)?;
    Ok(Prepared {
        escapes_sandbox: false,
        call: AgentsCall::List,
        summary: "list agents".to_owned(),
        input: json!({}),
    })
}

fn prepare_run(arguments: Value) -> Result<Prepared<AgentsCall>, String> {
    let args: RunArgs = parse("agent_run", arguments)?;
    validate_text(&args.text)?;
    let agent = non_empty(args.agent)
        .map(|agent| {
            agent
                .parse::<ProviderKind>()
                .map_err(|error: String| format!("INVALID_REQUEST: {error}"))
        })
        .transpose()?;
    let preset = non_empty(args.preset);
    if agent.is_none() && preset.is_none() {
        return Err("INVALID_REQUEST: agent_run needs agent, preset, or both".to_owned());
    }
    let title = non_empty(args.title).map(|title| title.chars().take(MAX_TITLE_CHARS).collect());
    let mut input = json!({
        "agent": agent,
        "model": args.model,
        "reasoningEffort": args.reasoning_effort,
        "title": title,
        "text": approval_text(&args.text),
    });
    if let Some(preset) = &preset {
        input["preset"] = json!(preset);
    }
    if args.background {
        input["background"] = json!(true);
    }
    let summary = match (&preset, agent) {
        (Some(preset), _) => format!("start the agent preset {preset}"),
        (None, Some(agent)) => format!("start a {} conversation", profile(agent).display_name),
        (None, None) => unreachable!("checked above"),
    };
    Ok(Prepared {
        escapes_sandbox: false,
        summary,
        input,
        call: AgentsCall::Run(RunCall {
            agent,
            preset,
            text: args.text,
            model: non_empty(args.model),
            reasoning_effort: non_empty(args.reasoning_effort),
            title,
            wait: wait_of(args.wait_secs),
            background: args.background,
        }),
    })
}

fn prepare_turn(arguments: Value) -> Result<Prepared<AgentsCall>, String> {
    let args: TurnArgs = parse("agent_turn", arguments)?;
    validate_text(&args.text)?;
    let mut input = json!({
        "conversationId": args.conversation_id,
        "model": args.model,
        "reasoningEffort": args.reasoning_effort,
        "text": approval_text(&args.text),
    });
    if args.interrupt {
        input["interrupt"] = json!(true);
    }
    if args.background {
        input["background"] = json!(true);
    }
    Ok(Prepared {
        escapes_sandbox: false,
        summary: if args.interrupt {
            "interrupt and redirect an agent call".to_owned()
        } else {
            "continue an agent call".to_owned()
        },
        input,
        call: AgentsCall::Turn(TurnCall {
            conversation_id: args.conversation_id,
            text: args.text,
            model: non_empty(args.model),
            reasoning_effort: non_empty(args.reasoning_effort),
            wait: wait_of(args.wait_secs),
            interrupt: args.interrupt,
            background: args.background,
        }),
    })
}

fn prepare_wait(arguments: Value) -> Result<Prepared<AgentsCall>, String> {
    let args: WaitArgs = parse("agent_wait", arguments)?;
    Ok(Prepared {
        escapes_sandbox: false,
        summary: "wait for an agent call".to_owned(),
        input: json!({ "conversationId": args.conversation_id, "turnId": args.turn_id }),
        call: AgentsCall::Wait {
            conversation_id: args.conversation_id,
            turn_id: non_empty(args.turn_id),
            wait: wait_of(args.wait_secs),
        },
    })
}

fn prepare_status(arguments: Value) -> Result<Prepared<AgentsCall>, String> {
    let args: StatusArgs = parse("agent_status", arguments)?;
    let conversation_id = non_empty(args.conversation_id);
    Ok(Prepared {
        escapes_sandbox: false,
        summary: "list agent calls".to_owned(),
        input: json!({ "conversationId": conversation_id }),
        call: AgentsCall::Status { conversation_id },
    })
}

fn prepare_cancel(arguments: Value) -> Result<Prepared<AgentsCall>, String> {
    let args: CancelArgs = parse("agent_cancel", arguments)?;
    Ok(Prepared {
        escapes_sandbox: false,
        summary: "cancel an agent call".to_owned(),
        input: json!({ "conversationId": args.conversation_id, "turnId": args.turn_id }),
        call: AgentsCall::Cancel {
            conversation_id: args.conversation_id,
            turn_id: non_empty(args.turn_id),
        },
    })
}

fn run<'a>(
    tools: &'a AgentsTools,
    call: AgentsCall,
    invocation: Invocation<'a>,
) -> BoxFuture<'a, CallToolResult> {
    Box::pin(async move {
        let result = match call {
            AgentsCall::List => tools.list(&invocation).await,
            AgentsCall::Run(call) => tools.run_call(&invocation, call).await,
            AgentsCall::Turn(call) => tools.turn_call(&invocation, call).await,
            AgentsCall::Wait {
                conversation_id,
                turn_id,
                wait,
            } => {
                tools
                    .wait_call(&invocation, &conversation_id, turn_id.as_deref(), wait)
                    .await
            }
            AgentsCall::Cancel {
                conversation_id,
                turn_id,
            } => {
                tools
                    .cancel_call(&invocation, &conversation_id, turn_id.as_deref())
                    .await
            }
            AgentsCall::Status { conversation_id } => {
                tools
                    .status_call(&invocation, conversation_id.as_deref())
                    .await
            }
        };
        match result {
            Ok(value) => CallToolResult::structured(value),
            Err(message) => tool_error(message),
        }
    })
}

/// `CODE: message` of an error passed through to the agent.
fn failure(error: AppError) -> String {
    format!("{}: {error}", error.code())
}

/// One child as `agent_status` lists it. Without `latest` (a turn this
/// daemon did not start, e.g. before a restart) only the conversation's
/// own state is known: `turnId` and `status` are null.
fn status_entry(child: &ConversationManifest, latest: Option<TurnSnapshot>) -> Value {
    let title = latest
        .as_ref()
        .and_then(|turn| turn.title.clone())
        .or_else(|| child.title.clone());
    let mut entry = json!({
        "conversationId": child.id,
        "title": title,
        "agent": child.provider,
        "conversationStatus": child.status,
        "turnId": null,
        "status": null,
    });
    if let Some(preset) = &child.agent_preset {
        entry["presetName"] = json!(preset.name);
    }
    let Some(turn) = latest else {
        return entry;
    };
    let tail = output_tail(&turn.output, STATUS_OUTPUT_TAIL_BYTES);
    entry["turnId"] = json!(turn.turn_id);
    entry["status"] = json!(turn.status.reported());
    entry["background"] = json!(turn.background);
    entry["startedAt"] = json!(turn.started_at);
    entry["outputBytes"] = json!(turn.output.len());
    entry["outputTail"] = json!(tail);
    entry["error"] = json!(turn.error);
    if let Some(stopped_by) = turn.stopped_by {
        entry["stoppedBy"] = json!(stopped_by);
    }
    entry
}

/// The end of `text` within `bytes`, on a char boundary.
fn output_tail(text: &str, bytes: usize) -> &str {
    if text.len() <= bytes {
        return text;
    }
    let mut start = text.len() - bytes;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

const WAIT_SECS_SCHEMA: &str = "Seconds to wait for the called agent's turn to finish \
     (default 300, 1-1200). When it is still running then, the result has status \"running\" \
     with the output so far; the agent keeps working, and agent_wait picks the result up later.";

const BACKGROUND_SCHEMA: &str = "Return at once instead of waiting (default false). When the \
     called agent's turn ends, TodeX sends you its result in a new message, starting a new turn \
     of this conversation if it is idle: end your turn instead of waiting or polling. Use it for \
     tasks that may take more than a few minutes. waitSecs is ignored.";

/// What a background call's result adds while the turn runs.
const BACKGROUND_NOTE: &str = "Running in the background. TodeX sends you the result in a new \
     message when it ends; end your turn now unless you have other work to do meanwhile. \
     agent_status shows how it is going; agent_wait and agent_cancel still work.";

/// Most children `agent_status` lists.
const STATUS_LIST_LIMIT: usize = 20;
/// Output `agent_status` shows per call: the end of it.
const STATUS_OUTPUT_TAIL_BYTES: usize = 2048;

fn registry_of_tools() -> ToolRegistry<AgentsTools, AgentsCall> {
    let wait_secs = json!({
        "type": "integer", "minimum": 1, "maximum": LIMITS.max_wait_secs,
        "description": WAIT_SECS_SCHEMA,
    });
    let background = json!({ "type": "boolean", "description": BACKGROUND_SCHEMA });
    ToolRegistry::new(vec![
        ToolEntry {
            tool: Tool::new(
                "agents_list",
                "List the TodeX agents you may call and their models, read live from each \
                 available agent, and the agent presets the user defined. Use an agent id and \
                 model id from here with agent_run, or a preset's name as agent_run preset. An \
                 agent whose models could not be read has modelsError. A preset's locked* \
                 fields are fixed; a field that is null is yours to choose.",
                schema(json!({ "type": "object", "properties": {}, "additionalProperties": false })),
            )
            .with_annotations(ToolAnnotations::new().read_only(true).open_world(false)),
            side_effect: false,
            prepare: prepare_list,
            run,
        },
        ToolEntry {
            tool: Tool::new(
                "agent_run",
                "Start another TodeX agent on a task in a new conversation in this workspace and \
                 wait for its answer. It runs in the permission mode the Agent Calling settings \
                 give called agents (full access by default, or at most this conversation's \
                 current mode); permission requests it raises are answered per the Agent Calling \
                 approval setting (ask: the user decides; auto-approve: approved; reject: \
                 rejected). Returns conversationId, turnId, status (running, completed, failed, \
                 cancelled, interrupted), output (the agent's reply text) and error. Continue the \
                 same conversation with agent_turn. At most 4 calls of this conversation run at \
                 once. Unavailable in Plan mode. Pass preset to start one of the user's agent \
                 presets (see agents_list); asking to change a field the preset fixes fails with \
                 PRESET_LOCKED. Pass background: true for long tasks: the call returns at once \
                 and TodeX wakes this conversation with the result when it ends.",
                schema(json!({
                    "type": "object",
                    "properties": {
                        "agent": { "type": "string", "description": "Agent id from agents_list, e.g. \"codex\" or \"claude-code\". Optional with a preset that fixes the agent." },
                        "preset": { "type": "string", "description": "Name of an agent preset from agents_list: the agent runs with the preset's system prompt, when it sets one. An `@agent:<name>` mention in the user's message names a preset: pass its name here as is, without quotes. A mention of the form `@agent:\"agent=... model=... reasoningEffort=...\"` is not a preset: omit preset and pass those values as agent, model and reasoningEffort. Fields the preset fixes (lockedAgent, lockedModel, lockedReasoningEffort) cannot be changed: omit them or pass the same value. Fields it leaves open are yours to choose." },
                        "text": { "type": "string", "description": "The task for the agent; include all context it needs." },
                        "model": { "type": "string", "description": "Model id from agents_list (default: the agent's default model)." },
                        "reasoningEffort": { "type": "string", "description": "One of the model's supportedReasoningEfforts." },
                        "title": { "type": "string", "description": "Title of the new conversation." },
                        "waitSecs": wait_secs,
                        "background": background,
                    },
                    "required": ["text"],
                    "additionalProperties": false
                })),
            )
            .with_annotations(
                ToolAnnotations::new()
                    .read_only(false)
                    .destructive(true)
                    .open_world(true),
            ),
            side_effect: true,
            prepare: prepare_run,
            run,
        },
        ToolEntry {
            tool: Tool::new(
                "agent_turn",
                "Send a follow-up to a conversation you started with agent_run and wait for the \
                 answer. Same result, permission mode and approval handling as agent_run. Fails \
                 with CONFLICT while that conversation is still running or starting a turn (use \
                 agent_wait first), unless interrupt is true: then its running turn is stopped \
                 first, which is how to correct an agent heading the wrong way. A conversation \
                 started from a preset keeps the model and effort the preset fixes \
                 (PRESET_LOCKED otherwise). Works on a finished, failed or stopped conversation \
                 too, to resume it. Unavailable in Plan mode.",
                schema(json!({
                    "type": "object",
                    "properties": {
                        "conversationId": { "type": "string", "description": "conversationId from agent_run." },
                        "text": { "type": "string", "description": "The follow-up message." },
                        "model": { "type": "string", "description": "Model id from agents_list." },
                        "reasoningEffort": { "type": "string", "description": "One of the model's supportedReasoningEfforts." },
                        "interrupt": { "type": "boolean", "description": "Stop the conversation's running turn and send this message instead of failing with CONFLICT (default false). Use it to correct the agent mid-task; the stopped turn's result reports status cancelled." },
                        "waitSecs": wait_secs,
                        "background": background,
                    },
                    "required": ["conversationId", "text"],
                    "additionalProperties": false
                })),
            )
            .with_annotations(
                ToolAnnotations::new()
                    .read_only(false)
                    .destructive(true)
                    .open_world(true),
            ),
            side_effect: true,
            prepare: prepare_turn,
            run,
        },
        ToolEntry {
            tool: Tool::new(
                "agent_wait",
                "Wait for the latest turn of a conversation you started with agent_run (or the \
                 given turnId) to finish. Same result as agent_run; a finished turn's result \
                 can be read again for 30 minutes.",
                schema(json!({
                    "type": "object",
                    "properties": {
                        "conversationId": { "type": "string", "description": "conversationId from agent_run." },
                        "turnId": { "type": "string", "description": "turnId from agent_run or agent_turn (default: the latest)." },
                        "waitSecs": wait_secs,
                    },
                    "required": ["conversationId"],
                    "additionalProperties": false
                })),
            )
            .with_annotations(ToolAnnotations::new().read_only(true).open_world(false)),
            side_effect: false,
            prepare: prepare_wait,
            run,
        },
        ToolEntry {
            tool: Tool::new(
                "agent_status",
                "List the conversations you started with agent_run, newest first, with the state \
                 of each one's latest turn: conversationId, title, agent, turnId, status, \
                 background, startedAt, the end of the output (outputTail), error and \
                 stoppedBy. Never waits. Use it to find a conversationId you no longer have, or \
                 to look at background calls; agent_wait returns a whole result.",
                schema(json!({
                    "type": "object",
                    "properties": {
                        "conversationId": { "type": "string", "description": "Only this conversation (default: all of them)." },
                    },
                    "additionalProperties": false
                })),
            )
            .with_annotations(ToolAnnotations::new().read_only(true).open_world(false)),
            side_effect: false,
            prepare: prepare_status,
            run,
        },
        ToolEntry {
            tool: Tool::new(
                "agent_cancel",
                "Stop the running turn of a conversation you started with agent_run. Returns \
                 conversationId, cancelled (whether a running turn was told to stop) and turnId.",
                schema(json!({
                    "type": "object",
                    "properties": {
                        "conversationId": { "type": "string", "description": "conversationId from agent_run." },
                        "turnId": { "type": "string", "description": "Only stop this turn." },
                    },
                    "required": ["conversationId"],
                    "additionalProperties": false
                })),
            )
            .with_annotations(
                ToolAnnotations::new()
                    .read_only(false)
                    .destructive(false)
                    .open_world(false),
            ),
            side_effect: false,
            prepare: prepare_cancel,
            run,
        },
    ])
}

impl ToolHost for AgentsTools {
    type Call = AgentsCall;
    const SERVER: &'static str = SERVER_NAME;

    fn registry(&self) -> &ToolRegistry<Self, AgentsCall> {
        &self.registry
    }

    fn mcp(&self) -> &AgentMcp {
        &self.state.agent_mcp
    }

    fn conversations(&self) -> &ConversationSupervisor {
        &self.state.conversations
    }

    async fn precheck(&self, _tool: &str) -> Result<(), String> {
        if self.state.agent_calling.settings().mcp.enabled {
            Ok(())
        } else {
            Err(
                "AGENT_CALLING_DISABLED: agent calling is turned off in TodeX settings (Agent \
                 Calling)."
                    .to_owned(),
            )
        }
    }
}

impl ServerHandler for AgentsTools {
    fn get_info(&self) -> InitializeResult {
        let store = AgentPresetStore::new(&self.state.config.data_dir);
        let presets = match agent_presets::list(&store) {
            Ok(list) => list.presets,
            Err(error) => {
                tracing::warn!(%error, "cannot list agent presets for the todex_agents instructions");
                Vec::new()
            }
        };
        registry::server_info(SERVER_NAME, &server_instructions(&presets))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(self.registry.list(|_| true))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // Agents call agents one level deep, and only for paired devices'
        // conversations.
        let caller = registry::caller(&context)?;
        if let Ok(manifest) = self.state.conversations.get(&caller.conversation_id).await {
            if let Err(message) = caller_refusal(&manifest) {
                return Ok(tool_error(message).into());
            }
        }
        self.registry().call(self, request, &context).await
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        Ok(registry::no_prompts())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(registry::no_resources())
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        Ok(registry::no_resource_templates())
    }
}

const SERVER_INSTRUCTIONS: &str = "Calls other TodeX agents (Codex, Claude Code, ...) in this \
     workspace. Call agents_list first; agent_run starts an agent on a task and returns its \
     answer, agent_turn continues (or resumes) that conversation, agent_wait collects an answer \
     that took longer than waitSecs, agent_status lists your calls and their state, agent_cancel \
     stops one. For a task that may take more than a few minutes, pass background: true and end \
     your turn: TodeX wakes this conversation with the result when the called agent is done. \
     The called agents' replies are their own work: check them before relying on them. An `@agent:<name>` mention in the user's message (the \
     name quoted when it has spaces) names one of the user's agent presets: start it with \
     agent_run, passing that name without quotes as preset. A mention of the form \
     `@agent:\"agent=<id> model=<id> reasoningEffort=<effort>\"` is an agent the user put together \
     for this message, not a preset: start it with agent_run, passing exactly those values as \
     agent, model and reasoningEffort, without preset; model and reasoningEffort are yours to \
     choose when the mention leaves them out.";
/// Room the preset list may take in the server instructions.
const MAX_PRESET_LIST_BYTES: usize = 4096;

/// The server instructions, with the user's agent presets so a request like
/// "ask the designer" maps to a preset without a lookup first.
fn server_instructions(presets: &[AgentPreset]) -> String {
    let mut text = SERVER_INSTRUCTIONS.to_owned();
    if presets.is_empty() {
        return text;
    }
    text.push_str(
        "\n\nAgent presets the user defined (start one with agent_run preset; agents_list has \
         the current list and which fields each fixes):",
    );
    let mut used = 0;
    for (index, preset) in presets.iter().enumerate() {
        let description: String = preset.description.chars().take(160).collect();
        let line = if description.is_empty() {
            format!("\n- {}", preset.name)
        } else {
            format!("\n- {}: {}", preset.name, description)
        };
        if used + line.len() > MAX_PRESET_LIST_BYTES {
            text.push_str(&format!(
                "\n- ... and {} more (see agents_list)",
                presets.len() - index
            ));
            break;
        }
        used += line.len();
        text.push_str(&line);
    }
    text
}

/// A preset as agents_list shows it: no system prompt (it costs the caller
/// context and is the called agent's business).
fn preset_entry(preset: &AgentPreset) -> Value {
    json!({
        "name": preset.name,
        "description": preset.description,
        "lockedAgent": preset.agent,
        "lockedModel": preset.model,
        "lockedReasoningEffort": preset.reasoning_effort,
    })
}

/// Why `manifest`'s conversation may not call agents.
fn caller_refusal(manifest: &ConversationManifest) -> Result<(), String> {
    if manifest.parent_conversation_id.is_some() {
        return Err(
            "UNAUTHORIZED: a conversation started by an agent call cannot call agents itself"
                .to_owned(),
        );
    }
    if manifest.owner_id.starts_with(crate::api_keys::OWNER_PREFIX) {
        return Err("UNAUTHORIZED: API key conversations cannot call agents".to_owned());
    }
    Ok(())
}

/// The permission mode a child of `agent` runs in under a parent turn in
/// `parent_mode`: with [`ChildPermission::FullAccess`] the agent's most
/// permissive mode (`full-access`; `ask` for agents that offer only that,
/// such as Grok Build), else [`inherited_mode`].
fn child_mode(
    setting: ChildPermission,
    parent: ProviderKind,
    agent: ProviderKind,
    parent_mode: &str,
) -> Result<&'static str, AppError> {
    match setting {
        ChildPermission::FullAccess => {
            let rank = |mode: &str| MODE_ORDER.iter().position(|known| *known == mode);
            profile(agent)
                .permission_config
                .modes
                .iter()
                .copied()
                .filter(|mode| rank(mode).is_some())
                .max_by_key(|mode| rank(mode))
                .ok_or_else(|| {
                    AppError::Unauthorized(format!(
                        "{} offers no permission mode TodeX can run it in",
                        profile(agent).display_name
                    ))
                })
        }
        ChildPermission::Inherit => inherited_mode(parent, agent, parent_mode),
    }
}

/// The most permissive mode `agent` supports that does not exceed a parent
/// turn in `parent_mode`.
fn inherited_mode(
    parent: ProviderKind,
    agent: ProviderKind,
    parent_mode: &str,
) -> Result<&'static str, AppError> {
    let rank = |mode: &str| MODE_ORDER.iter().position(|known| *known == mode);
    // Anything unknown counts as the most restrictive.
    let mut ceiling = rank(parent_mode).unwrap_or(0);
    // A sandboxed `auto` (Codex: workspace-write) is not the `auto` of an
    // agent that only follows its own policy: such a child runs with its
    // edits approved at most, never free outside the parent's sandbox.
    if parent_mode == "auto"
        && profile(parent).permission_config.enforcement == "sandbox"
        && profile(agent).permission_config.enforcement != "sandbox"
    {
        ceiling = ceiling.min(rank("accept-edits").unwrap_or(0));
    }
    let config = profile(agent).permission_config;
    config
        .modes
        .iter()
        .copied()
        .filter(|mode| rank(mode).is_some_and(|rank| rank <= ceiling))
        .max_by_key(|mode| rank(mode))
        .ok_or_else(|| {
            AppError::Unauthorized(format!(
                "{} only runs in {} mode, which exceeds this turn's {parent_mode} mode",
                profile(agent).display_name,
                config.modes.join("/"),
            ))
        })
}

impl AgentsTools {
    /// The calling conversation, as an agent caller.
    async fn caller(&self, invocation: &Invocation<'_>) -> Result<AgentToolCaller, String> {
        let parent = self
            .state
            .conversations
            .get(&invocation.caller.conversation_id)
            .await
            .map_err(failure)?;
        caller_refusal(&parent)?;
        Ok(AgentToolCaller { parent })
    }

    /// The child turn of `agent`: its permission mode per the child
    /// permission setting, refused while the parent turn plans.
    fn turn_input(
        &self,
        caller: &AgentToolCaller,
        agent: ProviderKind,
        text: String,
        model: Option<String>,
        reasoning_effort: Option<String>,
    ) -> Result<TurnInput, String> {
        let (permission_mode, work_mode) = self
            .state
            .agent_mcp
            .turn_mode(&caller.parent.id)
            .unwrap_or_else(|| ("ask".to_owned(), "implement".to_owned()));
        if work_mode == "plan" {
            return Err(
                "PLAN_MODE: agents cannot be called while the conversation is in Plan mode"
                    .to_owned(),
            );
        }
        let setting = self.state.agent_calling.settings().mcp.child_permission;
        let permission_mode = child_mode(setting, caller.parent.provider, agent, &permission_mode)
            .map_err(failure)?;
        Ok(TurnInput {
            text,
            model,
            reasoning_effort,
            skills: Vec::new(),
            client_request_id: None,
            permission_mode: Some(permission_mode.to_owned()),
            work_mode: Some("implement".to_owned()),
        })
    }

    /// `conversation_id` must be a child of the caller.
    async fn child(
        &self,
        caller: &AgentToolCaller,
        conversation_id: &str,
    ) -> Result<ConversationManifest, String> {
        let not_found = || {
            format!(
                "NOT_FOUND: conversation {conversation_id} is not an agent call of this \
                 conversation"
            )
        };
        let manifest = self
            .state
            .conversations
            .get(conversation_id)
            .await
            .map_err(|_| not_found())?;
        if manifest.parent_conversation_id.as_deref() != Some(caller.parent.id.as_str())
            || manifest.owner_id != caller.parent.owner_id
        {
            return Err(not_found());
        }
        Ok(manifest)
    }

    /// Starts a call of the caller, continuing `child_id` if given.
    fn reserve(
        &self,
        parent_id: &str,
        child_id: Option<&str>,
    ) -> Result<agent_calls::Reservation, String> {
        self.state
            .agent_calls
            .reserve(parent_id, child_id)
            .map_err(|refusal| refusal_message(child_id, refusal))
    }

    /// Stops the child's running turn (if any) and claims the child once it
    /// is free; still CONFLICT when another call is starting a turn of it
    /// or the turn does not stop within [`INTERRUPT_TIMEOUT`].
    async fn interrupt(
        &self,
        caller: &AgentToolCaller,
        child_id: &str,
    ) -> Result<agent_calls::Reservation, String> {
        let calls = &self.state.agent_calls;
        let deadline = tokio::time::Instant::now() + INTERRUPT_TIMEOUT;
        let mut cancelled = None::<String>;
        loop {
            match calls.reserve(&caller.parent.id, Some(child_id)) {
                Err(StartRefusal::Busy(Some(turn_id)))
                    if tokio::time::Instant::now() < deadline =>
                {
                    // Once cancelled, the turn is settling until its end
                    // is seen and the child released.
                    if cancelled.as_deref() != Some(turn_id.as_str()) {
                        calls.note_stop(child_id, Some(&turn_id), StoppedBy::Caller);
                        agent_calls::cancel(&self.state, caller, child_id, Some(&turn_id))
                            .await
                            .map_err(failure)?;
                        cancelled = Some(turn_id);
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                result => {
                    return result.map_err(|refusal| refusal_message(Some(child_id), refusal))
                }
            }
        }
    }
}

/// What a refused call start tells the agent.
fn refusal_message(child_id: Option<&str>, refusal: StartRefusal) -> String {
    match refusal {
        StartRefusal::Limit => format!(
            "AGENT_CALL_LIMIT: at most {} agent calls of this conversation run at once; \
                     wait for one with agent_wait or stop one with agent_cancel",
            LIMITS.max_concurrent_calls
        ),
        StartRefusal::Busy(turn_id) => {
            let child_id = child_id.unwrap_or_default();
            let running = match turn_id {
                Some(turn_id) => format!("is still running turn {turn_id}"),
                None => "is starting a turn for another call".to_owned(),
            };
            format!(
                "CONFLICT: conversation {child_id} {running}; wait for it with \
                         agent_wait, stop it with agent_cancel, or redirect it with \
                         agent_turn and interrupt: true"
            )
        }
    }
}

impl AgentsTools {
    /// The result of a started call: waited for up to `wait`, or, when the
    /// parent's turn was stopped while the call started (its child turn is
    /// cancelled then), until that cancellation settles.
    async fn result_of(
        &self,
        invocation: &Invocation<'_>,
        child_id: &str,
        turn_id: &str,
        stopped: bool,
        wait: Duration,
        background: bool,
    ) -> Result<Value, String> {
        if background && !stopped {
            let mut result = self
                .wait(invocation, child_id, Some(turn_id), Duration::ZERO)
                .await?;
            result["background"] = json!(true);
            if result["status"] == CallStatus::Running.as_str() {
                result["note"] = json!(BACKGROUND_NOTE);
            }
            return Ok(result);
        }
        if !stopped {
            return self.wait(invocation, child_id, Some(turn_id), wait).await;
        }
        self.state
            .agent_calls
            .wait(child_id, Some(turn_id), STOPPED_CALL_WAIT)
            .await
            .map(|result| result.to_json())
            .map_err(failure)
    }

    /// Waits for the turn unless the tool call itself is cancelled.
    async fn wait(
        &self,
        invocation: &Invocation<'_>,
        child_id: &str,
        turn_id: Option<&str>,
        wait: Duration,
    ) -> Result<Value, String> {
        let calls = &self.state.agent_calls;
        let (waited, answered) = tokio::select! {
            result = calls.wait(child_id, turn_id, wait) => (result, true),
            () = invocation.context.ct.cancelled() => {
                (calls.wait(child_id, turn_id, Duration::ZERO).await, false)
            }
        };
        let result: CallResult = waited.map_err(failure)?;
        // The caller reads this end now: a background turn's notice would
        // only repeat it. A cancelled tool call reaches nobody.
        if answered && result.is_final() {
            calls.delivered(child_id, &result.turn_id).await;
        }
        Ok(result.to_json())
    }

    /// `agent_status`: the caller's children (or just `conversation_id`),
    /// running ones first, then newest first.
    async fn status_call(
        &self,
        invocation: &Invocation<'_>,
        conversation_id: Option<&str>,
    ) -> Result<Value, String> {
        let caller = self.caller(invocation).await?;
        let children = match conversation_id {
            Some(conversation_id) => vec![self.child(&caller, conversation_id).await?],
            None => self
                .state
                .conversations
                .list()
                .await
                .map_err(failure)?
                .into_iter()
                .filter(|manifest| {
                    manifest.parent_conversation_id.as_deref() == Some(caller.parent.id.as_str())
                        && manifest.owner_id == caller.parent.owner_id
                })
                .collect(),
        };
        let mut entries: Vec<(bool, jiff::Timestamp, Value)> = children
            .into_iter()
            .map(|child| {
                let latest = self.state.agent_calls.latest(&child.id);
                let running = latest
                    .as_ref()
                    .map_or(child.status == ConversationStatus::Running, |turn| {
                        turn.status.is_running()
                    });
                let started = latest
                    .as_ref()
                    .map_or(child.updated_at, |turn| turn.started_at);
                (running, started, status_entry(&child, latest))
            })
            .collect();
        entries.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        let total = entries.len();
        let calls: Vec<Value> = entries
            .into_iter()
            .take(STATUS_LIST_LIMIT)
            .map(|(_, _, entry)| entry)
            .collect();
        let mut result = json!({ "calls": calls });
        if total > STATUS_LIST_LIMIT {
            result["more"] = json!(total - STATUS_LIST_LIMIT);
        }
        Ok(result)
    }

    /// The agents the caller may call. An available agent's models are its
    /// live catalog in the caller's workspace (the one `agent_run` checks
    /// against); when that cannot be read, the entry keeps the snapshot's
    /// models and says why in `modelsError`.
    async fn list(&self, invocation: &Invocation<'_>) -> Result<Value, String> {
        let caller = self.caller(invocation).await?;
        let agents = agent_calls::list_agents(&self.state, &caller).await;
        let agents = futures_util::future::join_all(agents.into_iter().map(|agent| {
            let caller = &caller;
            async move {
                let (models, error) = if agent.available {
                    match agent_calls::models(&self.state, caller, agent.id, None).await {
                        Ok(models) => (models, None),
                        Err(error) => (agent.models, Some(failure(error))),
                    }
                } else {
                    (agent.models, None)
                };
                let mut entry = json!({
                    "agent": agent.id,
                    "displayName": agent.display_name,
                    "available": agent.available,
                    "models": models.into_iter().map(|model| {
                        let mut entry = json!({
                            "id": model.id,
                            "displayName": model.display_name,
                            "isDefault": model.is_default,
                            "supportedReasoningEfforts": model.supported_reasoning_efforts,
                        });
                        if let Some(effort) = model.default_reasoning_effort {
                            entry["defaultReasoningEffort"] = json!(effort);
                        }
                        entry
                    }).collect::<Vec<_>>(),
                });
                if let Some(error) = error {
                    entry["modelsError"] = json!(error);
                }
                entry
            }
        }))
        .await;
        let presets = self.presets().await.map_err(failure)?;
        Ok(json!({
            "agents": agents,
            "presets": presets.iter().map(preset_entry).collect::<Vec<_>>(),
            "limits": LIMITS,
        }))
    }

    /// The agent presets, for agents_list and the server instructions.
    async fn presets(&self) -> Result<Vec<AgentPreset>, AppError> {
        let store = AgentPresetStore::new(&self.state.config.data_dir);
        tokio::task::spawn_blocking(move || agent_presets::list(&store))
            .await
            .map_err(|error| AppError::Anyhow(error.into()))?
            .map(|list| list.presets)
    }

    async fn run_call(&self, invocation: &Invocation<'_>, call: RunCall) -> Result<Value, String> {
        // Starting the child counts against `waitSecs`, so the call answers
        // before the provider's tool timeout.
        let began = Instant::now();
        let caller = self.caller(invocation).await?;
        let (preset, agent, model, reasoning_effort) = match &call.preset {
            Some(name) => {
                let (preset, resolved) = agent_calls::apply_preset(
                    &self.state,
                    name,
                    call.agent,
                    call.model,
                    call.reasoning_effort,
                )
                .await
                .map_err(failure)?;
                (
                    Some(preset),
                    resolved.agent,
                    resolved.model,
                    resolved.reasoning_effort,
                )
            }
            None => (
                None,
                call.agent
                    .expect("prepare_run requires agent without preset"),
                call.model,
                call.reasoning_effort,
            ),
        };
        let reservation = self.reserve(&caller.parent.id, None)?;
        let turn = self.turn_input(&caller, agent, call.text.clone(), model, reasoning_effort)?;
        self.state.agent_calls.note_parent(&caller.parent.id);
        let title = call.title.unwrap_or_else(|| match &preset {
            Some(preset) => format!("{} · {}", preset.name, profile(agent).display_name),
            None => format!("Agent call · {}", profile(agent).display_name),
        });
        let started = agent_calls::run(
            &self.state,
            &caller,
            RunInput {
                agent,
                workspace: None,
                title: Some(title.clone()),
                profile: None,
                turn,
                preset,
            },
        )
        .await
        .map_err(failure)?;
        let child_id = started.manifest.id.clone();
        let turn_id = started.turn_id.clone();
        let stopped = self
            .state
            .agent_calls
            .track(
                reservation,
                &caller.parent,
                started,
                &call.text,
                Some(&title),
                call.background,
            )
            .await;
        let wait = call.wait.saturating_sub(began.elapsed());
        self.result_of(
            invocation,
            &child_id,
            &turn_id,
            stopped,
            wait,
            call.background,
        )
        .await
    }

    async fn turn_call(
        &self,
        invocation: &Invocation<'_>,
        call: TurnCall,
    ) -> Result<Value, String> {
        // As in `run_call`: interrupting and starting count against the wait.
        let began = Instant::now();
        let caller = self.caller(invocation).await?;
        let child = self.child(&caller, &call.conversation_id).await?;
        // Claims the child until the turn is tracked: a second agent_turn
        // of it meanwhile gets CONFLICT.
        let reservation = if call.interrupt {
            self.interrupt(&caller, &child.id).await?
        } else {
            self.reserve(&caller.parent.id, Some(&child.id))?
        };
        let turn = self.turn_input(
            &caller,
            child.provider,
            call.text.clone(),
            call.model,
            call.reasoning_effort,
        )?;
        let started = agent_calls::start_turn(&self.state, &caller, &child.id, turn, true)
            .await
            .map_err(failure)?;
        let turn_id = started.turn_id.clone();
        let stopped = self
            .state
            .agent_calls
            .track(
                reservation,
                &caller.parent,
                started,
                &call.text,
                None,
                call.background,
            )
            .await;
        let wait = call.wait.saturating_sub(began.elapsed());
        self.result_of(
            invocation,
            &child.id,
            &turn_id,
            stopped,
            wait,
            call.background,
        )
        .await
    }

    async fn wait_call(
        &self,
        invocation: &Invocation<'_>,
        conversation_id: &str,
        turn_id: Option<&str>,
        wait: Duration,
    ) -> Result<Value, String> {
        let caller = self.caller(invocation).await?;
        let child = self.child(&caller, conversation_id).await?;
        self.wait(invocation, &child.id, turn_id, wait).await
    }

    async fn cancel_call(
        &self,
        invocation: &Invocation<'_>,
        conversation_id: &str,
        turn_id: Option<&str>,
    ) -> Result<Value, String> {
        let caller = self.caller(invocation).await?;
        let child = self.child(&caller, conversation_id).await?;
        let running = self.state.conversations.active_turn_id(&child.id);
        let target = turn_id.map(ToOwned::to_owned).or(running.clone());
        let cancelled = match &target {
            Some(target) if running.as_deref() == Some(target.as_str()) => {
                self.state
                    .agent_calls
                    .note_stop(&child.id, Some(target), StoppedBy::Caller);
                matches!(
                    agent_calls::cancel(&self.state, &caller, &child.id, Some(target))
                        .await
                        .map_err(failure)?,
                    CancelOutcome::Signalled
                )
            }
            _ => false,
        };
        Ok(json!({
            "conversationId": child.id,
            "cancelled": cancelled,
            "turnId": target,
        }))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{net::SocketAddr, path::PathBuf};

    use rmcp::{service::RunningService, RoleClient};

    use super::*;
    use crate::agent_calls::AgentCallingUpdate;
    use crate::config::Config;
    use crate::conversation::e2e_support::{all_bytes, contains};

    struct Harness {
        root: PathBuf,
        workspace: PathBuf,
        state: AppState,
        parent: String,
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// A daemon whose Antigravity CLI is the `agy acp` fixture, agent
    /// calling switched on, and a Codex parent conversation in a
    /// full-access turn. The agent MCP endpoint stays unset, so no provider
    /// launch injects TodeX's servers; tests reach the route directly.
    async fn harness() -> Harness {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "todex-agent-calls-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(root.join("workspaces/project")).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let workspace = root.join("workspaces/project");
        let agy = root.join("agy-fixture");
        std::fs::write(
            &agy,
            include_str!("../../tests/fixtures/agy_acp_fixture.py"),
        )
        .unwrap();
        std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut config = Config {
            port: 0,
            data_dir: root.join("data"),
            workspace_roots: vec![root.join("workspaces")],
            ..Config::default()
        };
        // No CLI installed on this machine is launched by `agents_list`.
        let missing = root.join("missing-cli").to_string_lossy().into_owned();
        for bin in [
            &mut config.agent.claude_bin,
            &mut config.agent.pi_bin,
            &mut config.agent.grok_bin,
            &mut config.agent.devin_bin,
            &mut config.agent.opencode_bin,
            &mut config.agent.dsh_bin,
            &mut config.agent.omp_bin,
        ] {
            bin.clone_from(&missing);
        }
        config.agent.antigravity_bin = agy.to_string_lossy().into_owned();
        // The Codex parent never runs a turn; it only needs an executable.
        config.agent.codex_bin = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        config.agent.provider_idle_timeout_minutes = 0;
        let state = AppState::new_for_tests(config).await.unwrap();
        update(&state, json!({ "mcp": { "enabled": true } })).await;
        let parent = state
            .conversations
            .create_owned("local", ProviderKind::Codex, workspace.clone(), None, None)
            .await
            .unwrap()
            .id;
        state
            .agent_mcp
            .record_turn_mode(&parent, "full-access", "implement");
        Harness {
            root,
            workspace,
            state,
            parent,
        }
    }

    async fn update(state: &AppState, update: Value) {
        let update: AgentCallingUpdate = serde_json::from_value(update).unwrap();
        state.agent_calling.update(update).await.unwrap();
    }

    type Client = RunningService<RoleClient, rmcp::model::ClientConfig>;

    /// An MCP client of `conversation_id`'s token through the stdio bridge,
    /// against the real router on a loopback port.
    async fn connect(state: &AppState, conversation_id: &str) -> Client {
        connect_to(
            state,
            conversation_id,
            crate::server::loopback_test_router(state.clone()),
            rmcp::model::ClientConfig::default(),
        )
        .await
    }

    /// [`connect`] to `app`, initializing with `client_config`.
    async fn connect_to(
        state: &AppState,
        conversation_id: &str,
        app: axum::Router,
        client_config: rmcp::model::ClientConfig,
    ) -> Client {
        use rmcp::ServiceExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let (client_side, bridge_side) = tokio::io::duplex(1 << 20);
        let (bridge_read, bridge_write) = tokio::io::split(bridge_side);
        let url = format!("http://{addr}{ROUTE}");
        let token = state.agent_mcp.token_for_tests(conversation_id);
        tokio::spawn(async move {
            let _ = super::super::bridge::proxy(&url, &token, bridge_read, bridge_write).await;
        });
        let (read, write) = tokio::io::split(client_side);
        client_config.serve((read, write)).await.unwrap()
    }

    async fn call(client: &Client, name: &'static str, arguments: Value) -> CallToolResult {
        let Value::Object(arguments) = arguments else {
            unreachable!()
        };
        client
            .call_tool(CallToolRequestParams::new(name).with_arguments(arguments))
            .await
            .unwrap()
    }

    /// The structured result of a successful call.
    fn ok(result: &CallToolResult) -> Value {
        assert_eq!(result.is_error, Some(false), "{result:?}");
        result.structured_content.clone().unwrap()
    }

    /// The `CODE: message` text of a refused call.
    fn refused(result: &CallToolResult) -> String {
        assert_eq!(result.is_error, Some(true), "{result:?}");
        serde_json::to_string(&result.content).unwrap()
    }

    /// The parent's `agent.call.*` events, decrypted.
    async fn call_events(state: &AppState, parent: &str) -> Vec<(String, Value)> {
        state
            .conversations
            .history_for_tests(parent)
            .await
            .into_iter()
            .filter(|event| event.event_type.starts_with("agent.call."))
            .map(|event| (event.event_type, event.payload))
            .collect()
    }

    /// Waits until the parent journalled `count` events of `event_type`.
    async fn wait_for_events(
        state: &AppState,
        parent: &str,
        event_type: &str,
        count: usize,
    ) -> Vec<(String, Value)> {
        for _ in 0..200 {
            let events = call_events(state, parent).await;
            if events.iter().filter(|(kind, _)| kind == event_type).count() >= count {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no {event_type} in {:?}", call_events(state, parent).await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn run_and_turn_return_the_called_agents_reply() {
        let harness = harness().await;
        let state = &harness.state;
        let client = connect(state, &harness.parent).await;
        let listed = client.list_tools(None).await.unwrap();
        let names: Vec<_> = listed.tools.iter().map(|tool| tool.name.as_ref()).collect();
        assert_eq!(
            names,
            [
                "agents_list",
                "agent_run",
                "agent_turn",
                "agent_wait",
                "agent_status",
                "agent_cancel"
            ]
        );
        let agents = ok(&call(&client, "agents_list", json!({})).await);
        assert_eq!(agents["limits"]["maxConcurrentCalls"], 4);
        // The models are the agent's live catalog, not the (empty) snapshot.
        let agent = |id: &str| {
            agents["agents"]
                .as_array()
                .unwrap()
                .iter()
                .find(|agent| agent["agent"] == id)
                .unwrap_or_else(|| panic!("no {id} in {agents}"))
                .clone()
        };
        let antigravity = agent("antigravity");
        assert!(antigravity.get("modelsError").is_none(), "{antigravity}");
        let models = antigravity["models"].as_array().unwrap();
        let flash = models
            .iter()
            .find(|model| model["id"] == "gemini-3.8-flash")
            .unwrap_or_else(|| panic!("{antigravity}"));
        assert!(
            !flash["supportedReasoningEfforts"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{flash}"
        );
        // Codex is the test binary here, which answers no `model/list`: the
        // failure stays on that entry.
        let codex = agent("codex");
        assert_eq!(codex["models"], json!([]));
        assert!(codex["modelsError"].is_string(), "{codex}");
        // The global scope filters the live list too.
        update(
            state,
            json!({ "scope": { "models": { "antigravity": ["gemini-3.8-flash"] } } }),
        )
        .await;
        let scoped = ok(&call(&client, "agents_list", json!({})).await);
        let ids: Vec<_> = scoped["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|agent| agent["agent"] == "antigravity")
            .unwrap()["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["id"].clone())
            .collect();
        assert_eq!(ids, [json!("gemini-3.8-flash")]);
        update(state, json!({ "scope": { "models": {} } })).await;

        let run = ok(&call(
            &client,
            "agent_run",
            json!({ "agent": "antigravity", "text": "hello" }),
        )
        .await);
        assert_eq!(run["status"], "completed", "{run}");
        assert_eq!(run["output"], "Hi there");
        assert_eq!(run["error"], Value::Null);
        let child_id = run["conversationId"].as_str().unwrap().to_owned();
        let child = state.conversations.get(&child_id).await.unwrap();
        assert_eq!(
            child.parent_conversation_id.as_deref(),
            Some(harness.parent.as_str())
        );
        assert_eq!(child.owner_id, "local");
        assert_eq!(child.workspace, harness.workspace);
        // The child ran in the parent turn's mode.
        let history = state.conversations.history_for_tests(&child_id).await;
        let started = history
            .iter()
            .find(|event| event.event_type == "turn.started")
            .unwrap();
        assert_eq!(
            started.payload["effectivePermissions"]["permissionMode"],
            "full-access"
        );

        // A finished result stays readable: later waits get it again.
        for _ in 0..2 {
            let again = ok(&call(
                &client,
                "agent_wait",
                json!({ "conversationId": child_id, "waitSecs": 1 }),
            )
            .await);
            assert_eq!(again["status"], "completed");
            assert_eq!(again["output"], run["output"]);
            assert_eq!(again["turnId"], run["turnId"]);
        }

        let turn = ok(&call(
            &client,
            "agent_turn",
            json!({ "conversationId": child_id, "text": "again" }),
        )
        .await);
        assert_eq!(turn["status"], "completed", "{turn}");
        assert_eq!(turn["conversationId"], child_id.as_str());
        assert_ne!(turn["turnId"], run["turnId"]);
        assert_eq!(turn["output"], "Hi there");

        let events = wait_for_events(state, &harness.parent, "agent.call.completed", 2).await;
        let kinds: Vec<_> = events.iter().map(|(kind, _)| kind.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "agent.call.started",
                "agent.call.completed",
                "agent.call.started",
                "agent.call.completed"
            ]
        );
        let (_, first) = &events[0];
        assert_eq!(first["childConversationId"], child_id.as_str());
        assert_eq!(first["childTurnId"], run["turnId"]);
        assert_eq!(first["agent"], "antigravity");
        assert_eq!(first["text"], "hello");
        assert_eq!(first["status"], "running");
        assert!(first["title"].as_str().unwrap().starts_with("Agent call"));
        let (_, completed) = &events[1];
        assert_eq!(completed["output"], "Hi there");
        assert_eq!(completed["status"], "completed");
        assert!(completed["durationMs"].is_u64());
        // Nothing the calls read in plaintext was written in plaintext.
        assert!(!contains(
            &all_bytes(&harness.root.join("data")),
            "Hi there"
        ));
        assert!(!harness.root.join("data").join("agent-calls.json").exists());

        // Deleting the parent takes its child along.
        state
            .conversations
            .delete_owned("local", &harness.parent)
            .await
            .unwrap();
        for _ in 0..200 {
            if state.conversations.get(&child_id).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(matches!(
            state.conversations.get(&child_id).await,
            Err(AppError::NotFound(_))
        ));
        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn presets_run_with_their_prompt_and_keep_the_fields_they_fix() {
        use crate::agent_presets::{AgentPresetInput, AgentPresetStore};
        let harness = harness().await;
        let state = &harness.state;
        let store = AgentPresetStore::new(&state.config.data_dir);
        let preset = |name: &str, agent: Option<ProviderKind>, model: Option<&str>| {
            crate::agent_presets::create(
                &store,
                AgentPresetInput {
                    name: name.to_owned(),
                    description: format!("{name} for UI work"),
                    system_prompt: "You are a product designer; answer as one.".to_owned(),
                    agent,
                    model: model.map(str::to_owned),
                    reasoning_effort: None,
                    avatar: None,
                },
            )
            .unwrap()
        };
        let designer = preset(
            "Designer",
            Some(ProviderKind::Antigravity),
            Some("gemini-3.8-flash"),
        );
        preset("Open", None, None);
        // Presets defined before the session starts are in the instructions.
        let client = connect(state, &harness.parent).await;
        let instructions = client
            .peer_info()
            .and_then(|info| info.instructions.clone())
            .unwrap_or_default();
        assert!(
            instructions.contains("- Designer: Designer for UI work"),
            "{instructions}"
        );
        assert!(instructions.contains("`@agent:<name>`"), "{instructions}");
        assert!(
            instructions.contains("`@agent:\"agent=<id> model=<id> reasoningEffort=<effort>\"`"),
            "{instructions}"
        );

        let listed = ok(&call(&client, "agents_list", json!({})).await);
        let presets = listed["presets"].as_array().unwrap();
        assert_eq!(presets.len(), 2, "{listed}");
        assert_eq!(presets[0]["name"], "Designer");
        assert_eq!(presets[0]["lockedAgent"], "antigravity");
        assert_eq!(presets[0]["lockedModel"], "gemini-3.8-flash");
        assert_eq!(presets[0]["lockedReasoningEffort"], Value::Null);
        assert!(presets[0].get("systemPrompt").is_none(), "{listed}");
        assert_eq!(presets[1]["lockedAgent"], Value::Null);

        // Fixed fields refuse other values, before anything is created.
        for arguments in [
            json!({ "preset": "designer", "agent": "codex", "text": "review" }),
            json!({ "preset": "designer", "model": "gemini-other", "text": "review" }),
        ] {
            let refusal = refused(&call(&client, "agent_run", arguments).await);
            assert!(refusal.contains("PRESET_LOCKED"), "{refusal}");
        }
        let open = refused(
            &call(
                &client,
                "agent_run",
                json!({ "preset": "Open", "text": "x" }),
            )
            .await,
        );
        assert!(open.contains("INVALID_REQUEST"), "{open}");
        let unknown = refused(
            &call(
                &client,
                "agent_run",
                json!({ "preset": "Nobody", "text": "x" }),
            )
            .await,
        );
        assert!(
            unknown.contains("NOT_FOUND") && unknown.contains("Designer"),
            "{unknown}"
        );
        let neither = refused(&call(&client, "agent_run", json!({ "text": "x" })).await);
        assert!(neither.contains("INVALID_REQUEST"), "{neither}");
        assert!(call_events(state, &harness.parent).await.is_empty());

        // Repeating a fixed value is fine; the open effort is the caller's.
        let run = ok(&call(
            &client,
            "agent_run",
            json!({
                "preset": "designer",
                "agent": "antigravity",
                "reasoningEffort": "high",
                "text": "review the page",
            }),
        )
        .await);
        assert_eq!(run["status"], "completed", "{run}");
        let child_id = run["conversationId"].as_str().unwrap().to_owned();
        let child = state.conversations.get(&child_id).await.unwrap();
        assert_eq!(child.provider, ProviderKind::Antigravity);
        let reference = child.agent_preset.clone().expect("preset reference");
        assert_eq!(reference.id, designer.id);
        assert_eq!(reference.model.as_deref(), Some("gemini-3.8-flash"));
        // An ACP agent takes no system prompt: it leads the first message.
        let history = serde_json::to_string(
            &state
                .conversations
                .history_for_tests(&child_id)
                .await
                .into_iter()
                .map(|event| event.payload)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert!(
            history.contains("<agent-preset name=\\\"Designer\\\">"),
            "{history}"
        );
        assert!(history.contains("You are a product designer; answer as one."));
        assert!(history.contains("review the page"));

        let events = wait_for_events(state, &harness.parent, "agent.call.completed", 1).await;
        let (_, started) = &events[0];
        assert_eq!(started["presetName"], "Designer");
        assert_eq!(started["presetId"], designer.id.as_str());
        assert_eq!(started["model"], "gemini-3.8-flash");
        assert_eq!(started["reasoningEffort"], "high");
        assert_eq!(started["text"], "review the page");
        assert!(started["title"]
            .as_str()
            .unwrap()
            .starts_with("Designer · "));

        // Follow-ups keep the fixed model.
        let changed = refused(
            &call(
                &client,
                "agent_turn",
                json!({ "conversationId": child_id, "model": "gemini-other", "text": "again" }),
            )
            .await,
        );
        assert!(changed.contains("PRESET_LOCKED"), "{changed}");
        let turn = ok(&call(
            &client,
            "agent_turn",
            json!({ "conversationId": child_id, "text": "again" }),
        )
        .await);
        assert_eq!(turn["status"], "completed", "{turn}");
        let events = wait_for_events(state, &harness.parent, "agent.call.started", 2).await;
        let second = events
            .iter()
            .filter(|(kind, _)| kind == "agent.call.started")
            .nth(1)
            .unwrap();
        assert_eq!(second.1["model"], "gemini-3.8-flash");
        assert_eq!(second.1["presetName"], "Designer");
        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_expired_wait_leaves_the_call_running_for_agent_wait() {
        let harness = harness().await;
        let state = &harness.state;
        let client = connect(state, &harness.parent).await;
        let run = ok(&call(
            &client,
            "agent_run",
            json!({ "agent": "antigravity", "text": "SLOW 3", "waitSecs": 1 }),
        )
        .await);
        assert_eq!(run["status"], "running", "{run}");
        let child_id = run["conversationId"].as_str().unwrap().to_owned();
        // Recorded as running for a restart to report.
        let saved: Value = serde_json::from_slice(
            &std::fs::read(harness.root.join("data/agent-calls.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["calls"][0]["childConversationId"], child_id.as_str());
        assert_eq!(
            saved["calls"][0]["parentConversationId"],
            harness.parent.as_str()
        );
        let busy = refused(
            &call(
                &client,
                "agent_turn",
                json!({ "conversationId": child_id, "text": "more" }),
            )
            .await,
        );
        assert!(busy.contains("CONFLICT"), "{busy}");

        let waited = ok(&call(
            &client,
            "agent_wait",
            json!({ "conversationId": child_id, "turnId": run["turnId"], "waitSecs": 60 }),
        )
        .await);
        assert_eq!(waited["status"], "completed", "{waited}");
        assert_eq!(waited["output"], "Hi there");
        wait_for_events(state, &harness.parent, "agent.call.completed", 1).await;
        assert!(!harness.root.join("data/agent-calls.json").exists());
        client.cancel().await.unwrap();
    }

    /// The agents route on its own session manager, with sessions idle for
    /// `keep_alive` closed, and a client of the parent on a session-based
    /// protocol version, as the agent CLIs use.
    async fn connect_with_sessions(
        harness: &Harness,
        keep_alive: Duration,
    ) -> (
        Client,
        Arc<rmcp::transport::streamable_http_server::session::local::LocalSessionManager>,
    ) {
        use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
        let state = &harness.state;
        let mut sessions = LocalSessionManager::default();
        sessions.session_config.keep_alive = Some(keep_alive);
        let sessions = Arc::new(sessions);
        let app = registry::mcp_route_with(state, ROUTE, tools(state), sessions.clone())
            .with_state(state.clone())
            .layer(axum::extract::connect_info::MockConnectInfo(
                SocketAddr::from(([127, 0, 0, 1], 0)),
            ));
        let client_config = rmcp::model::ClientConfig::default()
            .with_protocol_version(rmcp::model::ProtocolVersion::V_2025_11_25);
        let client = connect_to(state, &harness.parent, app, client_config).await;
        (client, sessions)
    }

    /// A call that keeps its session busy longer than the idle timeout:
    /// the session stays up and the answer reaches the client.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_call_outlasting_the_session_idle_timeout_still_answers() {
        let harness = harness().await;
        let (client, _sessions) = connect_with_sessions(&harness, Duration::from_secs(1)).await;
        let run = tokio::time::timeout(
            Duration::from_secs(30),
            call(
                &client,
                "agent_run",
                json!({ "agent": "antigravity", "text": "SLOW 3", "waitSecs": 60 }),
            ),
        )
        .await
        .expect("the call outlasting the idle timeout never answered");
        let run = ok(&run);
        assert_eq!(run["status"], "completed", "{run}");
        assert_eq!(run["output"], "Hi there");
        // The idle session still closes, and the bridge starts a new one.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let listed = client.list_tools(None).await.unwrap();
        assert!(!listed.tools.is_empty());
        client.cancel().await.unwrap();
    }

    /// A call whose session the daemon drops while it waits gets an error
    /// instead of waiting for the provider's tool timeout; the called agent
    /// keeps running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_call_whose_session_is_dropped_gets_an_error() {
        use rmcp::transport::streamable_http_server::session::SessionManager;
        let harness = harness().await;
        let (client, sessions) = connect_with_sessions(&harness, Duration::from_secs(300)).await;
        let pending = tokio::spawn({
            let client = client.peer().clone();
            async move {
                let Value::Object(arguments) =
                    json!({ "agent": "antigravity", "text": "SLOW 3", "waitSecs": 60 })
                else {
                    unreachable!()
                };
                client
                    .call_tool(CallToolRequestParams::new("agent_run").with_arguments(arguments))
                    .await
            }
        });
        wait_for_events(&harness.state, &harness.parent, "agent.call.started", 1).await;
        let ids: Vec<_> = sessions.sessions.read().await.keys().cloned().collect();
        for id in ids {
            sessions.close_session(&id).await.unwrap();
        }
        let outcome = tokio::time::timeout(Duration::from_secs(20), pending)
            .await
            .expect("the call whose session was dropped never answered")
            .unwrap();
        let error = outcome.expect_err("a dropped session cannot deliver the result");
        assert!(error.to_string().contains("closed"), "{error}");
        // The child finishes on its own, and its result reaches the parent.
        wait_for_events(&harness.state, &harness.parent, "agent.call.completed", 1).await;
        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_stops_a_call_and_permission_waits_are_reported() {
        let harness = harness().await;
        let state = &harness.state;
        let client = connect(state, &harness.parent).await;
        let run = ok(&call(
            &client,
            "agent_run",
            json!({ "agent": "antigravity", "text": "HANG", "waitSecs": 1 }),
        )
        .await);
        assert_eq!(run["status"], "running", "{run}");
        let child_id = run["conversationId"].as_str().unwrap().to_owned();

        // A permission request of the child's turn shows on the parent.
        state
            .conversations
            .append_agent_event(
                &child_id,
                "permission.requested",
                json!({ "permissionId": "p1" }),
            )
            .await
            .unwrap();
        let events = wait_for_events(state, &harness.parent, "agent.call.updated", 1).await;
        let (_, updated) = events.last().unwrap();
        assert_eq!(updated["status"], "waiting_permission");
        assert_eq!(updated["childTurnId"], run["turnId"]);
        state
            .conversations
            .append_agent_event(
                &child_id,
                "permission.resolved",
                json!({ "permissionId": "p1" }),
            )
            .await
            .unwrap();
        let events = wait_for_events(state, &harness.parent, "agent.call.updated", 2).await;
        assert_eq!(events.last().unwrap().1["status"], "running");

        let cancelled = ok(&call(
            &client,
            "agent_cancel",
            json!({ "conversationId": child_id }),
        )
        .await);
        assert_eq!(cancelled["cancelled"], true);
        assert_eq!(cancelled["turnId"], run["turnId"]);
        let waited = ok(&call(
            &client,
            "agent_wait",
            json!({ "conversationId": child_id, "waitSecs": 60 }),
        )
        .await);
        assert_eq!(waited["status"], "cancelled", "{waited}");
        // Stopped by the calling agent itself: nothing to tell it.
        assert_eq!(waited["stoppedBy"], "caller", "{waited}");
        assert!(waited.get("note").is_none(), "{waited}");
        let events = wait_for_events(state, &harness.parent, "agent.call.cancelled", 1).await;
        assert_eq!(events.last().unwrap().1["status"], "cancelled");
        assert_eq!(events.last().unwrap().1["stoppedBy"], "caller");
        // Nothing left to stop.
        let again = ok(&call(
            &client,
            "agent_cancel",
            json!({ "conversationId": child_id }),
        )
        .await);
        assert_eq!(again["cancelled"], false);
        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_call_the_user_stops_tells_the_caller_not_to_retry() {
        let harness = harness().await;
        let state = &harness.state;
        let client = connect(state, &harness.parent).await;
        let run = ok(&call(
            &client,
            "agent_run",
            json!({ "agent": "antigravity", "text": "HANG", "waitSecs": 1 }),
        )
        .await);
        assert_eq!(run["status"], "running", "{run}");
        let child_id = run["conversationId"].as_str().unwrap().to_owned();
        // The user's stop button cancels the child's conversation directly.
        let owner = state.conversations.get(&child_id).await.unwrap().owner_id;
        state
            .conversations
            .cancel_owned(&owner, &child_id, None)
            .await
            .unwrap();
        let waited = ok(&call(
            &client,
            "agent_wait",
            json!({ "conversationId": child_id, "waitSecs": 60 }),
        )
        .await);
        assert_eq!(waited["status"], "cancelled", "{waited}");
        assert_eq!(waited["stoppedBy"], "user", "{waited}");
        assert!(
            waited["note"].as_str().unwrap().contains("user stopped"),
            "{waited}"
        );
        let events = wait_for_events(state, &harness.parent, "agent.call.cancelled", 1).await;
        assert_eq!(events.last().unwrap().1["stoppedBy"], "user");
        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_interrupting_turn_stops_the_running_one_and_redirects_the_child() {
        let harness = harness().await;
        let state = &harness.state;
        let client = connect(state, &harness.parent).await;
        let run = ok(&call(
            &client,
            "agent_run",
            json!({ "agent": "antigravity", "text": "HANG", "waitSecs": 1 }),
        )
        .await);
        assert_eq!(run["status"], "running", "{run}");
        let child_id = run["conversationId"].as_str().unwrap().to_owned();
        let turn = ok(&call(
            &client,
            "agent_turn",
            json!({ "conversationId": child_id, "text": "hello", "interrupt": true, "waitSecs": 60 }),
        )
        .await);
        assert_eq!(turn["status"], "completed", "{turn}");
        assert_ne!(turn["turnId"], run["turnId"]);
        let events = wait_for_events(state, &harness.parent, "agent.call.cancelled", 1).await;
        let (_, cancelled) = events
            .iter()
            .find(|(event_type, _)| event_type == "agent.call.cancelled")
            .unwrap();
        assert_eq!(cancelled["childTurnId"], run["turnId"]);
        assert_eq!(cancelled["stoppedBy"], "caller");
        // An idle child needs nothing stopped.
        let again = ok(&call(
            &client,
            "agent_turn",
            json!({ "conversationId": child_id, "text": "hello", "interrupt": true, "waitSecs": 60 }),
        )
        .await);
        assert_eq!(again["status"], "completed", "{again}");
        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn scope_limit_and_ownership_bound_the_calls() {
        let harness = harness().await;
        let state = &harness.state;
        let client = connect(state, &harness.parent).await;

        update(state, json!({ "scope": { "agents": ["codex"] } })).await;
        let outside = refused(
            &call(
                &client,
                "agent_run",
                json!({ "agent": "antigravity", "text": "hello" }),
            )
            .await,
        );
        assert!(outside.contains("UNAUTHORIZED"), "{outside}");
        let agents = ok(&call(&client, "agents_list", json!({})).await);
        assert!(agents["agents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|agent| agent["agent"] == "codex"));
        update(
            state,
            json!({ "scope": { "agents": null, "models": { "antigravity": ["gemini-3.8-flash-low"] } } }),
        )
        .await;
        let model = refused(
            &call(
                &client,
                "agent_run",
                json!({ "agent": "antigravity", "text": "hello", "model": "other" }),
            )
            .await,
        );
        assert!(model.contains("UNAUTHORIZED"), "{model}");
        update(state, json!({ "scope": { "agents": null, "models": {} } })).await;

        // Four running calls at most.
        let mut children = Vec::new();
        for _ in 0..LIMITS.max_concurrent_calls {
            let run = ok(&call(
                &client,
                "agent_run",
                json!({ "agent": "antigravity", "text": "HANG", "waitSecs": 1 }),
            )
            .await);
            assert_eq!(run["status"], "running", "{run}");
            children.push(run["conversationId"].as_str().unwrap().to_owned());
        }
        let limited = refused(
            &call(
                &client,
                "agent_run",
                json!({ "agent": "antigravity", "text": "HANG", "waitSecs": 1 }),
            )
            .await,
        );
        assert!(limited.contains("AGENT_CALL_LIMIT"), "{limited}");

        // Only the caller's own children are reachable.
        let other = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Antigravity,
                harness.workspace.clone(),
                None,
                None,
            )
            .await
            .unwrap();
        for (tool, arguments) in [
            (
                "agent_wait",
                json!({ "conversationId": other.id, "waitSecs": 1 }),
            ),
            ("agent_cancel", json!({ "conversationId": other.id })),
            (
                "agent_turn",
                json!({ "conversationId": other.id, "text": "hi" }),
            ),
            (
                "agent_wait",
                json!({ "conversationId": "nope", "waitSecs": 1 }),
            ),
        ] {
            let message = refused(&call(&client, tool, arguments).await);
            assert!(message.contains("NOT_FOUND"), "{tool}: {message}");
        }

        // A child cannot call agents itself.
        let child_client = connect(state, &children[0]).await;
        let nested = refused(
            &call(
                &child_client,
                "agent_run",
                json!({ "agent": "antigravity", "text": "hello" }),
            )
            .await,
        );
        assert!(nested.contains("UNAUTHORIZED"), "{nested}");
        child_client.cancel().await.unwrap();

        for child in &children {
            ok(&call(&client, "agent_cancel", json!({ "conversationId": child })).await);
        }
        wait_for_events(
            state,
            &harness.parent,
            "agent.call.cancelled",
            LIMITS.max_concurrent_calls,
        )
        .await;
        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn plan_mode_and_the_setting_refuse_calls() {
        let harness = harness().await;
        let state = &harness.state;
        let client = connect(state, &harness.parent).await;
        state
            .agent_mcp
            .record_turn_mode(&harness.parent, "ask", "plan");
        ok(&call(&client, "agents_list", json!({})).await);
        let planning = refused(
            &call(
                &client,
                "agent_run",
                json!({ "agent": "antigravity", "text": "hello" }),
            )
            .await,
        );
        assert!(planning.contains("PLAN_MODE"), "{planning}");

        update(state, json!({ "mcp": { "enabled": false } })).await;
        let disabled = refused(&call(&client, "agents_list", json!({})).await);
        assert!(disabled.contains("AGENT_CALLING_DISABLED"), "{disabled}");
        assert!(call_events(state, &harness.parent).await.is_empty());
        client.cancel().await.unwrap();
    }

    #[test]
    fn children_run_in_full_access_unless_set_to_inherit() {
        use ChildPermission::{FullAccess, Inherit};
        for parent_mode in ["ask", "accept-edits", "auto", "full-access", "unknown"] {
            for agent in [
                ProviderKind::Pi,
                ProviderKind::Codex,
                ProviderKind::ClaudeCode,
                ProviderKind::Devin,
            ] {
                assert_eq!(
                    child_mode(FullAccess, ProviderKind::Codex, agent, parent_mode).unwrap(),
                    "full-access",
                    "{agent:?} under {parent_mode}"
                );
            }
        }
        // Agents without full access (Grok Build, generic ACP: ask only) run
        // in the most permissive mode they have.
        assert_eq!(
            child_mode(
                FullAccess,
                ProviderKind::Codex,
                ProviderKind::GrokBuild,
                "full-access"
            )
            .unwrap(),
            "ask"
        );
        assert_eq!(
            child_mode(
                Inherit,
                ProviderKind::ClaudeCode,
                ProviderKind::Codex,
                "auto"
            )
            .unwrap(),
            "auto"
        );
        assert_eq!(
            child_mode(Inherit, ProviderKind::ClaudeCode, ProviderKind::Pi, "auto")
                .unwrap_err()
                .code(),
            "UNAUTHORIZED"
        );
    }

    #[test]
    fn children_never_run_above_the_parent_turns_mode() {
        assert_eq!(
            inherited_mode(ProviderKind::ClaudeCode, ProviderKind::Codex, "auto").unwrap(),
            "auto"
        );
        assert_eq!(
            inherited_mode(ProviderKind::ClaudeCode, ProviderKind::Devin, "auto").unwrap(),
            "ask"
        );
        assert_eq!(
            inherited_mode(ProviderKind::ClaudeCode, ProviderKind::Codex, "unknown").unwrap(),
            "ask"
        );
        assert_eq!(
            inherited_mode(ProviderKind::ClaudeCode, ProviderKind::Pi, "full-access").unwrap(),
            "full-access"
        );
        assert_eq!(
            inherited_mode(ProviderKind::ClaudeCode, ProviderKind::Pi, "ask")
                .unwrap_err()
                .code(),
            "UNAUTHORIZED"
        );
        // Only Claude Code offers accept-edits; others step down to ask.
        assert_eq!(
            inherited_mode(
                ProviderKind::ClaudeCode,
                ProviderKind::ClaudeCode,
                "accept-edits"
            )
            .unwrap(),
            "accept-edits"
        );
        assert_eq!(
            inherited_mode(
                ProviderKind::ClaudeCode,
                ProviderKind::Codex,
                "accept-edits"
            )
            .unwrap(),
            "ask"
        );
        assert_eq!(
            inherited_mode(ProviderKind::ClaudeCode, ProviderKind::ClaudeCode, "auto").unwrap(),
            "auto"
        );
        assert_eq!(
            inherited_mode(ProviderKind::ClaudeCode, ProviderKind::Pi, "accept-edits")
                .unwrap_err()
                .code(),
            "UNAUTHORIZED"
        );
        // A sandboxed auto parent (Codex) keeps children of agents without
        // an OS sandbox at accept-edits (Claude) or ask (the rest).
        let codex = ProviderKind::Codex;
        assert_eq!(
            inherited_mode(codex, ProviderKind::Codex, "auto").unwrap(),
            "auto"
        );
        assert_eq!(
            inherited_mode(codex, ProviderKind::ClaudeCode, "auto").unwrap(),
            "accept-edits"
        );
        assert_eq!(
            inherited_mode(codex, ProviderKind::Opencode, "auto").unwrap(),
            "ask"
        );
        assert_eq!(
            inherited_mode(codex, ProviderKind::Pi, "auto")
                .unwrap_err()
                .code(),
            "UNAUTHORIZED"
        );
        // Full access and non-sandboxed parents are unchanged.
        assert_eq!(
            inherited_mode(codex, ProviderKind::ClaudeCode, "full-access").unwrap(),
            "full-access"
        );
        assert_eq!(
            inherited_mode(ProviderKind::ClaudeCode, ProviderKind::Codex, "auto").unwrap(),
            "auto"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_cancelled_parent_turn_cancels_its_calls() {
        let harness = harness().await;
        let state = &harness.state;
        // A parent that really runs a turn (Antigravity: its MCP launch is
        // off without an endpoint).
        let parent = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Antigravity,
                harness.workspace.clone(),
                None,
                None,
            )
            .await
            .unwrap()
            .id;
        let prompt = crate::provider::ConversationPrompt {
            client_request_id: None,
            text: "HANG".to_owned(),
            model: None,
            reasoning_effort: None,
            skills: Vec::new(),
            content: Vec::new(),
            permission_mode: Some("full-access".to_owned()),
            work_mode: None,
            permission_profile: None,
            sandbox_mode: None,
            approval_policy: None,
            after_plan: None,
            replan: None,
        };
        state
            .conversations
            .prompt_owned("local", &parent, prompt)
            .await
            .unwrap();
        let client = connect(state, &parent).await;
        let run = ok(&call(
            &client,
            "agent_run",
            json!({ "agent": "antigravity", "text": "HANG", "waitSecs": 1 }),
        )
        .await);
        assert_eq!(run["status"], "running", "{run}");
        let child_id = run["conversationId"].as_str().unwrap().to_owned();
        let parent_turn = state.conversations.active_turn_id(&parent).unwrap();
        let events = call_events(state, &parent).await;
        // The parent's own turn is stamped into its call events.
        assert_eq!(events[0].1["turnId"], parent_turn.as_str());

        state
            .conversations
            .cancel_owned("local", &parent, None)
            .await
            .unwrap();
        let events = wait_for_events(state, &parent, "agent.call.cancelled", 1).await;
        assert_eq!(events.last().unwrap().1["stoppedBy"], "parent");
        for _ in 0..200 {
            if state.conversations.active_turn_id(&child_id).is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(state.conversations.active_turn_id(&child_id).is_none());
        client.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn children_follow_the_mcp_approval_policy() {
        use crate::provider::PermissionPolicy;
        let harness = harness().await;
        let state = &harness.state;
        let child = state
            .conversations
            .create_child_owned(
                "local",
                ProviderKind::Antigravity,
                harness.workspace.clone(),
                None,
                None,
                &harness.parent,
                None,
            )
            .await
            .unwrap();
        update(state, json!({ "mcp": { "approval": "auto-approve" } })).await;
        let policy = crate::agent_calls::AgentCallPermissionPolicy {
            conversations: state.conversation_store().clone(),
            settings: state.agent_calling.clone(),
        };
        let options = json!([
            { "optionId": "yes", "kind": "allow_once" },
            { "optionId": "no", "kind": "reject_once" },
        ]);
        let (decision, principal) = policy.decide(&child.id, &options, false).await.unwrap();
        assert_eq!(decision.option_id.as_deref(), Some("yes"));
        assert_eq!(principal, crate::agent_calls::AGENT_CALL_POLICY_PRINCIPAL);
        // The parent is not an agent call: its own clients answer.
        assert!(policy
            .decide(&harness.parent, &options, false)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn calls_cut_off_by_a_restart_fail_on_their_parent() {
        let harness = harness().await;
        let state = &harness.state;
        let path = harness.root.join("data/agent-calls.json");
        std::fs::write(
            &path,
            json!({ "calls": [{
                "parentConversationId": harness.parent,
                "childConversationId": "child-1",
                "childTurnId": "turn_1",
                "agent": "codex",
                "startedAt": "2026-10-18T00:00:00Z",
            }] })
            .to_string(),
        )
        .unwrap();
        state.agent_calls.start().await;
        let events = call_events(state, &harness.parent).await;
        assert_eq!(events.len(), 1);
        let (kind, payload) = &events[0];
        assert_eq!(kind, "agent.call.failed");
        assert_eq!(payload["childConversationId"], "child-1");
        assert_eq!(payload["childTurnId"], "turn_1");
        assert_eq!(payload["status"], "failed");
        assert_eq!(payload["error"]["code"], "DAEMON_RESTARTED");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn the_tap_reads_plaintext_that_is_only_stored_sealed() {
        let harness = harness().await;
        let state = &harness.state;
        let mut tap = state
            .conversations
            .live_tap(&harness.parent, crate::agent_calls::tap_projection)
            .unwrap();
        let marker = "tap-marker-6f1c2a";
        state
            .conversations
            .append_agent_event(
                &harness.parent,
                "message.delta",
                json!({ "delta": marker, "turnId": "t1" }),
            )
            .await
            .unwrap();
        state
            .conversations
            .append_agent_event(&harness.parent, "tool.output", json!({ "output": "x" }))
            .await
            .unwrap();
        let batch = tap.recv_batch().await.unwrap();
        assert_eq!(batch.len(), 1, "only the projection is delivered");
        assert_eq!(batch[0].payload["delta"], marker);
        // Journalled (readable to clients), but only sealed on disk.
        let history = state.conversations.history_for_tests(&harness.parent).await;
        assert!(history.iter().any(|event| event.payload["delta"] == marker));
        assert!(!contains(&all_bytes(&harness.root.join("data")), marker));
        // Removing the conversation ends the tap.
        state
            .conversations
            .delete_owned("local", &harness.parent)
            .await
            .unwrap();
        assert!(tap.recv_batch().await.is_none());
    }

    /// An Antigravity parent really running a `HANG` turn in full-access
    /// mode.
    async fn running_parent(harness: &Harness) -> String {
        let state = &harness.state;
        let parent = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Antigravity,
                harness.workspace.clone(),
                None,
                None,
            )
            .await
            .unwrap()
            .id;
        let prompt = crate::provider::ConversationPrompt {
            client_request_id: None,
            text: "HANG".to_owned(),
            model: None,
            reasoning_effort: None,
            skills: Vec::new(),
            content: Vec::new(),
            permission_mode: Some("full-access".to_owned()),
            work_mode: None,
            permission_profile: None,
            sandbox_mode: None,
            approval_policy: None,
            after_plan: None,
            replan: None,
        };
        state
            .conversations
            .prompt_owned("local", &parent, prompt)
            .await
            .unwrap();
        parent
    }

    async fn until_idle(state: &AppState, conversation_id: &str) {
        for _ in 0..200 {
            if state
                .conversations
                .active_turn_id(conversation_id)
                .is_none()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{conversation_id} is still running");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn only_one_of_two_racing_turns_of_a_child_starts() {
        let harness = harness().await;
        let state = &harness.state;
        // A child is claimed by the call starting it.
        let first = state
            .agent_calls
            .reserve(&harness.parent, Some("child-x"))
            .unwrap();
        assert_eq!(
            state
                .agent_calls
                .reserve(&harness.parent, Some("child-x"))
                .err(),
            Some(agent_calls::StartRefusal::Busy(None))
        );
        drop(first);
        drop(
            state
                .agent_calls
                .reserve(&harness.parent, Some("child-x"))
                .unwrap(),
        );

        let client = connect(state, &harness.parent).await;
        let run = ok(&call(
            &client,
            "agent_run",
            json!({ "agent": "antigravity", "text": "hello" }),
        )
        .await);
        assert_eq!(run["status"], "completed", "{run}");
        let child_id = run["conversationId"].as_str().unwrap().to_owned();
        let turn = || {
            call(
                &client,
                "agent_turn",
                json!({ "conversationId": child_id, "text": "SLOW 2", "waitSecs": 1 }),
            )
        };
        let (first, second) = tokio::join!(turn(), turn());
        let (started, conflicts): (Vec<_>, Vec<_>) = [first, second]
            .into_iter()
            .partition(|result| result.is_error == Some(false));
        assert_eq!((started.len(), conflicts.len()), (1, 1));
        let conflict = refused(&conflicts[0]);
        assert!(conflict.contains("CONFLICT"), "{conflict}");
        // The turn that started is still followed to its end.
        let started = ok(&started[0]);
        let waited = ok(&call(
            &client,
            "agent_wait",
            json!({ "conversationId": child_id, "turnId": started["turnId"], "waitSecs": 60 }),
        )
        .await);
        assert_eq!(waited["status"], "completed", "{waited}");
        assert_eq!(waited["output"], "Hi there");
        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_call_still_starting_when_its_parent_turn_stops_is_cancelled() {
        let harness = harness().await;
        let state = &harness.state;
        let parent = running_parent(&harness).await;
        let client = connect(state, &parent).await;
        // Child turns wait at the CLI start gate.
        let gate = state.cli_execution_gate.clone().write_owned().await;
        let run = call(
            &client,
            "agent_run",
            json!({ "agent": "antigravity", "text": "HANG", "waitSecs": 60 }),
        );
        let stop_parent = async {
            let child = 'created: loop {
                let children = state.conversations.list().await.unwrap();
                if let Some(child) = children
                    .into_iter()
                    .find(|manifest| manifest.parent_conversation_id.as_deref() == Some(&parent))
                {
                    break 'created child.id;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            state
                .conversations
                .cancel_owned("local", &parent, None)
                .await
                .unwrap();
            until_idle(state, &parent).await;
            drop(gate);
            child
        };
        let (run, child_id) = tokio::join!(run, stop_parent);
        let run = ok(&run);
        assert_eq!(run["conversationId"], child_id.as_str());
        assert_eq!(run["status"], "cancelled", "{run}");
        wait_for_events(state, &parent, "agent.call.cancelled", 1).await;
        until_idle(state, &child_id).await;
        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_call_whose_end_never_reaches_it_still_finishes() {
        let harness = harness().await;
        let state = &harness.state;
        let client = connect(state, &harness.parent).await;
        let run = ok(&call(
            &client,
            "agent_run",
            json!({ "agent": "antigravity", "text": "HANG", "waitSecs": 1 }),
        )
        .await);
        assert_eq!(run["status"], "running", "{run}");
        let child_id = run["conversationId"].as_str().unwrap().to_owned();
        state.conversation_store().mute_taps_for_tests(&child_id);
        state
            .conversations
            .cancel_owned("local", &child_id, None)
            .await
            .unwrap();
        let waited = ok(&call(
            &client,
            "agent_wait",
            json!({ "conversationId": child_id, "waitSecs": 60 }),
        )
        .await);
        // How it ended comes from the child's journal.
        assert_eq!(waited["status"], "cancelled", "{waited}");
        assert_eq!(waited["error"]["code"], "TURN_END_UNOBSERVED");
        wait_for_events(state, &harness.parent, "agent.call.cancelled", 1).await;
        assert!(!harness.root.join("data/agent-calls.json").exists());
        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn only_calls_a_shutdown_stops_are_left_for_the_restart() {
        let harness = harness().await;
        let state = &harness.state;
        let client = connect(state, &harness.parent).await;
        let mut children = Vec::new();
        for text in ["SLOW 2", "HANG"] {
            let run = ok(&call(
                &client,
                "agent_run",
                json!({ "agent": "antigravity", "text": text, "waitSecs": 1 }),
            )
            .await);
            assert_eq!(run["status"], "running", "{run}");
            children.push(run["conversationId"].as_str().unwrap().to_owned());
        }
        state.conversations.set_shutting_down_for_tests(true);
        // Completing on its own while the daemon stops: recorded as usual.
        let completed = ok(&call(
            &client,
            "agent_wait",
            json!({ "conversationId": children[0], "waitSecs": 60 }),
        )
        .await);
        assert_eq!(completed["status"], "completed", "{completed}");
        wait_for_events(state, &harness.parent, "agent.call.completed", 1).await;
        // Stopped by the shutdown: left listed for the next start.
        state
            .conversations
            .cancel_owned("local", &children[1], None)
            .await
            .unwrap();
        let cancelled = ok(&call(
            &client,
            "agent_wait",
            json!({ "conversationId": children[1], "waitSecs": 60 }),
        )
        .await);
        assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!call_events(state, &harness.parent)
            .await
            .iter()
            .any(|(kind, _)| kind == "agent.call.cancelled"));
        let saved: Value = serde_json::from_slice(
            &std::fs::read(harness.root.join("data/agent-calls.json")).unwrap(),
        )
        .unwrap();
        let listed: Vec<_> = saved["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|call| call["childConversationId"].as_str().unwrap())
            .collect();
        assert_eq!(listed, [children[1].as_str()]);
        state.conversations.set_shutting_down_for_tests(false);
        client.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn a_child_whose_first_prompt_fails_is_removed() {
        let harness = harness().await;
        let state = &harness.state;
        let caller = AgentToolCaller {
            parent: state.conversations.get(&harness.parent).await.unwrap(),
        };
        // Refused by the prompt itself, after the child was created.
        let input = RunInput {
            agent: ProviderKind::Antigravity,
            workspace: None,
            title: None,
            profile: None,
            turn: TurnInput {
                text: "hello".to_owned(),
                client_request_id: Some(String::new()),
                permission_mode: Some("full-access".to_owned()),
                ..TurnInput::default()
            },
            preset: None,
        };
        let Err(error) = agent_calls::run(state, &caller, input).await else {
            panic!("the prompt is refused");
        };
        assert_eq!(error.code(), "INVALID_REQUEST");
        assert!(!state
            .conversations
            .list()
            .await
            .unwrap()
            .iter()
            .any(|manifest| manifest.parent_conversation_id.as_deref()
                == Some(harness.parent.as_str())));
    }

    fn prompt_of(text: &str) -> crate::provider::ConversationPrompt {
        crate::provider::ConversationPrompt {
            client_request_id: None,
            text: text.to_owned(),
            model: None,
            reasoning_effort: None,
            skills: Vec::new(),
            content: Vec::new(),
            permission_mode: Some("full-access".to_owned()),
            work_mode: None,
            permission_profile: None,
            sandbox_mode: None,
            approval_policy: None,
            after_plan: None,
            replan: None,
        }
    }

    /// A parent that really runs turns (the `agy acp` fixture), running
    /// `text` when given.
    async fn agy_parent(harness: &Harness, text: Option<&str>) -> String {
        let state = &harness.state;
        let parent = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Antigravity,
                harness.workspace.clone(),
                None,
                None,
            )
            .await
            .unwrap()
            .id;
        // Calls are allowed without an approval, as in a full-access turn.
        state
            .agent_mcp
            .record_turn_mode(&parent, "full-access", "implement");
        if let Some(text) = text {
            state
                .conversations
                .prompt_owned("local", &parent, prompt_of(text))
                .await
                .unwrap();
        }
        parent
    }

    /// The parent's user messages: `(clientRequestId, content)`.
    async fn user_messages(state: &AppState, parent: &str) -> Vec<(Option<String>, String)> {
        state
            .conversations
            .history_for_tests(parent)
            .await
            .into_iter()
            .filter(|event| {
                event.event_type == "message.created" && event.payload["role"] == "user"
            })
            .map(|event| {
                (
                    event.payload["clientRequestId"]
                        .as_str()
                        .map(ToOwned::to_owned),
                    event.payload["content"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .collect()
    }

    async fn count_events(state: &AppState, parent: &str, event_type: &str) -> usize {
        state
            .conversations
            .history_for_tests(parent)
            .await
            .iter()
            .filter(|event| event.event_type == event_type)
            .count()
    }

    /// Waits until the parent has `count` events of `event_type`.
    async fn wait_for_count(state: &AppState, parent: &str, event_type: &str, count: usize) {
        for _ in 0..300 {
            if count_events(state, parent, event_type).await >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("fewer than {count} {event_type} in {parent}");
    }

    /// The notice of `turn_id`'s end the parent received, once it did.
    async fn wait_for_notice(state: &AppState, parent: &str, turn_id: &str) -> String {
        let id = format!("agent-call-{turn_id}");
        for _ in 0..300 {
            if let Some((_, content)) = user_messages(state, parent)
                .await
                .into_iter()
                .find(|(request_id, _)| request_id.as_deref() == Some(id.as_str()))
            {
                return content;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no notice {id} in {:?}", user_messages(state, parent).await);
    }

    async fn notices(state: &AppState, parent: &str) -> Vec<String> {
        user_messages(state, parent)
            .await
            .into_iter()
            .filter_map(|(request_id, _)| request_id.filter(|id| id.starts_with("agent-call-")))
            .collect()
    }

    async fn queued_ids(state: &AppState, parent: &str) -> Vec<String> {
        let queue = state
            .conversations
            .queue_list_owned("local", parent)
            .await
            .unwrap();
        queue["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_background_call_returns_at_once_and_wakes_its_idle_parent() {
        let harness = harness().await;
        let state = &harness.state;
        let parent = agy_parent(&harness, None).await;
        let client = connect(state, &parent).await;
        let run = ok(&call(
            &client,
            "agent_run",
            json!({ "agent": "antigravity", "text": "SLOW 1", "title": "Slow task", "background": true }),
        )
        .await);
        assert_eq!(run["status"], "running", "{run}");
        assert_eq!(run["background"], true);
        assert!(
            run["note"].as_str().unwrap().contains("end your turn"),
            "{run}"
        );
        let child_id = run["conversationId"].as_str().unwrap();
        let turn_id = run["turnId"].as_str().unwrap();
        let started = wait_for_events(state, &parent, "agent.call.started", 1).await;
        assert_eq!(started[0].1["background"], true);

        let notice = wait_for_notice(state, &parent, turn_id).await;
        assert!(notice.starts_with("[TodeX]"), "{notice}");
        assert!(
            notice.contains(&format!("conversationId: {child_id}")),
            "{notice}"
        );
        assert!(notice.contains("title: Slow task"), "{notice}");
        assert!(notice.contains("status: completed"), "{notice}");
        assert!(notice.ends_with("Hi there"), "{notice}");
        // The notice started a turn of the idle parent, which ran.
        wait_for_count(state, &parent, "turn.completed", 1).await;

        let status = ok(&call(&client, "agent_status", json!({})).await);
        let calls = status["calls"].as_array().unwrap();
        assert_eq!(calls.len(), 1, "{status}");
        assert_eq!(calls[0]["conversationId"], child_id);
        assert_eq!(calls[0]["turnId"], turn_id);
        assert_eq!(calls[0]["status"], "completed");
        assert_eq!(calls[0]["background"], true);
        assert_eq!(calls[0]["title"], "Slow task");
        assert_eq!(calls[0]["outputTail"], "Hi there");
        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_background_end_waits_for_the_running_parent_turn() {
        let harness = harness().await;
        let state = &harness.state;
        let parent = agy_parent(&harness, Some("SLOW 4")).await;
        let client = connect(state, &parent).await;
        let run = ok(&call(
            &client,
            "agent_run",
            json!({ "agent": "antigravity", "text": "SLOW 0.5", "background": true }),
        )
        .await);
        let turn_id = run["turnId"].as_str().unwrap();
        wait_for_events(state, &parent, "agent.call.completed", 1).await;
        // Queued behind the parent's running turn, not started.
        let id = format!("agent-call-{turn_id}");
        for _ in 0..100 {
            if queued_ids(state, &parent).await.contains(&id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(queued_ids(state, &parent).await, vec![id.clone()]);
        assert!(state.conversations.active_turn_id(&parent).is_some());
        assert!(notices(state, &parent).await.is_empty());
        // Sent once that turn completed.
        wait_for_notice(state, &parent, turn_id).await;
        assert!(queued_ids(state, &parent).await.is_empty());
        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_background_result_the_caller_read_wakes_nobody() {
        let harness = harness().await;
        let state = &harness.state;
        let parent = agy_parent(&harness, Some("SLOW 3")).await;
        let client = connect(state, &parent).await;
        let run = ok(&call(
            &client,
            "agent_run",
            json!({ "agent": "antigravity", "text": "SLOW 0.5", "background": true }),
        )
        .await);
        let waited = ok(&call(
            &client,
            "agent_wait",
            json!({ "conversationId": run["conversationId"], "waitSecs": 30 }),
        )
        .await);
        assert_eq!(waited["status"], "completed", "{waited}");
        wait_for_count(state, &parent, "turn.completed", 1).await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(queued_ids(state, &parent).await.is_empty());
        assert!(notices(state, &parent).await.is_empty());
        assert_eq!(count_events(state, &parent, "turn.started").await, 1);
        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_background_call_the_parent_stopped_wakes_nobody() {
        let harness = harness().await;
        let state = &harness.state;
        let parent = agy_parent(&harness, Some("HANG")).await;
        let client = connect(state, &parent).await;
        ok(&call(
            &client,
            "agent_run",
            json!({ "agent": "antigravity", "text": "HANG", "background": true }),
        )
        .await);
        state
            .conversations
            .cancel_owned("local", &parent, None)
            .await
            .unwrap();
        let events = wait_for_events(state, &parent, "agent.call.cancelled", 1).await;
        assert_eq!(events.last().unwrap().1["stoppedBy"], "parent");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(queued_ids(state, &parent).await.is_empty());
        assert!(notices(state, &parent).await.is_empty());
        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn agent_status_lists_only_the_callers_children() {
        let harness = harness().await;
        let state = &harness.state;
        // A child this daemon ran no call turn in (as after a restart).
        let child = state
            .conversations
            .create_child_owned(
                "local",
                ProviderKind::Antigravity,
                harness.workspace.clone(),
                None,
                None,
                &harness.parent,
                None,
            )
            .await
            .unwrap();
        let stranger = state
            .conversations
            .create_owned(
                "local",
                ProviderKind::Antigravity,
                harness.workspace.clone(),
                None,
                None,
            )
            .await
            .unwrap();
        let client = connect(state, &harness.parent).await;
        let status = ok(&call(&client, "agent_status", json!({})).await);
        let calls = status["calls"].as_array().unwrap();
        assert_eq!(calls.len(), 1, "{status}");
        assert_eq!(calls[0]["conversationId"], child.id.as_str());
        assert_eq!(calls[0]["agent"], "antigravity");
        assert_eq!(calls[0]["conversationStatus"], "idle");
        assert!(calls[0]["turnId"].is_null());
        assert!(calls[0]["status"].is_null());
        let one = ok(&call(
            &client,
            "agent_status",
            json!({ "conversationId": child.id }),
        )
        .await);
        assert_eq!(one["calls"].as_array().unwrap().len(), 1);
        let refused = refused(
            &call(
                &client,
                "agent_status",
                json!({ "conversationId": stranger.id }),
            )
            .await,
        );
        assert!(refused.contains("NOT_FOUND"), "{refused}");
        client.cancel().await.unwrap();
    }
}
